//! Objects and manifests in the `workbooks/` directory.

use std::cell::OnceCell;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use jsonschema::Validator;
use serde::Deserialize;
use serde_json::{Map, Value};
use walkdir::WalkDir;

use crate::model::{CanonicalObject, ObjectKind, Objects};
use crate::normalize::find_secret_paths;

pub struct Repository {
    pub root: PathBuf,
    object_schema: OnceCell<Validator>,
}

#[derive(Deserialize)]
struct RawObject {
    kind: ObjectKind,
    metadata: Metadata,
    spec: Map<String, Value>,
    #[serde(default)]
    refs: std::collections::BTreeMap<String, String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Metadata {
    logical_id: String,
    title: String,
}

pub fn read(path: &Path) -> Result<String> {
    std::fs::read_to_string(path).with_context(|| format!("Cannot read {}", path.display()))
}

pub fn read_json(path: &Path) -> Result<Value> {
    serde_json::from_str(&read(path)?).with_context(|| format!("Invalid JSON in {}", path.display()))
}

/// Writes a file, creating missing directories.
pub fn write(path: &Path, text: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("Cannot create {}", parent.display()))?;
    }
    std::fs::write(path, text).with_context(|| format!("Cannot write {}", path.display()))
}

/// Files under `base` (recursively, in name order) that pass the filter.
pub fn files(base: &Path, accept: impl Fn(&Path) -> bool) -> Vec<PathBuf> {
    WalkDir::new(base)
        .sort_by_file_name()
        .into_iter()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_file() && accept(entry.path()))
        .map(walkdir::DirEntry::into_path)
        .collect()
}

fn file_name(path: &Path) -> &str {
    path.file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default()
}

fn check(validator: &Validator, value: &Value, path: &Path) -> Result<()> {
    validator.validate(value).map_err(|error| {
        let place = error.instance_path().to_string();
        let place = if place.is_empty() {
            String::new()
        } else {
            format!(" at {place}")
        };
        anyhow!("Schema violation in {}{place}: {error}", path.display())
    })
}

const OBJECT_SCHEMA: &str = include_str!("../schemas/object.schema.json");
const MANIFEST_SCHEMA: &str = include_str!("../schemas/manifest.schema.json");

impl Repository {
    pub fn new(root: PathBuf) -> Self {
        Self {
            root,
            object_schema: OnceCell::new(),
        }
    }

    /// The schema from `<root>/schemas/<name>` if that file exists, otherwise the one built into the binary.
    fn schema(&self, name: &str, embedded: &str) -> Result<Validator> {
        let path = self.root.join("schemas").join(name);
        let (raw, origin) = if path.exists() {
            (read_json(&path)?, path.display().to_string())
        } else {
            (serde_json::from_str(embedded)?, format!("built-in {name}"))
        };
        jsonschema::validator_for(&raw).map_err(|error| anyhow!("Invalid schema {origin}: {error}"))
    }

    fn base(&self, selection: Option<&Path>) -> PathBuf {
        self.root.join(selection.unwrap_or(Path::new("workbooks")))
    }

    /// All objects under `selection` (`workbooks/` by default), by logical ID.
    pub fn load(&self, selection: Option<&Path>) -> Result<Objects> {
        let is_object = |path: &Path| {
            let name = file_name(path);
            name.ends_with(".json")
                && !name.ends_with(".plan.json")
                && !path.components().any(|part| part.as_os_str() == "schemas")
        };
        let mut objects = Objects::new();
        for path in files(&self.base(selection), is_object) {
            let obj = self.load_object(&path)?;
            if let Some(existing) = objects.get(&obj.logical_id) {
                bail!(
                    "Duplicate logicalId {}: {}, {}",
                    obj.logical_id,
                    existing.path.display(),
                    path.display()
                );
            }
            objects.insert(obj.logical_id.clone(), obj);
        }
        Ok(objects)
    }

    pub fn load_object(&self, path: &Path) -> Result<CanonicalObject> {
        let raw = read_json(path)?;
        if self.object_schema.get().is_none() {
            let _ = self
                .object_schema
                .set(self.schema("object.schema.json", OBJECT_SCHEMA)?);
        }
        if let Some(schema) = self.object_schema.get() {
            check(schema, &raw, path)?;
        }
        let mut secrets = Vec::new();
        find_secret_paths(&raw, "$", &mut secrets);
        if !secrets.is_empty() {
            bail!(
                "Secret-looking values in {}: {}",
                path.display(),
                secrets.join(", ")
            );
        }
        let raw: RawObject =
            serde_json::from_value(raw).with_context(|| format!("Invalid object {}", path.display()))?;
        Ok(CanonicalObject {
            logical_id: raw.metadata.logical_id,
            kind: raw.kind,
            title: raw.metadata.title,
            spec: raw.spec,
            refs: raw.refs,
            path: path.to_path_buf(),
        })
    }

    /// Workbook manifests under `selection`, validated against the schema.
    pub fn manifests(&self, selection: Option<&Path>) -> Result<Vec<(PathBuf, Value)>> {
        let schema = self.schema("manifest.schema.json", MANIFEST_SCHEMA)?;
        let mut result = Vec::new();
        for path in files(&self.base(selection), |path| file_name(path) == "manifest.yml") {
            let raw: Value = serde_saphyr::from_str(&read(&path)?)
                .with_context(|| format!("Invalid YAML in {}", path.display()))?;
            check(&schema, &raw, &path)?;
            result.push((path, raw));
        }
        Ok(result)
    }

    pub fn write_object(path: &Path, obj: &CanonicalObject) -> Result<()> {
        write(path, &format!("{:#}\n", obj.to_value()))
    }
}
