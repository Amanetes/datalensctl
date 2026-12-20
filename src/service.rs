//! The `validate`, `plan`, `drift`, `apply` and `pull` commands.

use std::collections::{BTreeSet, HashMap};
use std::path::Path;

use anyhow::{Result, anyhow, bail};

use crate::api::{self, Client};
use crate::config::Environment;
use crate::graph::dependency_order;
use crate::model::{Action, Plan, StateEntry};
use crate::normalize::{Replacements, content_hash, replace_in_spec};
use crate::plan::{build_plan, desired_hash};
use crate::repository::{Repository, files};
use crate::state::StateBackend;

/// The commit the plan was built on: `apply` refuses a plan made on another commit.
/// Taken from `CI_COMMIT_SHA` in CI, otherwise from `git rev-parse HEAD`.
pub fn current_commit() -> Result<String> {
    if let Some(sha) = std::env::var("CI_COMMIT_SHA")
        .ok()
        .filter(|sha| !sha.trim().is_empty())
    {
        return Ok(sha.trim().to_string());
    }
    match std::process::Command::new("git")
        .args(["rev-parse", "HEAD"])
        .output()
    {
        Ok(output) if output.status.success() => {
            Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
        }
        _ => bail!("Cannot determine the current commit: run inside a git repository or set CI_COMMIT_SHA"),
    }
}

pub fn validate_repository(repo: &Repository, selection: Option<&Path>) -> Result<String> {
    let objects = repo.load(selection)?;
    dependency_order(&objects)?;
    let manifests = repo.manifests(selection)?;
    let dbt_models: BTreeSet<String> = match repo.root.parent() {
        Some(parent) => files(&parent.join("dbt/models"), |path| {
            path.extension().is_some_and(|e| e == "sql")
        })
        .iter()
        .filter_map(|path| Some(path.file_stem()?.to_str()?.to_string()))
        .collect(),
        None => BTreeSet::new(),
    };
    let strings = |manifest: &serde_json::Value, key: &str| -> BTreeSet<String> {
        let items = manifest["spec"][key].as_array().into_iter().flatten();
        items.filter_map(|item| item.as_str().map(String::from)).collect()
    };
    let mut errors = Vec::new();
    let mut manifest_ids = BTreeSet::new();
    for (path, manifest) in &manifests {
        let listed = strings(manifest, "objects");
        let missing: Vec<&str> = listed
            .iter()
            .filter(|id| !objects.contains_key(*id))
            .map(String::as_str)
            .collect();
        if !missing.is_empty() {
            errors.push(format!(
                "{}: objects not found: {}",
                path.display(),
                missing.join(", ")
            ));
        }
        manifest_ids.extend(listed);
        for model in manifest["spec"]["dbtModels"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|m| m.as_str())
        {
            if !dbt_models.contains(model) {
                errors.push(format!("{}: dbt model not found: {model}", path.display()));
            }
        }
    }
    if !objects.is_empty() && manifests.is_empty() {
        errors.push("No manifest.yml found for selected objects".to_string());
    }
    let unmanaged: Vec<&str> = objects
        .keys()
        .filter(|id| !manifest_ids.contains(*id))
        .map(String::as_str)
        .collect();
    if !unmanaged.is_empty() {
        errors.push(format!(
            "Objects missing from manifests: {}",
            unmanaged.join(", ")
        ));
    }
    if !errors.is_empty() {
        bail!("{}", errors.join("\n"));
    }
    Ok(format!("Validated {} objects", objects.len()))
}

pub fn make_plan(
    environment: &Environment,
    repo: &Repository,
    backend: &mut dyn StateBackend,
    client: &Client,
    workbook_id: &str,
    selection: Option<&Path>,
) -> Result<Plan> {
    validate_repository(repo, selection)?;
    let objects = repo.load(selection)?;
    let state = backend.load()?;
    // Files hold logical IDs instead of DataLens identifiers, both for managed objects and for
    // external ones (bindings); the API response is brought to the same form before comparing.
    let mut replacements: Replacements = state
        .objects
        .iter()
        .map(|(logical_id, entry)| (entry.remote_id.clone(), logical_id.clone()))
        .collect();
    for (logical_id, remote_id) in environment.resolve_bindings()? {
        replacements.insert(remote_id, logical_id);
    }
    build_plan(
        &environment.name,
        current_commit()?,
        &objects,
        &state,
        |obj, remote_id| api::get(client, obj.kind, remote_id, workbook_id),
        workbook_id,
        &replacements,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "одна команда CLI — один вызов со всеми её аргументами"
)]
pub fn apply_plan(
    plan: &Plan,
    environment: &Environment,
    repo: &Repository,
    backend: &mut dyn StateBackend,
    client: &Client,
    workbook_id: &str,
    selection: Option<&Path>,
    allow_delete: bool,
) -> Result<Vec<String>> {
    if plan.environment != environment.name {
        bail!("Plan is for {}, not {}", plan.environment, environment.name);
    }
    if plan.workbook_id != workbook_id {
        bail!("Plan is for workbook {}, not {workbook_id}", plan.workbook_id);
    }
    let head = current_commit()?;
    if plan.commit_sha != head {
        bail!("Plan commit {} differs from HEAD {head}", plan.commit_sha);
    }
    let objects = repo.load(selection)?;
    let ordered = dependency_order(&objects)?;
    if desired_hash(&ordered) != plan.desired_hash {
        bail!("Desired files changed after plan was created");
    }
    if plan
        .changes
        .iter()
        .any(|change| change.action == Action::Conflict)
    {
        bail!("Plan contains conflicts");
    }
    if plan.changes.iter().any(|change| change.action == Action::Delete) && !allow_delete {
        bail!("Plan contains deletes; rerun with explicit --allow-delete");
    }

    let mut state = backend.load()?;
    if state.serial != plan.state_serial {
        bail!(
            "State serial changed after plan: expected {}, got {}",
            plan.state_serial,
            state.serial
        );
    }
    // logical ID -> identifier in DataLens: external objects and managed ones already created.
    let mut replacements: Replacements = environment.resolve_bindings()?;
    for (logical_id, entry) in &state.objects {
        replacements.insert(logical_id.clone(), entry.remote_id.clone());
    }
    let changes: HashMap<&str, _> = plan
        .changes
        .iter()
        .map(|change| (change.logical_id.as_str(), change))
        .collect();
    let revision_changed = |planned: Option<&str>, latest: Option<&str>| {
        planned.is_some_and(|planned| !planned.is_empty() && latest != Some(planned))
    };
    let mut output = Vec::new();

    for obj in ordered {
        let id = &obj.logical_id;
        let change = changes
            .get(id.as_str())
            .ok_or_else(|| anyhow!("Plan has no change for {id}"))?;
        let current = || {
            state
                .objects
                .get(id)
                .cloned()
                .ok_or_else(|| anyhow!("No state entry for {id}"))
        };
        let remote = match change.action {
            Action::Create => api::create(client, obj, workbook_id, &replacements)?,
            Action::Noop | Action::Update => {
                // Edits made between plan and apply are caught even if the state did not change.
                let current = current()?;
                let latest = api::get(client, obj.kind, &current.remote_id, workbook_id)?;
                if revision_changed(change.remote_revision.as_deref(), latest.revision.as_deref()) {
                    bail!("Remote revision changed after plan: {id}");
                }
                if change.action == Action::Noop {
                    output.push(format!("= {id}"));
                    continue;
                }
                api::update(
                    client,
                    obj,
                    &current.remote_id,
                    latest.revision.as_deref(),
                    &replacements,
                )?
            }
            action => bail!("Unexpected action for managed object: {}", action.name()),
        };
        // The identifier and revision are saved before the read-back check: if it fails, the next
        // plan converges the change instead of creating a duplicate.
        let mut entry = StateEntry {
            content_hash: None,
            kind: Some(obj.kind),
            remote_id: remote.remote_id.clone(),
            revision: remote.revision,
            workbook_id: Some(workbook_id.to_string()),
        };
        state.objects.insert(id.clone(), entry.clone());
        replacements.insert(id.clone(), remote.remote_id.clone());
        backend.save(&mut state)?;

        let verified = api::get(client, obj.kind, &remote.remote_id, workbook_id)?;
        let reverse: Replacements = replacements
            .iter()
            .map(|(logical, remote)| (remote.clone(), logical.clone()))
            .collect();
        if replace_in_spec(&api::canonical_spec(obj.kind, &verified), &reverse) != obj.spec {
            bail!(
                "Read-after-write verification failed for {id}; remote canonical state differs from desired state"
            );
        }
        entry.content_hash = change.desired_hash.clone();
        entry.revision = verified.revision;
        entry.remote_id = verified.remote_id.clone();
        state.objects.insert(id.clone(), entry);
        replacements.insert(id.clone(), verified.remote_id);
        backend.save(&mut state)?;
        output.push(format!(
            "{} {id}",
            if change.action == Action::Create { "+" } else { "~" }
        ));
    }

    if allow_delete {
        for change in plan
            .changes
            .iter()
            .rev()
            .filter(|change| change.action == Action::Delete)
        {
            let Some(remote_id) = change.remote_id.as_deref().filter(|id| !id.is_empty()) else {
                continue;
            };
            let latest = api::get(client, change.kind, remote_id, workbook_id)?;
            if revision_changed(change.remote_revision.as_deref(), latest.revision.as_deref()) {
                bail!("Remote revision changed after plan: {}", change.logical_id);
            }
            api::delete(client, change.kind, remote_id)?;
            state.objects.remove(&change.logical_id);
            backend.save(&mut state)?;
            output.push(format!("- {}", change.logical_id));
        }
    }
    Ok(output)
}

/// Copies the state of DataLens into the files of objects that are already imported.
pub fn pull(
    repo: &Repository,
    backend: &mut dyn StateBackend,
    client: &Client,
    workbook_id: &str,
    selection: Option<&Path>,
    bindings: &Replacements,
) -> Result<Vec<String>> {
    let objects = repo.load(selection)?;
    let mut state = backend.load()?;
    let mut replacements: Replacements = state
        .objects
        .iter()
        .map(|(logical_id, entry)| (entry.remote_id.clone(), logical_id.clone()))
        .collect();
    for (logical_id, remote_id) in bindings {
        replacements.insert(remote_id.clone(), logical_id.clone());
    }
    let mut changed = Vec::new();
    for obj in dependency_order(&objects)? {
        let Some(entry) = state.objects.get(&obj.logical_id) else {
            bail!("No state entry for {}; run import first", obj.logical_id);
        };
        let remote = api::get(client, obj.kind, &entry.remote_id, workbook_id)?;
        let mut updated = obj.clone();
        updated.spec = replace_in_spec(&api::canonical_spec(obj.kind, &remote), &replacements);
        if updated.spec != obj.spec {
            Repository::write_object(&obj.path, &updated)?;
            changed.push(obj.logical_id.clone());
        }
        let entry = StateEntry {
            content_hash: Some(content_hash(&updated.to_value())),
            kind: Some(obj.kind),
            remote_id: remote.remote_id,
            revision: remote.revision,
            workbook_id: Some(workbook_id.to_string()),
        };
        state.objects.insert(obj.logical_id.clone(), entry);
    }
    if !objects.is_empty() {
        backend.save(&mut state)?;
    }
    Ok(changed)
}
