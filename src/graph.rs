//! The order in which objects are applied, derived from the references between them.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Result, bail};

use crate::model::{CanonicalObject, Objects};

/// Topological sort: dependencies come before dependants; within a level, by kind and logical ID.
pub fn dependency_order(objects: &Objects) -> Result<Vec<&CanonicalObject>> {
    let mut missing = Vec::new();
    let mut incoming: BTreeMap<&str, usize> = objects.keys().map(|id| (id.as_str(), 0)).collect();
    let mut outgoing: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for obj in objects.values() {
        // Several references to the same object are one dependency.
        let targets: BTreeSet<&str> = obj.refs.values().map(String::as_str).collect();
        for target in targets {
            if !objects.contains_key(target) {
                missing.push(format!("{} -> {target}", obj.logical_id));
            } else if outgoing.entry(target).or_default().insert(&obj.logical_id) {
                *incoming.entry(&obj.logical_id).or_default() += 1;
            }
        }
    }
    if !missing.is_empty() {
        missing.sort();
        bail!("Missing internal references: {}", missing.join(", "));
    }

    let key = |id: &str| (objects[id].kind.rank(), objects[id].logical_id.as_str());
    let mut ready: BTreeSet<(u8, &str)> = incoming
        .iter()
        .filter(|(_, count)| **count == 0)
        .map(|(id, _)| key(id))
        .collect();
    let mut result = Vec::with_capacity(objects.len());
    while let Some((_, current)) = ready.pop_first() {
        result.push(&objects[current]);
        for dependent in outgoing.get(current).into_iter().flatten() {
            let count = incoming.entry(dependent).or_default();
            *count -= 1;
            if *count == 0 {
                ready.insert(key(dependent));
            }
        }
    }
    if result.len() != objects.len() {
        let cycle: Vec<&str> = incoming
            .iter()
            .filter(|(_, count)| **count > 0)
            .map(|(id, _)| *id)
            .collect();
        bail!("Dependency cycle: {}", cycle.join(", "));
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::ObjectKind;

    fn objects(spec: &[(&str, ObjectKind, &[&str])]) -> Objects {
        spec.iter()
            .map(|(id, kind, refs)| {
                let refs = refs
                    .iter()
                    .enumerate()
                    .map(|(i, target)| (format!("id:{i}"), target.to_string()));
                let obj = CanonicalObject {
                    logical_id: id.to_string(),
                    kind: *kind,
                    title: id.to_string(),
                    spec: Default::default(),
                    refs: refs.collect(),
                    path: Default::default(),
                };
                (id.to_string(), obj)
            })
            .collect()
    }

    fn order(objects: &Objects) -> Result<Vec<&str>, String> {
        dependency_order(objects)
            .map(|list| list.iter().map(|obj| obj.logical_id.as_str()).collect())
            .map_err(|error| error.to_string())
    }

    #[test]
    fn dependencies_come_first() {
        let objects = objects(&[
            ("dashboard.a", ObjectKind::Dashboard, &["chart.b", "dataset.c"]),
            ("chart.b", ObjectKind::WizardChart, &["dataset.c"]),
            ("dataset.c", ObjectKind::Dataset, &[]),
            ("connection.z", ObjectKind::Connection, &[]),
        ]);
        assert_eq!(
            order(&objects).unwrap(),
            ["connection.z", "dataset.c", "chart.b", "dashboard.a"]
        );
    }

    #[test]
    fn two_refs_to_one_object_are_not_a_cycle() {
        let objects = objects(&[
            ("dashboard.a", ObjectKind::Dashboard, &["dataset.c", "dataset.c"]),
            ("dataset.c", ObjectKind::Dataset, &[]),
        ]);
        assert_eq!(order(&objects).unwrap(), ["dataset.c", "dashboard.a"]);
    }

    #[test]
    fn reports_missing_and_cycles() {
        let missing = objects(&[("chart.b", ObjectKind::WizardChart, &["dataset.c"])]);
        assert_eq!(
            order(&missing).unwrap_err(),
            "Missing internal references: chart.b -> dataset.c"
        );
        let cycle = objects(&[
            ("chart.a", ObjectKind::WizardChart, &["chart.b"]),
            ("chart.b", ObjectKind::WizardChart, &["chart.a"]),
        ]);
        assert_eq!(order(&cycle).unwrap_err(), "Dependency cycle: chart.a, chart.b");
    }
}
