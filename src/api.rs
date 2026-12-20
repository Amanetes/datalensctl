//! RPC client for the DataLens Public API and the operations on each kind of object.

use std::error::Error as _;
use std::fmt;
use std::sync::OnceLock;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde_json::{Map, Value, json};

use crate::model::{CanonicalObject, ObjectKind, RemoteObject};
use crate::normalize::{Replacements, first_text, normalize, replace_in_spec, truthy};

const MAX_ATTEMPTS: u32 = 4;

/// An API call error. While a plan is built it becomes a conflict instead of aborting the plan.
#[derive(Debug)]
pub struct ApiError(pub String);

impl fmt::Display for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ApiError {}

/// Runs a future on the shared single-threaded runtime: HTTP and S3 are synchronous elsewhere in the code.
pub fn block_on<F: Future>(future: F) -> F::Output {
    static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RUNTIME
        .get_or_init(|| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("tokio runtime")
        })
        .block_on(future)
}

pub struct Client {
    http: reqwest::Client,
    base_url: String,
}

/// Only network failures and timeouts are retried; an exchange cut off mid-response is not.
fn retryable(error: &reqwest::Error) -> bool {
    if error.is_timeout() || error.is_connect() {
        return true;
    }
    let mut source = error.source();
    while let Some(inner) = source {
        if let Some(io) = inner.downcast_ref::<std::io::Error>() {
            return io.kind() != std::io::ErrorKind::UnexpectedEof;
        }
        source = inner.source();
    }
    false
}

fn backoff(attempt: u32, retry_after: Option<f64>) {
    let delay = retry_after.unwrap_or_else(|| (0.5 * f64::from(1u32 << (attempt - 1))).min(8.0));
    let total = delay * (1.0 + 0.1 * fastrand::f64());
    std::thread::sleep(Duration::try_from_secs_f64(total).unwrap_or_default());
}

fn error_message(body: &[u8]) -> String {
    let message = match serde_json::from_slice::<Value>(body) {
        Ok(Value::Object(value)) => first_text(&value, &["message", "code"]).unwrap_or_default(),
        _ => String::from_utf8_lossy(body).into_owned(),
    };
    if message.is_empty() {
        "API error".into()
    } else {
        message.chars().take(500).collect()
    }
}

impl Client {
    pub fn new(endpoint: &str, organization_id: &str, token: &str) -> Result<Self> {
        let mut headers = HeaderMap::new();
        for (name, value) in [
            ("authorization", format!("Bearer {token}").as_str()),
            ("x-dl-org-id", organization_id),
            ("x-dl-api-version", "2"),
            ("x-dl-audit-mode", "true"),
            ("accept", "application/json"),
            ("content-type", "application/json"),
        ] {
            let value = HeaderValue::from_str(value)
                .with_context(|| format!("Invalid characters in the value of header {name}"))?;
            headers.insert(HeaderName::from_static(name), value);
        }
        let http = reqwest::Client::builder()
            .user_agent(concat!("datalensctl/", env!("CARGO_PKG_VERSION")))
            .default_headers(headers)
            .connect_timeout(Duration::from_secs(30))
            .read_timeout(Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::none())
            .http1_only()
            .build()
            .context("Cannot create HTTP client")?;
        Ok(Self {
            http,
            base_url: endpoint.trim_end_matches('/').to_string(),
        })
    }

    /// Calls an API method; a response that is not an object is wrapped as `{"value": ...}`.
    pub fn rpc(&self, method: &str, payload: Value) -> Result<Map<String, Value>> {
        let url = format!("{}/rpc/{method}", self.base_url);
        let body = payload.to_string();
        for attempt in 1..=MAX_ATTEMPTS {
            let exchange = async {
                let response = self.http.post(&url).body(body.clone()).send().await?;
                let (status, headers) = (response.status(), response.headers().clone());
                Ok::<_, reqwest::Error>((status, headers, response.bytes().await?))
            };
            let (status, headers, bytes) = match block_on(exchange) {
                Ok(response) => response,
                Err(error) if retryable(&error) && attempt < MAX_ATTEMPTS => {
                    backoff(attempt, None);
                    continue;
                }
                Err(error) if retryable(&error) => {
                    bail!(ApiError(format!(
                        "{method}: network failure after {attempt} attempts"
                    )))
                }
                Err(error) => bail!(ApiError(format!("{method}: request failed: {error}"))),
            };
            let header = |name: &str| headers.get(name).and_then(|value| value.to_str().ok());
            if (status.as_u16() == 429 || status.is_server_error()) && attempt < MAX_ATTEMPTS {
                let retry_after = header("retry-after").and_then(|value| value.trim().parse::<f64>().ok());
                backoff(
                    attempt,
                    retry_after.filter(|seconds| seconds.is_finite() && *seconds >= 0.0),
                );
                continue;
            }
            if status.is_client_error() || status.is_server_error() {
                let request_id = header("x-request-id").unwrap_or("unknown");
                bail!(ApiError(format!(
                    "{method}: HTTP {}, request {request_id}: {}",
                    status.as_u16(),
                    error_message(&bytes)
                )));
            }
            return match serde_json::from_slice(&bytes) {
                Ok(Value::Object(value)) => Ok(value),
                Ok(other) => Ok(Map::from_iter([("value".to_string(), other)])),
                Err(error) => bail!(ApiError(format!("{method}: response is not JSON: {error}"))),
            };
        }
        unreachable!("the last attempt always returns")
    }
}

struct Methods {
    get: &'static str,
    create: &'static str,
    update: &'static str,
    delete: &'static str,
    id_field: &'static str,
}

fn methods(kind: ObjectKind) -> Methods {
    let (get, create, update, delete, id_field) = match kind {
        ObjectKind::Connection => (
            "getConnection",
            "createConnection",
            "updateConnection",
            "deleteConnection",
            "connectionId",
        ),
        ObjectKind::Dataset => (
            "getDataset",
            "createDataset",
            "updateDataset",
            "deleteDataset",
            "datasetId",
        ),
        ObjectKind::WizardChart => (
            "getWizardChart",
            "createWizardChart",
            "updateWizardChart",
            "deleteWizardChart",
            "chartId",
        ),
        ObjectKind::QlChart => (
            "getQLChart",
            "createQLChart",
            "updateQLChart",
            "deleteQLChart",
            "chartId",
        ),
        ObjectKind::EditorChart => (
            "getEditorChart",
            "createEditorChart",
            "updateEditorChart",
            "deleteEditorChart",
            "chartId",
        ),
        ObjectKind::Dashboard => (
            "getDashboard",
            "createDashboard",
            "updateDashboard",
            "deleteDashboard",
            "dashboardId",
        ),
    };
    Methods {
        get,
        create,
        update,
        delete,
        id_field,
    }
}

/// The object itself inside a response: the API puts it under a key that depends on the kind.
fn unwrap(response: &Map<String, Value>) -> &Map<String, Value> {
    ["entry", "dataset", "connection", "chart", "dashboard"]
        .iter()
        .find_map(|key| response.get(*key).and_then(Value::as_object))
        .unwrap_or(response)
}

fn remote_object(response: Map<String, Value>, fallback_id: &str) -> RemoteObject {
    let entry = unwrap(&response);
    let remote_id = first_text(
        entry,
        &[
            "entryId",
            "id",
            "datasetId",
            "connectionId",
            "chartId",
            "dashboardId",
        ],
    )
    .unwrap_or_else(|| fallback_id.to_string());
    let revision = first_text(entry, &["revId", "revision", "updatedAt"]);
    RemoteObject {
        remote_id,
        revision,
        payload: response,
    }
}

pub fn get(client: &Client, kind: ObjectKind, remote_id: &str, workbook_id: &str) -> Result<RemoteObject> {
    let methods = methods(kind);
    let mut body = Map::from_iter([(methods.id_field.to_string(), json!(remote_id))]);
    if kind != ObjectKind::Connection && !workbook_id.is_empty() {
        body.insert("workbookId".into(), json!(workbook_id));
    }
    Ok(remote_object(
        client.rpc(methods.get, Value::Object(body))?,
        remote_id,
    ))
}

/// The object spec as it is stored in the repository and sent to create/update.
pub fn canonical_spec(kind: ObjectKind, remote: &RemoteObject) -> Map<String, Value> {
    let Value::Object(mut entry) = normalize(&Value::Object(unwrap(&remote.payload).clone())) else {
        unreachable!("normalize keeps an object an object")
    };
    let field = |entry: &Map<String, Value>, key: &str| entry.get(key).cloned();
    let annotation = |entry: &Map<String, Value>| {
        field(entry, "annotation")
            .filter(truthy)
            .unwrap_or_else(|| json!({"description": ""}))
    };
    let data = |entry: &Map<String, Value>| field(entry, "data").unwrap_or_else(|| json!({}));
    let mut projection = Map::from_iter([
        ("data".to_string(), data(&entry)),
        ("meta".to_string(), field(&entry, "meta").unwrap_or(Value::Null)),
        ("annotation".to_string(), annotation(&entry)),
    ]);
    let spec = match kind {
        ObjectKind::WizardChart | ObjectKind::QlChart => {
            let template = if kind == ObjectKind::WizardChart {
                "datalens"
            } else {
                "ql"
            };
            json!({
                "template": field(&entry, "template").unwrap_or_else(|| json!(template)),
                "annotation": annotation(&entry),
                "mode": "save",
                "data": data(&entry),
            })
        }
        ObjectKind::Dashboard => json!({"entry": projection, "mode": "save"}),
        ObjectKind::EditorChart => {
            for key in ["version", "type", "key"] {
                if let Some(value) = field(&entry, key) {
                    projection.insert(key.to_string(), value);
                }
            }
            json!({"entry": projection, "mode": "save"})
        }
        ObjectKind::Connection | ObjectKind::Dataset => {
            // Only the identifier of the object itself depends on the environment. Nested `id`s
            // (dashboard items, dataset avatars, chart layers) are meaningful and stay.
            entry.shift_remove("entryId");
            entry.shift_remove(methods(kind).id_field);
            if entry.get("id").and_then(Value::as_str) == Some(&remote.remote_id) {
                entry.shift_remove("id");
            }
            Value::Object(entry)
        }
    };
    match spec {
        Value::Object(spec) => spec,
        _ => unreachable!("every branch builds an object"),
    }
}

/// The nested `entry` object of the request body for dashboards and Editor charts.
fn entry_of<'a>(
    body: &'a mut Map<String, Value>,
    obj: &CanonicalObject,
) -> Result<&'a mut Map<String, Value>> {
    match body.entry("entry").or_insert_with(|| json!({})) {
        Value::Object(entry) => Ok(entry),
        _ => bail!("{}: spec.entry must be an object", obj.logical_id),
    }
}

fn set_default(body: &mut Map<String, Value>, key: &str, value: &str) {
    body.entry(key).or_insert_with(|| json!(value));
}

pub fn create(
    client: &Client,
    obj: &CanonicalObject,
    workbook_id: &str,
    replacements: &Replacements,
) -> Result<RemoteObject> {
    let methods = methods(obj.kind);
    let mut body = replace_in_spec(&obj.spec, replacements);
    match obj.kind {
        ObjectKind::WizardChart | ObjectKind::QlChart => {
            body.shift_remove("mode");
            body.insert("name".into(), json!(obj.title));
            body.insert("workbookId".into(), json!(workbook_id));
        }
        ObjectKind::Dashboard | ObjectKind::EditorChart => {
            let entry = entry_of(&mut body, obj)?;
            entry.insert("name".into(), json!(obj.title));
            entry.insert("workbookId".into(), json!(workbook_id));
            set_default(&mut body, "mode", "save");
        }
        ObjectKind::Connection | ObjectKind::Dataset => {
            set_default(&mut body, "name", &obj.title);
            let key = if obj.kind == ObjectKind::Connection {
                "workbook_id"
            } else {
                "workbookId"
            };
            set_default(&mut body, key, workbook_id);
        }
    }
    let remote = remote_object(client.rpc(methods.create, Value::Object(body))?, "");
    if remote.remote_id.is_empty() {
        bail!(ApiError(format!(
            "{} response contains no object ID",
            methods.create
        )));
    }
    Ok(remote)
}

pub fn update(
    client: &Client,
    obj: &CanonicalObject,
    remote_id: &str,
    revision: Option<&str>,
    replacements: &Replacements,
) -> Result<RemoteObject> {
    let methods = methods(obj.kind);
    let mut body = replace_in_spec(&obj.spec, replacements);
    match obj.kind {
        ObjectKind::WizardChart | ObjectKind::QlChart => {
            body.insert("entryId".into(), json!(remote_id));
            set_default(&mut body, "mode", "save");
        }
        ObjectKind::Dashboard | ObjectKind::EditorChart => {
            let entry = entry_of(&mut body, obj)?;
            entry.insert("entryId".into(), json!(remote_id));
            if let Some(revision) = revision.filter(|revision| !revision.is_empty()) {
                entry.insert("revId".into(), json!(revision));
            }
            set_default(&mut body, "mode", "save");
        }
        ObjectKind::Connection | ObjectKind::Dataset => {
            body.insert(methods.id_field.into(), json!(remote_id));
        }
    }
    Ok(remote_object(
        client.rpc(methods.update, Value::Object(body))?,
        remote_id,
    ))
}

pub fn delete(client: &Client, kind: ObjectKind, remote_id: &str) -> Result<()> {
    let methods = methods(kind);
    client
        .rpc(methods.delete, json!({methods.id_field: remote_id}))
        .map(drop)
}
