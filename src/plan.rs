//! The plan: a comparison of the repository files with the state of DataLens.

use std::path::Path;

use anyhow::{Context, Result};
use serde_json::Value;

use crate::api::{ApiError, canonical_spec};
use crate::graph::dependency_order;
use crate::model::{
    Action, CanonicalObject, EnvironmentState, ObjectKind, Objects, Plan, PlannedChange, RemoteObject,
};
use crate::normalize::{Replacements, content_hash, replace_in_spec};
use crate::repository::{read, write};

/// Hash of the whole desired state: `apply` uses it to check that the files have not changed since `plan`.
pub fn desired_hash(ordered: &[&CanonicalObject]) -> String {
    content_hash(&Value::Array(ordered.iter().map(|obj| obj.to_value()).collect()))
}

pub fn build_plan(
    environment: &str,
    commit_sha: String,
    objects: &Objects,
    state: &EnvironmentState,
    read_remote: impl Fn(&CanonicalObject, &str) -> Result<RemoteObject>,
    workbook_id: &str,
    remote_replacements: &Replacements,
) -> Result<Plan> {
    let ordered = dependency_order(objects)?;
    let mut changes = Vec::new();
    for obj in &ordered {
        let change =
            |action, remote_id: Option<&str>, remote_revision: Option<&str>, reason: Option<String>| {
                PlannedChange {
                    logical_id: obj.logical_id.clone(),
                    kind: obj.kind,
                    action,
                    desired_hash: Some(content_hash(&obj.to_value())),
                    remote_id: remote_id.map(String::from),
                    remote_revision: remote_revision.map(String::from),
                    reason,
                }
            };
        let Some(entry) = state.objects.get(&obj.logical_id) else {
            changes.push(change(Action::Create, None, None, None));
            continue;
        };
        let (remote_id, revision) = (Some(entry.remote_id.as_str()), entry.revision.as_deref());
        let remote = match read_remote(obj, &entry.remote_id) {
            Ok(remote) => remote,
            Err(error) if error.is::<ApiError>() => {
                let reason = format!("remote read failed: {error}");
                changes.push(change(Action::Conflict, remote_id, revision, Some(reason)));
                continue;
            }
            Err(error) => return Err(error),
        };
        let remote_spec = replace_in_spec(&canonical_spec(obj.kind, &remote), remote_replacements);
        let remote_revision = remote.revision.as_deref().filter(|revision| !revision.is_empty());
        let stale = revision.filter(|revision| !revision.is_empty());
        let (action, reason) = if stale.is_some() && remote_revision.is_some() && stale != remote_revision {
            (
                Action::Conflict,
                Some("remote revision differs from state".to_string()),
            )
        } else if remote_spec == obj.spec {
            (Action::Noop, None)
        } else {
            (Action::Update, None)
        };
        changes.push(change(action, remote_id, remote.revision.as_deref(), reason));
    }

    for (logical_id, entry) in &state.objects {
        if !objects.contains_key(logical_id) && entry.workbook_id.as_deref() == Some(workbook_id) {
            changes.push(PlannedChange {
                logical_id: logical_id.clone(),
                kind: entry
                    .kind
                    .unwrap_or_else(|| ObjectKind::from_logical_id(logical_id)),
                action: Action::Delete,
                desired_hash: None,
                remote_id: Some(entry.remote_id.clone()),
                remote_revision: entry.revision.clone(),
                reason: None,
            });
        }
    }
    Ok(Plan {
        version: 2,
        environment: environment.to_string(),
        workbook_id: workbook_id.to_string(),
        commit_sha,
        created_at: chrono::Utc::now()
            .format("%Y-%m-%dT%H:%M:%S%.6f+00:00")
            .to_string(),
        desired_hash: desired_hash(&ordered),
        state_serial: state.serial,
        changes,
    })
}

pub fn save_plan(plan: &Plan, path: &Path) -> Result<()> {
    write(path, &(serde_json::to_string_pretty(plan)? + "\n"))
}

pub fn load_plan(path: &Path) -> Result<Plan> {
    serde_json::from_str(&read(path)?).with_context(|| format!("Invalid plan {}", path.display()))
}

pub fn format_plan(plan: &Plan) -> String {
    let mut lines = vec![format!(
        "DataLens plan: {} / workbook {} @ {}",
        plan.environment, plan.workbook_id, plan.commit_sha
    )];
    let symbol = |action| {
        Action::ALL
            .iter()
            .find(|(item, ..)| *item == action)
            .map_or("?", |item| item.2)
    };
    for change in &plan.changes {
        let reason = change.reason.as_deref().filter(|reason| !reason.is_empty());
        let suffix = reason.map(|reason| format!(" — {reason}")).unwrap_or_default();
        let (mark, kind) = (symbol(change.action), change.kind.as_str());
        lines.push(format!("{mark} {} ({kind}){suffix}", change.logical_id));
    }
    let counts: Vec<String> = Action::ALL
        .iter()
        .map(|(action, name, _)| {
            (
                name,
                plan.changes
                    .iter()
                    .filter(|change| change.action == *action)
                    .count(),
            )
        })
        .filter(|(_, count)| *count > 0)
        .map(|(name, count)| format!("{name}={count}"))
        .collect();
    lines.push(format!("Summary: {}", counts.join(", ")));
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use anyhow::bail;
    use serde_json::json;

    use super::*;
    use crate::model::StateEntry;

    fn dataset(id: &str, value: i64) -> (String, CanonicalObject) {
        let obj = CanonicalObject {
            logical_id: id.to_string(),
            kind: ObjectKind::Dataset,
            title: id.to_string(),
            spec: json!({"value": value}).as_object().cloned().unwrap_or_default(),
            refs: Default::default(),
            path: Default::default(),
        };
        (id.to_string(), obj)
    }

    fn entry(remote_id: &str, revision: &str, kind: Option<ObjectKind>) -> StateEntry {
        StateEntry {
            content_hash: None,
            kind,
            remote_id: remote_id.to_string(),
            revision: Some(revision.to_string()),
            workbook_id: Some("wb".to_string()),
        }
    }

    #[test]
    fn plans_every_kind_of_change() {
        let ids = [
            "dataset.new",
            "dataset.same",
            "dataset.changed",
            "dataset.stale",
            "dataset.broken",
        ];
        let objects: Objects = ids.iter().map(|id| dataset(id, 1)).collect();
        let mut state = EnvironmentState::default();
        for id in &ids[1..] {
            state.objects.insert(id.to_string(), entry(id, "r1", None));
        }
        state
            .objects
            .insert("chart.gone".to_string(), entry("c-1", "r1", None));
        state.objects.insert(
            "chart.ql".to_string(),
            entry("c-2", "r1", Some(ObjectKind::QlChart)),
        );
        state.objects.insert(
            "dataset.other".to_string(),
            StateEntry {
                workbook_id: Some("other".into()),
                ..entry("o", "r1", None)
            },
        );

        let read_remote = |_: &CanonicalObject, remote_id: &str| {
            let (value, revision) = match remote_id {
                "dataset.same" => (1, "r1"),
                "dataset.changed" => (2, "r1"),
                "dataset.stale" => (1, "r2"),
                _ => bail!(ApiError("getDataset: HTTP 404".into())),
            };
            let payload = json!({"value": value, "revId": revision})
                .as_object()
                .cloned()
                .unwrap_or_default();
            Ok(RemoteObject {
                remote_id: remote_id.to_string(),
                revision: Some(revision.to_string()),
                payload,
            })
        };
        let plan = build_plan(
            "dev",
            "sha".into(),
            &objects,
            &state,
            read_remote,
            "wb",
            &Replacements::new(),
        )
        .unwrap();
        let summary: Vec<String> = plan
            .changes
            .iter()
            .map(|change| {
                format!(
                    "{} {} {}",
                    change.action.name(),
                    change.logical_id,
                    change.kind.as_str()
                )
            })
            .collect();
        assert_eq!(
            summary,
            [
                "conflict dataset.broken dataset",
                "update dataset.changed dataset",
                "create dataset.new dataset",
                "no-op dataset.same dataset",
                "conflict dataset.stale dataset",
                "delete chart.gone wizard-chart",
                "delete chart.ql ql-chart",
            ]
        );
        assert_eq!(
            plan.changes[0].reason.as_deref(),
            Some("remote read failed: getDataset: HTTP 404")
        );
        assert!(format_plan(&plan).ends_with("Summary: create=1, update=1, no-op=1, delete=2, conflict=2"));
    }

    #[test]
    fn remote_ids_are_compared_as_logical_ids() {
        let mut objects = Objects::new();
        let (id, mut chart) = dataset("chart.a", 1);
        chart.spec.insert("source".into(), json!("dataset.orders"));
        objects.insert(id, chart);
        let mut state = EnvironmentState::default();
        state
            .objects
            .insert("chart.a".to_string(), entry("c-1", "r1", None));
        let read_remote = |_: &CanonicalObject, _: &str| {
            let payload = json!({"value": 1, "source": "ds-1"})
                .as_object()
                .cloned()
                .unwrap_or_default();
            Ok(RemoteObject {
                remote_id: "c-1".into(),
                revision: Some("r1".into()),
                payload,
            })
        };
        let replacements = Replacements::from_iter([("ds-1".to_string(), "dataset.orders".to_string())]);
        let plan = build_plan(
            "dev",
            "sha".into(),
            &objects,
            &state,
            read_remote,
            "wb",
            &replacements,
        )
        .unwrap();
        assert_eq!(plan.changes[0].action, Action::Noop);
    }
}
