//! Initial setup of a directory and management of environment files: `init`, `env add|list|check`.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde_json::Value;

use crate::config::Environment;
use crate::repository::{files, read, write};

const IGNORED: [&str; 3] = [".datalens-state/", "*.plan.json", ".env"];

/// Parameters of a new environment.
pub struct NewEnvironment<'a> {
    pub name: &'a str,
    /// Bucket for the S3 state; `None` keeps the state in a local file.
    pub bucket: Option<&'a str>,
    pub endpoint_url: Option<&'a str>,
    /// Pairs of logical ID and variable name.
    pub bindings: &'a [(String, String)],
}

/// `dev` -> `DEV`, `prod-eu` -> `PROD_EU`: the part of environment variable names.
fn var_part(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_uppercase()
            } else {
                '_'
            }
        })
        .collect()
}

fn environment_yaml(env: &NewEnvironment) -> String {
    let part = var_part(env.name);
    let mut text = format!(
        "# DataLens environment \"{}\". A value like ${{NAME}} is read from the environment variable NAME.\n\
         organizationId: ${{DATALENS_ORGANIZATION_ID}}\n\
         # Collection for `import-collection`:\n\
         # collectionId: ${{DATALENS_{part}_COLLECTION_ID}}\n\
         tokenEnv: DATALENS_IAM_TOKEN\n\
         state:\n",
        env.name
    );
    match env.bucket {
        Some(bucket) => {
            text +=
                &format!("  backend: s3\n  bucket: {bucket}\n  key: datalens-state/{{environment}}.json\n");
            if let Some(url) = env.endpoint_url {
                text += &format!("  endpointUrl: {url}\n");
            }
        }
        None => text += "  backend: local\n  path: .datalens-state/{environment}.json\n",
    }
    text += "# Objects that are not managed here: name used in the files -> variable with the real ID.\n";
    if env.bindings.is_empty() {
        text += &format!("bindings: {{}}\n#   connection.main: DATALENS_{part}_CONNECTION_ID\n");
    } else {
        text += "bindings:\n";
        for (logical_id, variable) in env.bindings {
            text += &format!("  {logical_id}: {variable}\n");
        }
    }
    text
}

fn environment_path(root: &Path, name: &str) -> PathBuf {
    root.join("environments").join(format!("{name}.yml"))
}

/// Creates `environments/<name>.yml`; an existing file is left alone.
pub fn add_environment(root: &Path, env: &NewEnvironment) -> Result<PathBuf> {
    let valid = env.name.starts_with(|c: char| c.is_ascii_lowercase())
        && env
            .name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "-_".contains(c));
    if !valid {
        bail!(
            "Environment name must start with a letter and contain only a-z, 0-9, '-' and '_': {}",
            env.name
        );
    }
    let path = environment_path(root, env.name);
    if path.exists() {
        bail!("Environment already exists: {}", path.display());
    }
    write(&path, &environment_yaml(env))?;
    Ok(path)
}

/// Creates a directory with environments, the workbooks folder and `.gitignore` rules.
/// Returns report lines; existing files are never overwritten.
pub fn init(dir: &Path, environments: &[NewEnvironment]) -> Result<Vec<String>> {
    let mut report = Vec::new();
    for env in environments {
        if environment_path(dir, env.name).exists() {
            report.push(format!("exists   environments/{}.yml", env.name));
        } else {
            add_environment(dir, env)?;
            report.push(format!("created  environments/{}.yml", env.name));
        }
    }
    let workbooks = dir.join("workbooks");
    if !workbooks.exists() {
        write(&workbooks.join(".gitkeep"), "")?;
        report.push("created  workbooks/".into());
    }
    let ignore = dir.join(".gitignore");
    let current = if ignore.exists() {
        read(&ignore)?
    } else {
        String::new()
    };
    let missing: Vec<&str> = IGNORED
        .into_iter()
        .filter(|rule| !current.lines().any(|line| line.trim() == *rule))
        .collect();
    if !missing.is_empty() {
        let separator = if current.is_empty() || current.ends_with('\n') {
            ""
        } else {
            "\n"
        };
        write(&ignore, &format!("{current}{separator}{}\n", missing.join("\n")))?;
        report.push(format!("updated  .gitignore ({})", missing.join(", ")));
    }
    Ok(report)
}

fn raw_environment(root: &Path, name: &str) -> Result<Value> {
    let path = environment_path(root, name);
    if !path.exists() {
        bail!("Configuration file not found: {}", path.display());
    }
    let text = read(&path)?;
    if text.trim().is_empty() {
        return Ok(Value::Object(Default::default()));
    }
    serde_saphyr::from_str(&text).with_context(|| format!("Invalid YAML in {}", path.display()))
}

fn environment_names(root: &Path) -> Vec<String> {
    let mut names: Vec<String> = files(&root.join("environments"), |path| {
        path.extension().is_some_and(|ext| ext == "yml")
    })
    .iter()
    .filter_map(|path| Some(path.file_stem()?.to_str()?.to_string()))
    .collect();
    names.sort();
    names
}

/// Lines of the form "name, where the state is kept".
pub fn list(root: &Path) -> Result<Vec<String>> {
    let names = environment_names(root);
    if names.is_empty() {
        bail!(
            "No environments in {}; run `datalensctl init`",
            root.join("environments").display()
        );
    }
    let width = names.iter().map(String::len).max().unwrap_or(0);
    names
        .iter()
        .map(|name| {
            let raw = raw_environment(root, name)?;
            let backend = raw["state"]["backend"].as_str().unwrap_or("local");
            Ok(format!("{name:width$}  state: {backend}"))
        })
        .collect()
}

fn placeholders(value: &Value, found: &mut BTreeSet<String>) {
    match value {
        Value::Object(map) => map.values().for_each(|item| placeholders(item, found)),
        Value::Array(items) => items.iter().for_each(|item| placeholders(item, found)),
        Value::String(text) => {
            if let Some(name) = text.strip_prefix("${").and_then(|rest| rest.strip_suffix('}')) {
                found.insert(name.to_string());
            }
        }
        _ => {}
    }
}

/// Checks that every variable the environment needs is set. Values are never printed.
/// Returns the report lines and whether everything is in order.
pub fn check(root: &Path, name: &str) -> Result<(Vec<String>, bool)> {
    let raw = raw_environment(root, name)?;
    let mut variables = BTreeSet::new();
    placeholders(&raw, &mut variables);
    variables.insert(
        raw["tokenEnv"]
            .as_str()
            .unwrap_or("DATALENS_IAM_TOKEN")
            .to_string(),
    );
    if let Some(bindings) = raw["bindings"].as_object() {
        variables.extend(bindings.values().filter_map(Value::as_str).map(String::from));
    }
    if raw["state"]["backend"] == "s3" {
        variables.extend(["AWS_ACCESS_KEY_ID", "AWS_SECRET_ACCESS_KEY"].map(String::from));
    }
    let is_set = |variable: &String| std::env::var(variable).is_ok_and(|value| !value.is_empty());
    let mut report: Vec<String> = variables
        .iter()
        .map(|variable| {
            format!(
                "{}  {variable}",
                if is_set(variable) { "ok     " } else { "missing" }
            )
        })
        .collect();
    let mut ready = variables.iter().all(is_set);
    if ready {
        match Environment::load(root, name) {
            Ok(_) => report.push(format!("Environment {name} is ready")),
            Err(error) => {
                report.push(format!("invalid  {error:#}"));
                ready = false;
            }
        }
    } else {
        report.push(format!(
            "Environment {name} is not ready: set the missing variables"
        ));
    }
    Ok((report, ready))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env<'a>(
        name: &'a str,
        bucket: Option<&'a str>,
        bindings: &'a [(String, String)],
    ) -> NewEnvironment<'a> {
        NewEnvironment {
            name,
            bucket,
            endpoint_url: bucket.map(|_| "https://storage.example"),
            bindings,
        }
    }

    #[test]
    fn init_creates_files_once() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(".gitignore"), "target\n.env").unwrap();
        let first = init(dir.path(), &[env("dev", None, &[])]).unwrap();
        assert_eq!(
            first,
            [
                "created  environments/dev.yml",
                "created  workbooks/",
                "updated  .gitignore (.datalens-state/, *.plan.json)"
            ]
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join(".gitignore")).unwrap(),
            "target\n.env\n.datalens-state/\n*.plan.json\n"
        );
        assert_eq!(
            init(dir.path(), &[env("dev", None, &[])]).unwrap(),
            ["exists   environments/dev.yml"]
        );
    }

    #[test]
    fn generated_environment_loads_and_reports_variables() {
        let dir = tempfile::tempdir().unwrap();
        let bindings = [("connection.main".to_string(), "DLCTL_TEST_CONN".to_string())];
        add_environment(
            dir.path(),
            &env("prod-eu", Some("${DLCTL_TEST_BUCKET}"), &bindings),
        )
        .unwrap();
        assert!(add_environment(dir.path(), &env("prod-eu", None, &[])).is_err());
        assert!(add_environment(dir.path(), &env("Bad name", None, &[])).is_err());
        assert_eq!(list(dir.path()).unwrap(), ["prod-eu  state: s3"]);

        let (report, ready) = check(dir.path(), "prod-eu").unwrap();
        assert!(!ready);
        for variable in [
            "DATALENS_ORGANIZATION_ID",
            "DLCTL_TEST_BUCKET",
            "DLCTL_TEST_CONN",
            "AWS_ACCESS_KEY_ID",
        ] {
            assert!(
                report.iter().any(|line| line.ends_with(variable)),
                "{variable}: {report:?}"
            );
        }
    }

    #[test]
    fn local_environment_is_valid_yaml() {
        let dir = tempfile::tempdir().unwrap();
        add_environment(dir.path(), &env("dev", None, &[])).unwrap();
        let raw = raw_environment(dir.path(), "dev").unwrap();
        assert_eq!(raw["state"]["backend"], "local");
        assert_eq!(raw["bindings"], serde_json::json!({}));
        assert!(raw.get("collectionId").is_none());
    }
}
