//! Canonical form of API responses: no runtime fields or secrets, with a stable hash.

use indexmap::IndexMap;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

/// String replacements: from -> to.
pub type Replacements = IndexMap<String, String>;

const RUNTIME_KEYS: [&str; 14] = [
    "entryId",
    "workbookId",
    "tenantId",
    "revId",
    "savedId",
    "publishedId",
    "createdAt",
    "createdBy",
    "updatedAt",
    "updatedBy",
    "created_at",
    "updated_at",
    "permissions",
    "isFavorite",
];
/// Secret field names in lower case without `_` and `-`, so that `access_token`, `accessToken` and
/// `access-token` are all recognised.
const SECRET_KEYS: [&str; 8] = [
    "password",
    "token",
    "accesstoken",
    "refreshtoken",
    "privatekey",
    "credentials",
    "secret",
    "apikey",
];
const UNORDERED_LIST_KEYS: [&str; 1] = ["ref_field_ids"];

fn is_secret(key: &str) -> bool {
    let name: String = key
        .chars()
        .filter(|c| !matches!(c, '_' | '-'))
        .flat_map(char::to_lowercase)
        .collect();
    SECRET_KEYS.contains(&name.as_str())
}

/// Keys are sorted, runtime fields and secrets are removed. List order is significant and kept.
pub fn normalize(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let mut result = Map::new();
            for key in keys {
                if RUNTIME_KEYS.contains(&key.as_str()) || is_secret(key) {
                    continue;
                }
                let mut item = normalize(&map[key]);
                if UNORDERED_LIST_KEYS.contains(&key.as_str())
                    && let Value::Array(items) = &mut item
                {
                    items.sort_by_cached_key(canonical_json);
                }
                result.insert(key.clone(), item);
            }
            Value::Object(result)
        }
        Value::Array(items) => Value::Array(items.iter().map(normalize).collect()),
        other => other.clone(),
    }
}

/// The same value with object keys sorted.
pub fn sorted(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut entries: Vec<(&String, &Value)> = map.iter().collect();
            entries.sort_by_key(|(key, _)| *key);
            Value::Object(
                entries
                    .into_iter()
                    .map(|(key, item)| (key.clone(), sorted(item)))
                    .collect(),
            )
        }
        Value::Array(items) => Value::Array(items.iter().map(sorted).collect()),
        other => other.clone(),
    }
}

/// Compact JSON with sorted keys.
pub fn canonical_json(value: &Value) -> String {
    sorted(value).to_string()
}

pub fn content_hash(value: &Value) -> String {
    Sha256::digest(canonical_json(value))
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Paths to non-empty values under keys that look like secrets.
pub fn find_secret_paths(value: &Value, path: &str, found: &mut Vec<String>) {
    match value {
        Value::Object(map) => {
            for (key, item) in map {
                let child = format!("{path}.{key}");
                let empty = matches!(item, Value::Null)
                    || matches!(item, Value::String(text) if text.is_empty() || text == "${REDACTED}");
                if is_secret(key) && !empty {
                    found.push(child.clone());
                }
                find_secret_paths(item, &child, found);
            }
        }
        Value::Array(items) => {
            for (index, item) in items.iter().enumerate() {
                find_secret_paths(item, &format!("{path}[{index}]"), found);
            }
        }
        _ => {}
    }
}

/// Replaces whole string values; keys are left alone.
pub fn replace_values(value: &Value, replacements: &Replacements) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| (k.clone(), replace_values(v, replacements)))
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.iter().map(|v| replace_values(v, replacements)).collect()),
        Value::String(text) => Value::String(replacements.get(text).unwrap_or(text).clone()),
        other => other.clone(),
    }
}

pub fn replace_in_spec(spec: &Map<String, Value>, replacements: &Replacements) -> Map<String, Value> {
    spec.iter()
        .map(|(k, v)| (k.clone(), replace_values(v, replacements)))
        .collect()
}

/// Whether the value contains a string equal to `needle` anywhere.
pub fn contains(value: &Value, needle: &str) -> bool {
    match value {
        Value::Object(map) => map.values().any(|item| contains(item, needle)),
        Value::Array(items) => items.iter().any(|item| contains(item, needle)),
        Value::String(text) => text == needle,
        _ => false,
    }
}

/// Truthiness of a JSON value: empty strings, lists and objects, `null`, `false` and zero are false.
pub fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64() != Some(0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
    }
}

/// A string field of an API response; numeric identifiers become text, anything else is empty.
pub fn text(map: &Map<String, Value>, key: &str) -> String {
    match map.get(key) {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Number(number)) if truthy(&map[key]) => number.to_string(),
        _ => String::new(),
    }
}

/// The first non-empty field of those listed.
pub fn first_text(map: &Map<String, Value>, keys: &[&str]) -> Option<String> {
    keys.iter()
        .map(|key| text(map, key))
        .find(|value| !value.is_empty())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn normalize_drops_runtime_and_secret_keys() {
        let raw = json!({
            "name": "Orders",
            "entryId": "x",
            "Password": "p",
            "accessToken": "t",
            "api-key": "k",
            "nextPageToken": "kept",
            "fields": [{"title": "b", "ref_field_ids": ["b", "a"], "updatedAt": 1}, {"title": "a"}],
        });
        let expected = json!({"fields": [{"ref_field_ids": ["a", "b"], "title": "b"}, {"title": "a"}], "name": "Orders", "nextPageToken": "kept"});
        assert_eq!(normalize(&raw).to_string(), expected.to_string());
    }

    #[test]
    fn canonical_json_and_hash_match_the_python_tool() {
        let value: Value = serde_json::from_str(r#"{"b": [1, {"d": "ё", "c": null}], "a": 1.5}"#).unwrap();
        assert_eq!(canonical_json(&value), r#"{"a":1.5,"b":[1,{"c":null,"d":"ё"}]}"#);
        assert_eq!(
            content_hash(&value),
            "f4c66c45a9127d0fdd9e91a464a89575b0b508d2a6a1f66049c7f0c7ec73703a"
        );
    }

    #[test]
    fn numbers_keep_their_exact_text() {
        let text = r#"{"big":12345678901234567890,"ratio":1e+16,"tiny":1e-07,"neg":-0.0}"#;
        assert_eq!(serde_json::from_str::<Value>(text).unwrap().to_string(), text);
    }

    #[test]
    fn finds_secrets_and_replaces_values() {
        let value = json!({"a": {"Token": "t", "password": "", "secret": "${REDACTED}"}, "list": [{"private_key": "k"}]});
        let mut found = Vec::new();
        find_secret_paths(&value, "$", &mut found);
        assert_eq!(found, ["$.a.Token", "$.list[0].private_key"]);

        let replacements = Replacements::from_iter([("ds-1".to_string(), "dataset.orders".to_string())]);
        let replaced = replace_values(&json!({"ds-1": ["ds-1", "ds-10", 1]}), &replacements);
        assert_eq!(replaced, json!({"ds-1": ["dataset.orders", "ds-10", 1]}));
        assert!(contains(&replaced, "ds-10") && !contains(&replaced, "ds-1"));
    }
}
