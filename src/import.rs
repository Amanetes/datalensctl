//! The `import` and `import-collection` commands: bring existing workbooks into the repository.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde_json::{Map, Value, json};
use unicode_normalization::UnicodeNormalization;

use crate::api::{self, Client};
use crate::graph::dependency_order;
use crate::model::{API_VERSION, CanonicalObject, ObjectKind, Objects, StateEntry};
use crate::normalize::{Replacements, contains, content_hash, first_text, replace_in_spec, text, truthy};
use crate::repository::{Repository, write};
use crate::state::StateBackend;

const PAGE_SIZE: usize = 200;

pub struct CollectionWorkbook {
    pub workbook_id: String,
    pub title: String,
    pub relative_path: PathBuf,
}

/// Runs of allowed characters joined with `_`; an empty result becomes `object`.
fn collapse(text: &str, keep: impl Fn(char) -> bool) -> String {
    let parts: Vec<&str> = text.split(|c| !keep(c)).filter(|part| !part.is_empty()).collect();
    let joined = parts.join("_");
    let slug = joined.trim_matches('_');
    if slug.is_empty() {
        "object".into()
    } else {
        slug.into()
    }
}

/// An identifier made from a title: Latin letters, digits and `_`; Cyrillic is transliterated.
pub fn slug(value: &str) -> String {
    let transliterated: String = value
        .nfkc()
        .collect::<String>()
        .to_lowercase()
        .chars()
        .map(|c| {
            match c {
                'а' => "a",
                'б' => "b",
                'в' => "v",
                'г' => "g",
                'д' => "d",
                'е' => "e",
                'ё' => "yo",
                'ж' => "zh",
                'з' => "z",
                'и' => "i",
                'й' => "y",
                'к' => "k",
                'л' => "l",
                'м' => "m",
                'н' => "n",
                'о' => "o",
                'п' => "p",
                'р' => "r",
                'с' => "s",
                'т' => "t",
                'у' => "u",
                'ф' => "f",
                'х' => "h",
                'ц' => "ts",
                'ч' => "ch",
                'ш' => "sh",
                'щ' => "sch",
                'ъ' => "",
                'ы' => "y",
                'ь' => "",
                'э' => "e",
                'ю' => "yu",
                'я' => "ya",
                other => return other.to_string(),
            }
            .to_string()
        })
        .collect();
    collapse(&transliterated, |c| c.is_ascii_lowercase() || c.is_ascii_digit())
}

/// A file or directory name made from a title: letters of any alphabet, digits and `_`.
pub fn path_slug(value: &str) -> String {
    collapse(&value.to_lowercase().nfkc().collect::<String>(), |c| {
        c.is_alphanumeric() || c == '_'
    })
}

fn entry_kind(scope: &str, entry_type: &str) -> Option<ObjectKind> {
    let known = |name: &str| match name {
        "connection" => Some(ObjectKind::Connection),
        "dataset" => Some(ObjectKind::Dataset),
        "wizard" | "wizard-chart" => Some(ObjectKind::WizardChart),
        "ql" | "ql-chart" => Some(ObjectKind::QlChart),
        "editor" | "editor-chart" => Some(ObjectKind::EditorChart),
        "dash" | "dashboard" => Some(ObjectKind::Dashboard),
        _ => None,
    };
    known(entry_type)
        .or_else(|| known(scope))
        .or_else(|| match scope {
            "widget" if entry_type.contains("editor") => Some(ObjectKind::EditorChart),
            "widget" if entry_type.contains("ql") => Some(ObjectKind::QlChart),
            "widget" => Some(ObjectKind::WizardChart),
            _ => None,
        })
}

fn folder(kind: ObjectKind) -> &'static str {
    match kind {
        ObjectKind::Connection => "connections",
        ObjectKind::Dataset => "datasets",
        ObjectKind::Dashboard => "dashboards",
        _ => "charts",
    }
}

fn logical_prefix(kind: ObjectKind) -> &'static str {
    if kind.is_chart() { "chart" } else { kind.as_str() }
}

/// The list in a response under the `entries` or `items` key.
fn listing(response: &Map<String, Value>, method: &str) -> Result<Vec<Value>> {
    match ["entries", "items"]
        .iter()
        .filter_map(|key| response.get(*key))
        .find(|value| truthy(value))
    {
        None => Ok(Vec::new()),
        Some(Value::Array(items)) => Ok(items.clone()),
        Some(_) => bail!("{method} response contains no entries list"),
    }
}

/// All entries of a workbook together with their descriptions (`getEntries`).
fn workbook_entries(client: &Client, workbook_id: &str) -> Result<Vec<Map<String, Value>>> {
    let mut references = Vec::new();
    for page in 0.. {
        let payload = json!({"workbookId": workbook_id, "page": page, "pageSize": PAGE_SIZE});
        let entries = listing(&client.rpc("getWorkbookEntries", payload)?, "getWorkbookEntries")?;
        let full_page = entries.len() >= PAGE_SIZE;
        references.extend(entries.into_iter().filter_map(|item| match item {
            Value::Object(item) => Some(item),
            _ => None,
        }));
        if !full_page {
            break;
        }
    }

    let ids: Vec<String> = references
        .iter()
        .map(|item| text(item, "entryId"))
        .filter(|id| !id.is_empty())
        .collect();
    let mut details = HashMap::new();
    for chunk in ids.chunks(PAGE_SIZE) {
        let payload =
            json!({"ids": chunk, "includeData": false, "includeLinks": false, "pageSize": PAGE_SIZE});
        for item in listing(&client.rpc("getEntries", payload)?, "getEntries")? {
            if let Value::Object(item) = item
                && !text(&item, "entryId").is_empty()
            {
                details.insert(text(&item, "entryId"), item);
            }
        }
    }
    for item in &mut references {
        if let Some(detail) = details.get(&text(item, "entryId")) {
            item.extend(detail.clone());
        }
    }
    Ok(references)
}

/// Appends the object identifier to names that occur more than once.
fn disambiguate<K: std::hash::Hash + Eq + Clone>(items: &[(String, K, String)]) -> HashMap<String, String> {
    let mut counts: HashMap<&K, usize> = HashMap::new();
    for (_, key, _) in items {
        *counts.entry(key).or_default() += 1;
    }
    items
        .iter()
        .map(|(remote_id, key, name)| {
            let name = if counts[key] > 1 {
                format!("{name}__{}", slug(remote_id))
            } else {
                name.clone()
            };
            (remote_id.clone(), name)
        })
        .collect()
}

pub fn import_workbook(
    repo: &Repository,
    backend: &mut dyn StateBackend,
    client: &Client,
    workbook_id: &str,
    target: &Path,
    workbook_name: &str,
    logical_namespace: Option<&str>,
) -> Result<Vec<String>> {
    let mut discovered = Vec::new();
    for entry in workbook_entries(client, workbook_id)? {
        let kind = entry_kind(
            &text(&entry, "scope").to_lowercase(),
            &text(&entry, "type").to_lowercase(),
        );
        if let (Some(kind), Some(remote_id)) = (kind, first_text(&entry, &["entryId", "id"])) {
            let title = first_text(&entry, &["name", "title"]).unwrap_or_else(|| remote_id.clone());
            discovered.push((remote_id, kind, title));
        }
    }
    if discovered.is_empty() {
        bail!("No supported objects found in workbook");
    }

    let candidates: Vec<(String, String, String)> = discovered
        .iter()
        .map(|(remote_id, kind, title)| {
            let name = match logical_namespace {
                Some(namespace) if *kind != ObjectKind::Connection => {
                    format!("{}__{}", slug(namespace), slug(title))
                }
                _ => slug(title),
            };
            let base = format!("{}.{name}", logical_prefix(*kind));
            (remote_id.clone(), base.clone(), base)
        })
        .collect();
    let id_to_logical = disambiguate(&candidates);
    if id_to_logical.values().collect::<HashSet<_>>().len() != id_to_logical.len() {
        bail!("Logical IDs still collide after adding remote object IDs");
    }
    let files: Vec<(String, (&str, String), String)> = discovered
        .iter()
        .filter(|(_, kind, _)| *kind != ObjectKind::Connection)
        .map(|(remote_id, kind, title)| {
            (
                remote_id.clone(),
                (folder(*kind), path_slug(title)),
                path_slug(title),
            )
        })
        .collect();
    let file_names = disambiguate(&files);

    let mut state = backend.load()?;
    let mut imported = Objects::new();
    let mut external_bindings = Vec::new();
    for (remote_id, kind, title) in &discovered {
        let logical_id = &id_to_logical[remote_id];
        if *kind == ObjectKind::Connection {
            external_bindings.push(logical_id.clone());
            continue;
        }
        let remote = api::get(client, *kind, remote_id, workbook_id)?;
        let raw_spec = Value::Object(api::canonical_spec(*kind, &remote));
        // Identifiers of other objects of the workbook are replaced with their logical IDs.
        let referenced: Replacements = discovered
            .iter()
            .map(|(other, ..)| other)
            .filter(|other| *other != remote_id && contains(&raw_spec, other))
            .map(|other| (other.clone(), id_to_logical[other].clone()))
            .collect();
        let obj = CanonicalObject {
            logical_id: logical_id.clone(),
            kind: *kind,
            title: title.clone(),
            spec: replace_in_spec(raw_spec.as_object().unwrap_or(&Map::new()), &referenced),
            refs: referenced
                .iter()
                .filter(|(_, logical)| !logical.starts_with("connection."))
                .map(|(other, logical)| (format!("id:{other}"), logical.clone()))
                .collect(),
            path: target
                .join(folder(*kind))
                .join(format!("{}.json", file_names[remote_id])),
        };
        Repository::write_object(&obj.path, &obj)?;
        let entry = StateEntry {
            content_hash: Some(content_hash(&obj.to_value())),
            kind: Some(*kind),
            remote_id: remote.remote_id,
            revision: remote.revision,
            workbook_id: Some(workbook_id.to_string()),
        };
        state.objects.insert(logical_id.clone(), entry);
        imported.insert(logical_id.clone(), obj);
    }

    let ordered: Vec<&str> = dependency_order(&imported)?
        .iter()
        .map(|obj| obj.logical_id.as_str())
        .collect();
    let manifest = json!({
        "apiVersion": API_VERSION,
        "kind": "Workbook",
        "metadata": {
            "name": slug(workbook_name),
            "path": target.strip_prefix(&repo.root).unwrap_or(target).to_string_lossy(),
        },
        "spec": {"objects": ordered, "externalBindings": external_bindings},
    });
    // Long logical IDs stay plain strings instead of `>-` blocks.
    let options = serde_saphyr::ser_options! { prefer_block_scalars: false };
    let manifest =
        serde_saphyr::to_string_with_options(&manifest, options).context("Cannot serialize manifest")?;
    write(&target.join("manifest.yml"), &manifest)?;
    backend.save(&mut state)?;
    Ok(discovered
        .iter()
        .filter(|(_, kind, _)| *kind != ObjectKind::Connection)
        .map(|(remote_id, ..)| id_to_logical[remote_id].clone())
        .collect())
}

fn visit(
    client: &Client,
    collection_id: &str,
    relative_path: &Path,
    recursive: bool,
    visited: &mut HashSet<String>,
    discovered: &mut Vec<CollectionWorkbook>,
) -> Result<()> {
    if !visited.insert(collection_id.to_string()) {
        bail!("Collection cycle detected at {collection_id}");
    }
    let mut children = Vec::new();
    let mut page = String::new();
    loop {
        let mut payload = json!({
            "collectionId": collection_id,
            "mode": "all",
            "pageSize": PAGE_SIZE,
            "orderField": "title",
            "orderDirection": "asc",
        });
        if !page.is_empty() {
            payload["page"] = json!(page);
        }
        let response = client.rpc("getCollectionContent", payload)?;
        let Some(items) = response.get("items").and_then(Value::as_array) else {
            bail!("getCollectionContent response contains no items list");
        };
        for item in items.iter().filter_map(Value::as_object) {
            let title = text(item, "title").trim().to_string();
            let named = |id: String| if title.is_empty() { id } else { title.clone() };
            match text(item, "entity").to_lowercase().as_str() {
                "workbook" => {
                    let workbook_id = text(item, "workbookId");
                    if !workbook_id.is_empty() {
                        let title = named(workbook_id.clone());
                        let relative_path = relative_path.join(path_slug(&title));
                        discovered.push(CollectionWorkbook {
                            workbook_id,
                            title,
                            relative_path,
                        });
                    }
                }
                "collection" if recursive => {
                    let child_id = text(item, "collectionId");
                    if !child_id.is_empty() {
                        children.push((named(child_id.clone()), child_id));
                    }
                }
                _ => {}
            }
        }
        page = text(&response, "nextPageToken");
        if page.is_empty() {
            break;
        }
    }
    children.sort();
    for (title, child_id) in children {
        visit(
            client,
            &child_id,
            &relative_path.join(path_slug(&title)),
            recursive,
            visited,
            discovered,
        )?;
    }
    Ok(())
}

/// The workbooks of a collection (nested ones too with `recursive`), with paths that mirror its hierarchy.
pub fn discover_collection_workbooks(
    client: &Client,
    collection_id: &str,
    recursive: bool,
) -> Result<Vec<CollectionWorkbook>> {
    let mut discovered = Vec::new();
    visit(
        client,
        collection_id,
        Path::new(""),
        recursive,
        &mut HashSet::new(),
        &mut discovered,
    )?;
    discovered.sort_by(|a, b| (&a.relative_path, &a.workbook_id).cmp(&(&b.relative_path, &b.workbook_id)));
    let mut ids = HashSet::new();
    let mut path_counts: HashMap<PathBuf, usize> = HashMap::new();
    for workbook in &discovered {
        if !ids.insert(workbook.workbook_id.clone()) {
            bail!("Workbook listed more than once: {}", workbook.workbook_id);
        }
        *path_counts.entry(workbook.relative_path.clone()).or_default() += 1;
    }
    for workbook in &mut discovered {
        if path_counts[&workbook.relative_path] > 1 {
            let mut name = workbook.relative_path.clone().into_os_string();
            name.push(format!("__{}", slug(&workbook.workbook_id)));
            workbook.relative_path = name.into();
        }
    }
    if discovered
        .iter()
        .map(|workbook| &workbook.relative_path)
        .collect::<HashSet<_>>()
        .len()
        != discovered.len()
    {
        bail!("Workbook paths still collide after adding workbook IDs");
    }
    Ok(discovered)
}

/// Imports every workbook of a collection; returns each one with the number of its objects.
pub fn import_collection(
    repo: &Repository,
    backend: &mut dyn StateBackend,
    client: &Client,
    collection_id: &str,
    target: &Path,
    recursive: bool,
) -> Result<Vec<(CollectionWorkbook, usize)>> {
    let workbooks = discover_collection_workbooks(client, collection_id, recursive)?;
    if workbooks.is_empty() {
        bail!("No workbooks found in collection");
    }
    let mut results = Vec::new();
    for workbook in workbooks {
        let namespace = workbook
            .relative_path
            .to_string_lossy()
            .replace(['/', '\\'], "__");
        let path = target.join(&workbook.relative_path);
        let imported = import_workbook(
            repo,
            backend,
            client,
            &workbook.workbook_id,
            &path,
            &workbook.title,
            Some(&namespace),
        )?;
        results.push((workbook, imported.len()));
    }
    Ok(results)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugs() {
        assert_eq!(slug("Отчёт по рейсам №1"), "otchyot_po_reysam_no1");
        assert_eq!(slug("  Sales / Q1  "), "sales_q1");
        assert_eq!(slug("!!!"), "object");
        assert_eq!(path_slug("Отчёт по рейсам №1 (2024)"), "отчёт_по_рейсам_No1_2024");
        assert_eq!(path_slug("_a_ _b_"), "a___b");
    }

    #[test]
    fn entry_kinds() {
        assert_eq!(
            entry_kind("widget", "graph_wizard_node"),
            Some(ObjectKind::WizardChart)
        );
        assert_eq!(entry_kind("widget", "table_ql_node"), Some(ObjectKind::QlChart));
        assert_eq!(entry_kind("widget", "editor_node"), Some(ObjectKind::EditorChart));
        assert_eq!(entry_kind("dash", ""), Some(ObjectKind::Dashboard));
        assert_eq!(entry_kind("folder", ""), None);
    }
}
