//! `datalensctl`: DataLens objects as code. Validate, plan, apply, import.

mod api;
mod config;
mod embedding;
mod graph;
mod import;
mod model;
mod normalize;
mod plan;
mod repository;
mod service;
mod setup;
mod state;

use std::io::{self, IsTerminal};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Result, bail};
use clap::{Args, CommandFactory, Parser, Subcommand, ValueEnum};
use serde::Serialize;
use serde_json::{Value, json};

use crate::api::Client;
use crate::config::Environment;
use crate::model::Action;
use crate::repository::Repository;

#[derive(Parser)]
#[command(
    name = "datalensctl",
    version,
    about = "Keep DataLens dashboards in Git",
    after_help = "Get started:
  datalensctl init                 create the configuration in this directory
  datalensctl env check dev        see which environment variables to set
  datalensctl import --env dev --workbook-id <ID> --target workbooks/sales --name sales
  datalensctl plan --env prod --workbook-id <ID> workbooks/sales

Docs: https://github.com/Amanetes/datalensctl"
)]
struct Cli {
    /// Directory with `environments/` and `workbooks/` [default: found from the current directory]
    #[arg(long, global = true, env = "DATALENSCTL_ROOT")]
    root: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Args)]
struct Remote {
    #[arg(long)]
    env: String,
    #[arg(long)]
    workbook_id: String,
}

#[derive(Subcommand)]
enum Command {
    /// Create the configuration: environments, the workbooks folder and .gitignore rules
    Init {
        /// Directory to set up
        #[arg(default_value = ".")]
        dir: PathBuf,
        /// Environments to create
        #[arg(long = "env", default_values = ["dev"])]
        environments: Vec<String>,
    },
    /// Manage environments
    Env {
        #[command(subcommand)]
        command: EnvCommand,
    },
    /// Print a shell completion script
    Completions { shell: clap_complete::Shell },
    /// Validate canonical objects and manifests
    Validate { selection: Option<PathBuf> },
    /// Compare the repository with DataLens and save a plan
    Plan {
        #[command(flatten)]
        remote: Remote,
        selection: Option<PathBuf>,
        #[arg(long, default_value = "datalens.plan.json")]
        out: PathBuf,
        #[arg(long)]
        report: Option<PathBuf>,
    },
    /// Update object files from DataLens
    Pull {
        #[command(flatten)]
        remote: Remote,
        selection: Option<PathBuf>,
    },
    /// Show differences between the repository and DataLens
    Drift {
        #[command(flatten)]
        remote: Remote,
        selection: Option<PathBuf>,
    },
    /// Apply a saved plan
    Apply {
        #[command(flatten)]
        remote: Remote,
        #[arg(long)]
        plan: PathBuf,
        #[arg(long)]
        allow_delete: bool,
        selection: Option<PathBuf>,
    },
    /// Import an existing workbook
    Import {
        #[command(flatten)]
        remote: Remote,
        #[arg(long)]
        target: PathBuf,
        #[arg(long)]
        name: String,
    },
    /// Import all workbooks from a collection
    ImportCollection {
        #[arg(long)]
        env: String,
        /// override collectionId from the environment config
        #[arg(long)]
        collection_id: Option<String>,
        #[arg(long)]
        target: PathBuf,
        #[arg(long)]
        recursive: bool,
    },
    /// Manage private embedding keys
    EmbeddingSecret {
        #[command(subcommand)]
        command: SecretCommand,
    },
    /// Manage private dashboard or chart embeddings
    Embed {
        #[command(subcommand)]
        command: EmbedCommand,
    },
}

#[derive(Subcommand)]
enum EnvCommand {
    /// List environments
    List,
    /// Create environments/<NAME>.yml
    Add {
        name: String,
        /// Keep the state in this S3 bucket instead of a local file; `${VAR}` reads a variable
        #[arg(long)]
        bucket: Option<String>,
        /// Address of the S3-compatible storage
        #[arg(long, requires = "bucket")]
        endpoint_url: Option<String>,
        /// External object: LOGICAL_ID=VARIABLE, for example connection.main=DATALENS_DEV_CONNECTION_ID
        #[arg(long = "bind", value_parser = binding)]
        bindings: Vec<(String, String)>,
    },
    /// Show which environment variables an environment needs and whether they are set
    Check { name: String },
}

fn binding(text: &str) -> Result<(String, String), String> {
    match text.split_once('=') {
        Some((logical_id, variable)) if !logical_id.is_empty() && !variable.is_empty() => {
            Ok((logical_id.to_string(), variable.to_string()))
        }
        _ => Err("expected LOGICAL_ID=VARIABLE".into()),
    }
}

#[derive(Subcommand)]
enum SecretCommand {
    Create {
        #[arg(long)]
        env: String,
        #[arg(long)]
        workbook_id: String,
        #[arg(long)]
        title: String,
        /// new JSON file for the private key (mode 0600)
        #[arg(long)]
        out: PathBuf,
    },
    List {
        #[arg(long)]
        env: String,
        #[arg(long)]
        workbook_id: String,
    },
    Delete {
        #[arg(long)]
        env: String,
        #[arg(long)]
        embedding_secret_id: String,
        /// confirm deletion
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Clone, Copy, PartialEq, ValueEnum)]
enum ParamsMode {
    EnableAll,
    DisableAll,
}

#[derive(Subcommand)]
enum EmbedCommand {
    Create {
        #[arg(long)]
        env: String,
        #[arg(long)]
        title: String,
        #[arg(long)]
        embedding_secret_id: String,
        #[arg(long)]
        entry_id: String,
        #[arg(long)]
        dependency_id: Vec<String>,
        #[arg(long)]
        unsigned_param: Vec<String>,
        #[arg(long)]
        private_param: Vec<String>,
        #[arg(long, value_enum, default_value = "enable-all")]
        params_mode: ParamsMode,
        #[arg(long)]
        enable_export: bool,
    },
    List {
        #[arg(long)]
        env: String,
        #[arg(long)]
        entry_id: String,
    },
    Delete {
        #[arg(long)]
        env: String,
        #[arg(long)]
        embed_id: String,
        /// confirm deletion
        #[arg(long)]
        yes: bool,
    },
}

/// Absolute path without symlinks; for a file that does not exist yet, just the absolute path.
fn resolve(path: &Path) -> PathBuf {
    path.canonicalize()
        .or_else(|_| std::path::absolute(path))
        .unwrap_or_else(|_| path.to_path_buf())
}

/// One-line JSON with sorted keys and a space after `,` and `:`.
fn one_line(value: &Value) -> String {
    struct Spaced;
    impl serde_json::ser::Formatter for Spaced {
        fn begin_array_value<W: ?Sized + io::Write>(&mut self, out: &mut W, first: bool) -> io::Result<()> {
            if first { Ok(()) } else { out.write_all(b", ") }
        }
        fn begin_object_key<W: ?Sized + io::Write>(&mut self, out: &mut W, first: bool) -> io::Result<()> {
            if first { Ok(()) } else { out.write_all(b", ") }
        }
        fn begin_object_value<W: ?Sized + io::Write>(&mut self, out: &mut W) -> io::Result<()> {
            out.write_all(b": ")
        }
    }
    let mut out = Vec::new();
    let written =
        normalize::sorted(value).serialize(&mut serde_json::Serializer::with_formatter(&mut out, Spaced));
    written
        .map(|()| String::from_utf8_lossy(&out).into_owned())
        .unwrap_or_default()
}

fn pretty(value: &Value) -> String {
    format!("{:#}", normalize::sorted(value))
}

fn connect(root: &Path, env: &str) -> Result<(Environment, Client)> {
    let config = Environment::load(root, env)?;
    let client = Client::new(&config.endpoint, &config.organization_id, &config.token()?)?;
    Ok((config, client))
}

/// The directory with `environments/`: searched upwards from the current one, the way git looks for `.git`; otherwise the current one.
///
/// The search stays inside the git repository, or inside the home directory when there is no
/// repository: an environment file sets the API address the token is sent to, so a foreign
/// directory higher up the tree (for example in `/tmp`) must not be picked up.
fn find_root() -> PathBuf {
    let current = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let boundary = current
        .ancestors()
        .find(|dir| dir.join(".git").exists())
        .or_else(|| current.ancestors().find(|dir| Some(*dir) == home.as_deref()));
    let Some(boundary) = boundary else {
        return current;
    };
    current
        .ancestors()
        .take_while(|dir| dir.starts_with(boundary))
        .find(|dir| dir.join("environments").is_dir())
        .unwrap_or(&current)
        .to_path_buf()
}

/// The plan for a terminal: the action mark at the start of a line is coloured.
fn show_plan(text: &str) {
    if !io::stdout().is_terminal() || std::env::var_os("NO_COLOR").is_some() {
        println!("{text}");
        return;
    }
    for line in text.lines() {
        let color = match line.as_bytes().first() {
            Some(b'+') => "32",
            Some(b'~') => "33",
            Some(b'-') => "31",
            Some(b'!') => "1;31",
            Some(b'=') => "2",
            _ => "",
        };
        if color.is_empty() {
            println!("{line}")
        } else {
            println!("\x1b[{color}m{line}\x1b[0m")
        }
    }
}

fn run(cli: Cli) -> Result<u8> {
    let root = resolve(&cli.root.unwrap_or_else(find_root));
    let repo = Repository::new(root.clone());
    match cli.command {
        Command::Init { dir, environments } => {
            let environments: Vec<_> = environments
                .iter()
                .map(|name| setup::NewEnvironment {
                    name,
                    bucket: None,
                    endpoint_url: None,
                    bindings: &[],
                })
                .collect();
            for line in setup::init(&dir, &environments)? {
                println!("{line}");
            }
            let first = environments.first().map_or("dev", |env| env.name);
            println!("\nNext steps:");
            println!("  1. Edit the files in {}", dir.join("environments").display());
            println!("  2. datalensctl env check {first}");
            println!(
                "  3. datalensctl import --env {first} --workbook-id <ID> --target workbooks/<name> --name <name>"
            );
        }
        Command::Env { command } => match command {
            EnvCommand::List => {
                for line in setup::list(&root)? {
                    println!("{line}");
                }
            }
            EnvCommand::Add {
                name,
                bucket,
                endpoint_url,
                bindings,
            } => {
                let path = setup::add_environment(
                    &root,
                    &setup::NewEnvironment {
                        name: &name,
                        bucket: bucket.as_deref(),
                        endpoint_url: endpoint_url.as_deref(),
                        bindings: &bindings,
                    },
                )?;
                println!("Created {}", path.display());
            }
            EnvCommand::Check { name } => {
                let (report, ready) = setup::check(&root, &name)?;
                for line in report {
                    println!("{line}");
                }
                return Ok(u8::from(!ready));
            }
        },
        Command::Completions { shell } => {
            clap_complete::generate(shell, &mut Cli::command(), "datalensctl", &mut io::stdout());
        }
        Command::Validate { selection } => {
            println!("{}", service::validate_repository(&repo, selection.as_deref())?);
        }
        Command::EmbeddingSecret { command } => match command {
            SecretCommand::Create {
                env,
                workbook_id,
                title,
                out,
            } => {
                let (_, client) = connect(&root, &env)?;
                let output = resolve(&out);
                let id = embedding::create_embedding_secret(&client, &workbook_id, &title, &output)?;
                println!(
                    "{}",
                    one_line(&json!({"embeddingSecretId": id, "privateKeyFile": resolve(&output)}))
                );
            }
            SecretCommand::List { env, workbook_id } => {
                let (_, client) = connect(&root, &env)?;
                let payload = json!({"workbookId": workbook_id});
                println!(
                    "{}",
                    pretty(&embedding::list_result(&client, "listEmbeddingSecrets", payload)?)
                );
            }
            SecretCommand::Delete {
                env,
                embedding_secret_id,
                yes,
            } => {
                let (_, client) = connect(&root, &env)?;
                if !yes {
                    bail!("Refusing to delete an embedding key without --yes");
                }
                let result = client.rpc(
                    "deleteEmbeddingSecret",
                    json!({"embeddingSecretId": embedding_secret_id}),
                )?;
                println!("{}", one_line(&Value::Object(result)));
            }
        },
        Command::Embed { command } => match command {
            EmbedCommand::Create {
                env,
                title,
                embedding_secret_id,
                entry_id,
                dependency_id,
                unsigned_param,
                private_param,
                params_mode,
                enable_export,
            } => {
                let (_, client) = connect(&root, &env)?;
                let payload = json!({
                    "title": title,
                    "embeddingSecretId": embedding_secret_id,
                    "entryId": entry_id,
                    "depsIds": dependency_id,
                    "unsignedParams": unsigned_param,
                    "privateParams": private_param,
                    "publicParamsMode": params_mode == ParamsMode::EnableAll,
                    "settings": {"enableExport": enable_export},
                });
                println!("{}", pretty(&Value::Object(client.rpc("createEmbed", payload)?)));
            }
            EmbedCommand::List { env, entry_id } => {
                let (_, client) = connect(&root, &env)?;
                let payload = json!({"entryId": entry_id});
                println!(
                    "{}",
                    pretty(&embedding::list_result(&client, "listEmbeds", payload)?)
                );
            }
            EmbedCommand::Delete { env, embed_id, yes } => {
                let (_, client) = connect(&root, &env)?;
                if !yes {
                    bail!("Refusing to delete an embedding without --yes");
                }
                println!(
                    "{}",
                    one_line(&Value::Object(
                        client.rpc("deleteEmbed", json!({"embedId": embed_id}))?
                    ))
                );
            }
        },
        Command::ImportCollection {
            env,
            collection_id,
            target,
            recursive,
        } => {
            let (config, client) = connect(&root, &env)?;
            let mut backend = state::backend_for(&root, &config)?;
            let Some(collection_id) = collection_id.or(config.collection_id).filter(|id| !id.is_empty())
            else {
                bail!(
                    "Collection ID is required: set collectionId in the environment config or pass --collection-id"
                );
            };
            let target = root.join(target);
            let results = import::import_collection(
                &repo,
                backend.as_mut(),
                &client,
                &collection_id,
                &target,
                recursive,
            )?;
            for (workbook, count) in &results {
                let path = target.join(&workbook.relative_path);
                println!(
                    "Imported {} ({}): {count} objects -> {}",
                    workbook.title,
                    workbook.workbook_id,
                    path.display()
                );
            }
            let total: usize = results.iter().map(|(_, count)| count).sum();
            println!("Imported {} workbooks, {total} objects", results.len());
        }
        Command::Import { remote, target, name } => {
            let (config, client) = connect(&root, &remote.env)?;
            let mut backend = state::backend_for(&root, &config)?;
            let target = root.join(target);
            let imported = import::import_workbook(
                &repo,
                backend.as_mut(),
                &client,
                &remote.workbook_id,
                &target,
                &name,
                None,
            )?;
            println!("Imported {} objects", imported.len());
        }
        Command::Pull { remote, selection } => {
            let (config, client) = connect(&root, &remote.env)?;
            let mut backend = state::backend_for(&root, &config)?;
            let bindings = config.resolve_bindings()?;
            let changed = service::pull(
                &repo,
                backend.as_mut(),
                &client,
                &remote.workbook_id,
                selection.as_deref(),
                &bindings,
            )?;
            println!("Changed {} objects", changed.len());
        }
        Command::Apply {
            remote,
            plan,
            allow_delete,
            selection,
        } => {
            let (config, client) = connect(&root, &remote.env)?;
            let mut backend = state::backend_for(&root, &config)?;
            let saved = plan::load_plan(&plan)?;
            let lines = service::apply_plan(
                &saved,
                &config,
                &repo,
                backend.as_mut(),
                &client,
                &remote.workbook_id,
                selection.as_deref(),
                allow_delete,
            )?;
            for line in lines {
                println!("{line}");
            }
        }
        Command::Drift { remote, selection } => {
            let (config, client) = connect(&root, &remote.env)?;
            let mut backend = state::backend_for(&root, &config)?;
            let plan = service::make_plan(
                &config,
                &repo,
                backend.as_mut(),
                &client,
                &remote.workbook_id,
                selection.as_deref(),
            )?;
            show_plan(&plan::format_plan(&plan));
            return Ok(
                if plan.changes.iter().any(|change| change.action != Action::Noop) {
                    2
                } else {
                    0
                },
            );
        }
        Command::Plan {
            remote,
            selection,
            out,
            report,
        } => {
            let (config, client) = connect(&root, &remote.env)?;
            let mut backend = state::backend_for(&root, &config)?;
            let plan = service::make_plan(
                &config,
                &repo,
                backend.as_mut(),
                &client,
                &remote.workbook_id,
                selection.as_deref(),
            )?;
            plan::save_plan(&plan, &out)?;
            let text = plan::format_plan(&plan);
            show_plan(&text);
            if let Some(report) = report {
                repository::write(&report, &format!("{text}\n"))?;
            }
            println!("Saved plan to {}", out.display());
            return Ok(
                if plan
                    .changes
                    .iter()
                    .any(|change| change.action == Action::Conflict)
                {
                    2
                } else {
                    0
                },
            );
        }
    }
    Ok(0)
}

fn main() -> ExitCode {
    match run(Cli::parse()) {
        Ok(code) => ExitCode::from(code),
        Err(error) => {
            eprintln!("error: {error:#}");
            ExitCode::from(1)
        }
    }
}
