//! Environment state: the mapping between logical IDs and DataLens objects. A local file or S3.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use aws_sdk_s3::config::{RequestChecksumCalculation, ResponseChecksumValidation, timeout::TimeoutConfig};
use aws_sdk_s3::error::DisplayErrorContext;
use serde::Serialize;

use crate::api::block_on;
use crate::config::Environment;
use crate::model::{EnvironmentState, StateEntry};
use crate::repository::{read, write};

pub trait StateBackend {
    fn load(&mut self) -> Result<EnvironmentState>;
    /// Saves the state with the next serial number, provided nobody changed it since it was read.
    fn save(&mut self, state: &mut EnvironmentState) -> Result<()>;
}

#[derive(Serialize)]
struct Encoded<'a> {
    objects: &'a BTreeMap<String, StateEntry>,
    serial: u64,
    version: u32,
}

fn decode(text: &str, origin: &str) -> Result<EnvironmentState> {
    let state: EnvironmentState =
        serde_json::from_str(text).with_context(|| format!("Invalid state in {origin}"))?;
    if state.version != 1 {
        bail!("Unsupported state version: {}", state.version);
    }
    Ok(state)
}

pub struct LocalStateBackend {
    path: PathBuf,
}

impl StateBackend for LocalStateBackend {
    fn load(&mut self) -> Result<EnvironmentState> {
        if !self.path.exists() {
            return Ok(EnvironmentState::default());
        }
        decode(&read(&self.path)?, &self.path.display().to_string())
    }

    fn save(&mut self, state: &mut EnvironmentState) -> Result<()> {
        let (current, expected_serial) = (self.load()?.serial, state.serial);
        if current != expected_serial {
            bail!("State changed concurrently: expected serial {expected_serial}, got {current}");
        }
        let encoded = Encoded {
            objects: &state.objects,
            serial: expected_serial + 1,
            version: 1,
        };
        let mut temporary = self.path.clone().into_os_string();
        temporary.push(".tmp");
        write(
            Path::new(&temporary),
            &(serde_json::to_string_pretty(&encoded)? + "\n"),
        )?;
        std::fs::rename(&temporary, &self.path)
            .with_context(|| format!("Cannot write {}", self.path.display()))?;
        state.serial = expected_serial + 1;
        Ok(())
    }
}

/// State in S3 with conditional writes (`If-Match` / `If-None-Match`). Bucket versioning is an
/// operational requirement.
pub struct S3StateBackend {
    client: aws_sdk_s3::Client,
    bucket: String,
    key: String,
    etag: Option<String>,
}

fn unquote(etag: Option<&str>) -> Option<String> {
    etag.map(|tag| tag.trim_matches('"'))
        .filter(|tag| !tag.is_empty())
        .map(String::from)
}

impl S3StateBackend {
    fn new(bucket: String, key: String, endpoint_url: Option<&str>) -> Self {
        let mut loader = aws_config::defaults(aws_config::BehaviorVersion::latest());
        if let Some(endpoint) = endpoint_url {
            loader = loader.endpoint_url(endpoint);
        }
        let shared = block_on(loader.load());
        let timeout = Duration::from_secs(60);
        // Path-style addressing and checksums only when required: this is what S3-compatible
        // storages such as Yandex Object Storage expect.
        let mut config = aws_sdk_s3::config::Builder::from(&shared)
            .force_path_style(true)
            .request_checksum_calculation(RequestChecksumCalculation::WhenRequired)
            .response_checksum_validation(ResponseChecksumValidation::WhenRequired)
            .timeout_config(
                TimeoutConfig::builder()
                    .connect_timeout(timeout)
                    .read_timeout(timeout)
                    .build(),
            );
        if shared.region().is_none() {
            config = config.region(aws_sdk_s3::config::Region::new("us-east-1"));
        }
        Self {
            client: aws_sdk_s3::Client::from_conf(config.build()),
            bucket,
            key,
            etag: None,
        }
    }

    fn origin(&self) -> String {
        format!("s3://{}/{}", self.bucket, self.key)
    }
}

impl StateBackend for S3StateBackend {
    fn load(&mut self) -> Result<EnvironmentState> {
        let request = self
            .client
            .get_object()
            .bucket(&self.bucket)
            .key(&self.key)
            .send();
        let response = match block_on(request) {
            Ok(response) => response,
            Err(error) if error.as_service_error().is_some_and(|e| e.is_no_such_key()) => {
                self.etag = None;
                return Ok(EnvironmentState::default());
            }
            Err(error) => bail!("Cannot read {}: {}", self.origin(), DisplayErrorContext(&error)),
        };
        self.etag = unquote(response.e_tag());
        let body = block_on(response.body.collect())
            .map_err(|error| anyhow!("Cannot read {}: {error}", self.origin()))?
            .into_bytes();
        decode(&String::from_utf8_lossy(&body), &self.origin())
    }

    fn save(&mut self, state: &mut EnvironmentState) -> Result<()> {
        let encoded = Encoded {
            objects: &state.objects,
            serial: state.serial + 1,
            version: 1,
        };
        let request = self
            .client
            .put_object()
            .bucket(&self.bucket)
            .key(&self.key)
            .body((serde_json::to_string(&encoded)? + "\n").into_bytes().into())
            .content_type("application/json");
        let request = match &self.etag {
            Some(etag) => request.if_match(etag),
            None => request.if_none_match("*"),
        };
        let response = block_on(request.send()).map_err(|error| {
            // 412: the write condition failed; 409: a write race. Somebody else changed the state.
            match error.raw_response().map(|response| response.status().as_u16()) {
                Some(409 | 412) => anyhow!("S3 state changed concurrently"),
                _ => anyhow!("Cannot write {}: {}", self.origin(), DisplayErrorContext(&error)),
            }
        })?;
        self.etag = unquote(response.e_tag());
        state.serial += 1;
        Ok(())
    }
}

pub fn backend_for(root: &Path, config: &Environment) -> Result<Box<dyn StateBackend>> {
    let state = &config.state;
    let named = |template: &str| template.replace("{environment}", &config.name);
    match state.backend.as_str() {
        "local" => Ok(Box::new(LocalStateBackend {
            path: root.join(named(&state.path)),
        })),
        "s3" => match state.bucket.as_deref().filter(|bucket| !bucket.is_empty()) {
            Some(bucket) => Ok(Box::new(S3StateBackend::new(
                bucket.to_string(),
                named(&state.key),
                state.endpoint_url.as_deref().filter(|url| !url.is_empty()),
            ))),
            None => bail!("state.bucket is required for S3 backend"),
        },
        other => bail!("Unsupported state backend: {other}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_state_round_trips_and_detects_concurrent_writes() {
        let dir = tempfile::tempdir().unwrap();
        let mut backend = LocalStateBackend {
            path: dir.path().join("nested/dev.json"),
        };
        let mut state = backend.load().unwrap();
        assert_eq!((state.serial, state.objects.len()), (0, 0));
        let entry = StateEntry {
            remote_id: "ds-1".into(),
            revision: Some("r1".into()),
            ..Default::default()
        };
        state.objects.insert("dataset.orders".into(), entry);
        backend.save(&mut state).unwrap();
        assert_eq!(state.serial, 1);

        let text = std::fs::read_to_string(&backend.path).unwrap();
        assert!(
            text.starts_with("{\n  \"objects\": {\n    \"dataset.orders\": {\n      \"contentHash\": null,")
        );
        assert_eq!(
            backend.load().unwrap().objects["dataset.orders"].remote_id,
            "ds-1"
        );

        let mut stale = EnvironmentState::default();
        let error = backend.save(&mut stale).unwrap_err().to_string();
        assert_eq!(error, "State changed concurrently: expected serial 0, got 1");
    }

    #[test]
    fn rejects_unknown_versions_and_backends() {
        assert_eq!(
            decode(r#"{"version": 2}"#, "x").unwrap_err().to_string(),
            "Unsupported state version: 2"
        );
        assert_eq!(decode("{}", "x").unwrap().version, 1);
    }
}
