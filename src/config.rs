//! Environment configuration: `environments/<name>.yml`.

use std::path::Path;

use anyhow::{Context, Result, bail};
use indexmap::IndexMap;
use serde::Deserialize;
use serde_json::Value;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct StateConfig {
    pub backend: String,
    pub path: String,
    pub bucket: Option<String>,
    pub key: String,
    pub endpoint_url: Option<String>,
}

impl Default for StateConfig {
    fn default() -> Self {
        Self {
            backend: "local".into(),
            path: ".datalens-state/{environment}.json".into(),
            bucket: None,
            key: "datalens-state/{environment}.json".into(),
            endpoint_url: None,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Environment {
    #[serde(skip)]
    pub name: String,
    #[serde(deserialize_with = "scalar")]
    pub organization_id: String,
    #[serde(default)]
    pub collection_id: Option<String>,
    #[serde(default = "default_endpoint")]
    pub endpoint: String,
    #[serde(default = "default_token_env")]
    pub token_env: String,
    #[serde(default)]
    pub state: StateConfig,
    /// Logical ID of an external object -> environment variable holding its identifier.
    #[serde(default)]
    pub bindings: IndexMap<String, String>,
}

fn default_endpoint() -> String {
    "https://api.datalens.tech".into()
}

fn default_token_env() -> String {
    "DATALENS_IAM_TOKEN".into()
}

/// The organization ID may be written in YAML either as a string or as a number.
fn scalar<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    match Value::deserialize(deserializer)? {
        Value::String(text) => Ok(text),
        Value::Number(number) => Ok(number.to_string()),
        other => Err(serde::de::Error::custom(format!(
            "expected a string, got {other}"
        ))),
    }
}

/// Strings of the form `${NAME}` are replaced with the value of that environment variable.
fn expand(value: Value) -> Result<Value> {
    Ok(match value {
        Value::Object(map) => Value::Object(
            map.into_iter()
                .map(|(k, v)| Ok((k, expand(v)?)))
                .collect::<Result<_>>()?,
        ),
        Value::Array(items) => Value::Array(items.into_iter().map(expand).collect::<Result<_>>()?),
        Value::String(text) => match text.strip_prefix("${").and_then(|rest| rest.strip_suffix('}')) {
            Some(name) => Value::String(
                std::env::var(name).map_err(|_| anyhow::anyhow!("Environment variable {name} is not set"))?,
            ),
            None => Value::String(text),
        },
        other => other,
    })
}

impl Environment {
    pub fn load(root: &Path, name: &str) -> Result<Self> {
        let path = root.join("environments").join(format!("{name}.yml"));
        if !path.exists() {
            bail!("Configuration file not found: {}", path.display());
        }
        let text =
            std::fs::read_to_string(&path).with_context(|| format!("Cannot read {}", path.display()))?;
        let raw: Value = if text.trim().is_empty() {
            Value::Object(Default::default())
        } else {
            serde_saphyr::from_str(&text).with_context(|| format!("Invalid YAML in {}", path.display()))?
        };
        if !raw.is_object() {
            bail!("Expected a mapping in {}", path.display());
        }
        if raw.get("organizationId").is_none() {
            bail!("organizationId is required for environment {name}");
        }
        if raw.get("bindings").is_some_and(|bindings| !bindings.is_object()) {
            bail!("bindings must be a mapping of logical IDs to environment variables");
        }
        let mut config: Self = serde_json::from_value(expand(raw)?)
            .with_context(|| format!("Invalid environment config {}", path.display()))?;
        config.name = name.to_string();
        Ok(config)
    }

    pub fn token(&self) -> Result<String> {
        match std::env::var(&self.token_env) {
            Ok(token) if !token.is_empty() => Ok(token),
            _ => bail!("Environment variable {} is not set", self.token_env),
        }
    }

    /// Identifiers of external objects taken from environment variables: logical ID -> remote ID.
    pub fn resolve_bindings(&self) -> Result<IndexMap<String, String>> {
        let mut resolved = IndexMap::new();
        for (logical_id, env_name) in &self.bindings {
            match std::env::var(env_name) {
                Ok(value) if !value.is_empty() => resolved.insert(logical_id.clone(), value),
                _ => bail!("Binding {logical_id} requires environment variable {env_name}"),
            };
        }
        Ok(resolved)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load(text: &str) -> Result<Environment, String> {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("environments")).unwrap();
        std::fs::write(dir.path().join("environments/dev.yml"), text).unwrap();
        Environment::load(dir.path(), "dev").map_err(|error| error.to_string())
    }

    #[test]
    fn defaults_and_expansion() {
        let config =
            load("organizationId: 42\nendpoint: ${PATH}\nbindings:\n  connection.main: DL_CONN\n").unwrap();
        assert_eq!(
            (config.name.as_str(), config.organization_id.as_str()),
            ("dev", "42")
        );
        assert_eq!(config.endpoint, std::env::var("PATH").unwrap());
        assert_eq!(
            (config.token_env.as_str(), config.state.backend.as_str()),
            ("DATALENS_IAM_TOKEN", "local")
        );
        assert_eq!(config.bindings["connection.main"], "DL_CONN");
    }

    #[test]
    fn reports_bad_configs() {
        assert_eq!(
            load("").unwrap_err(),
            "organizationId is required for environment dev"
        );
        assert!(load("- a\n").unwrap_err().starts_with("Expected a mapping in "));
        assert_eq!(
            load("organizationId: o\nendpoint: ${DATALENSCTL_TEST_UNSET}\n").unwrap_err(),
            "Environment variable DATALENSCTL_TEST_UNSET is not set"
        );
        assert_eq!(
            load("organizationId: o\nbindings: [a]\n").unwrap_err(),
            "bindings must be a mapping of logical IDs to environment variables"
        );
    }
}
