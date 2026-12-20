//! Keys and embeds for showing dashboards and charts privately.

use std::io::Write;
use std::path::Path;

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use crate::api::Client;
use crate::normalize::text;

/// Creates an embedding key and saves the private key to a new file with mode 0600.
pub fn create_embedding_secret(
    client: &Client,
    workbook_id: &str,
    title: &str,
    output: &Path,
) -> Result<String> {
    if let Some(parent) = output.parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("Cannot create {}", parent.display()))?;
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = match options.open(output) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            bail!("Refusing to overwrite existing secret file: {}", output.display())
        }
        Err(error) => bail!("Cannot create {}: {error}", output.display()),
    };
    let created = (|| {
        let result = client.rpc(
            "createEmbeddingSecret",
            json!({"title": title, "workbookId": workbook_id}),
        )?;
        let (id, key) = (text(&result, "embeddingSecretId"), text(&result, "privateKey"));
        if id.is_empty() || key.is_empty() {
            bail!("createEmbeddingSecret response contains no key");
        }
        let saved =
            json!({"embeddingSecretId": id, "privateKey": key, "title": title, "workbookId": workbook_id});
        writeln!(file, "{saved:#}").with_context(|| format!("Cannot write {}", output.display()))?;
        Ok(id)
    })();
    if created.is_err() {
        let _ = std::fs::remove_file(output);
    }
    created
}

/// A list from an API response that did not come as an object.
pub fn list_result(client: &Client, method: &str, payload: Value) -> Result<Value> {
    match client.rpc(method, payload)?.remove("value") {
        Some(value @ Value::Array(_)) => Ok(value),
        _ => bail!("{method} response is not a list"),
    }
}
