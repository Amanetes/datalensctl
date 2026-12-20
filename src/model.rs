//! DataLens objects, environment state and the plan.

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

pub const API_VERSION: &str = "datalensctl/v1alpha1";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ObjectKind {
    Connection,
    Dataset,
    WizardChart,
    QlChart,
    EditorChart,
    Dashboard,
}

impl ObjectKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Connection => "connection",
            Self::Dataset => "dataset",
            Self::WizardChart => "wizard-chart",
            Self::QlChart => "ql-chart",
            Self::EditorChart => "editor-chart",
            Self::Dashboard => "dashboard",
        }
    }

    /// Creation order: connections, datasets, charts, dashboards.
    pub fn rank(self) -> u8 {
        match self {
            Self::Connection => 0,
            Self::Dataset => 1,
            Self::WizardChart | Self::QlChart | Self::EditorChart => 2,
            Self::Dashboard => 3,
        }
    }

    pub fn is_chart(self) -> bool {
        self.rank() == 2
    }

    /// The kind by the logical ID prefix, for old state entries that do not store the kind.
    pub fn from_logical_id(logical_id: &str) -> Self {
        match logical_id.split('.').next().unwrap_or_default() {
            "connection" => Self::Connection,
            "dataset" => Self::Dataset,
            "chart" | "wizard-chart" => Self::WizardChart,
            "ql-chart" => Self::QlChart,
            "editor-chart" => Self::EditorChart,
            _ => Self::Dashboard,
        }
    }
}

#[derive(Clone, Debug)]
pub struct CanonicalObject {
    pub logical_id: String,
    pub kind: ObjectKind,
    pub title: String,
    pub spec: Map<String, Value>,
    pub refs: BTreeMap<String, String>,
    pub path: PathBuf,
}

impl CanonicalObject {
    /// The contents of an object file.
    pub fn to_value(&self) -> Value {
        let mut value = json!({
            "apiVersion": API_VERSION,
            "kind": self.kind,
            "metadata": {"logicalId": self.logical_id, "title": self.title},
            "spec": self.spec,
        });
        if !self.refs.is_empty() {
            value["refs"] = json!(self.refs);
        }
        value
    }
}

pub type Objects = BTreeMap<String, CanonicalObject>;

/// An API response to reading or writing an object.
pub struct RemoteObject {
    pub remote_id: String,
    pub revision: Option<String>,
    pub payload: Map<String, Value>,
}

// Fields follow the alphabetical order of the JSON keys, which keeps the state file stable byte for byte.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StateEntry {
    #[serde(default)]
    pub content_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<ObjectKind>,
    pub remote_id: String,
    #[serde(default)]
    pub revision: Option<String>,
    #[serde(default)]
    pub workbook_id: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct EnvironmentState {
    #[serde(default)]
    pub objects: BTreeMap<String, StateEntry>,
    #[serde(default)]
    pub serial: u64,
    #[serde(default = "state_version")]
    pub version: u32,
}

fn state_version() -> u32 {
    1
}

impl Default for EnvironmentState {
    fn default() -> Self {
        Self {
            objects: BTreeMap::new(),
            serial: 0,
            version: 1,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Action {
    #[serde(rename = "create")]
    Create,
    #[serde(rename = "update")]
    Update,
    #[serde(rename = "no-op")]
    Noop,
    #[serde(rename = "delete")]
    Delete,
    #[serde(rename = "conflict")]
    Conflict,
}

impl Action {
    pub fn name(self) -> &'static str {
        Self::ALL
            .iter()
            .find(|item| item.0 == self)
            .map_or("", |item| item.1)
    }

    pub const ALL: [(Self, &str, &str); 5] = [
        (Self::Create, "create", "+"),
        (Self::Update, "update", "~"),
        (Self::Noop, "no-op", "="),
        (Self::Delete, "delete", "-"),
        (Self::Conflict, "conflict", "!"),
    ];
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PlannedChange {
    pub logical_id: String,
    pub kind: ObjectKind,
    pub action: Action,
    pub desired_hash: Option<String>,
    #[serde(default)]
    pub remote_id: Option<String>,
    #[serde(default)]
    pub remote_revision: Option<String>,
    #[serde(default)]
    pub reason: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Plan {
    pub version: u32,
    pub environment: String,
    pub workbook_id: String,
    pub commit_sha: String,
    pub created_at: String,
    pub desired_hash: String,
    pub state_serial: u64,
    pub changes: Vec<PlannedChange>,
}
