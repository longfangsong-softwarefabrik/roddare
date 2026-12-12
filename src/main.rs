//! roddare: a cluster manager for a handful of machines on one network.
//!
//! One binary, two roles: the Coordinator (once per cluster) and the Keeper
//! (once per Machine). `roddare init` runs both for the first Machine;
//! `roddare join` runs only a Keeper.

mod client;
mod coordinator;
mod keeper;
mod placement;
mod state;
mod types;

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use types::*;

#[derive(Parser)]
#[command(name = "roddare", about = "A cluster manager for a handful of machines")]
struct Cli {
    /// Coordinator address used by client commands.
    #[arg(
        long,
        global = true,
        env = "RODDARE_COORDINATOR",
        default_value = "http://127.0.0.1:7777"
    )]
    coordinator: String,

    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Create the cluster on the first Machine and run its Keeper.
    Init {
        /// Name of this Machine.
        #[arg(long)]
        name: String,
        /// Address the Coordinator listens on.
        #[arg(long, default_value = "127.0.0.1:7777")]
        listen: String,
        /// Desired state file.
        #[arg(long, default_value = "desired-state.json")]
        state: PathBuf,
        /// Custom label for this Machine (k=v), repeatable.
        #[arg(long = "label", short = 'l')]
        labels: Vec<String>,
    },
    /// Add a Machine to an existing cluster and run its Keeper.
    Join {
        /// Coordinator address, e.g. 192.168.1.10:7777.
        coordinator_addr: String,
        /// Name of this Machine.
        #[arg(long)]
        name: String,
        /// Custom label for this Machine (k=v), repeatable.
        #[arg(long = "label", short = 'l')]
        labels: Vec<String>,
    },
    /// Declare and inspect Services.
    Service {
        #[command(subcommand)]
        cmd: ServiceCmd,
    },
    /// Inspect Machines.
    Machine {
        #[command(subcommand)]
        cmd: MachineCmd,
    },
}

#[derive(Subcommand)]
enum ServiceCmd {
    /// Declare a Container Service; on an existing name, updates it.
    Run {
        /// Unique Service name.
        name: String,
        /// Image from a public registry.
        #[arg(long)]
        image: String,
        /// Environment variable (K=V), repeatable.
        #[arg(long = "env")]
        env: Vec<String>,
        /// Placement constraint: only this Machine may run the Service.
        #[arg(long)]
        on: Option<String>,
        /// Placement constraint: label equality (k=v), repeatable.
        #[arg(long = "constraint")]
        constraints: Vec<String>,
        /// Command for the container, after `--`.
        #[arg(last = true, trailing_var_arg = true, allow_hyphen_values = true)]
        command: Vec<String>,
    },
    /// List Services.
    Ls,
    /// Remove a Service.
    Rm { name: String },
}

#[derive(Subcommand)]
enum MachineCmd {
    /// List Machines.
    Ls,
    /// Add or remove custom labels (k=v to add, k- to remove), repeatable.
    Label {
        machine: String,
        #[arg(required = true)]
        changes: Vec<String>,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.cmd {
        Cmd::Init { name, listen, state, labels } => {
            cmd_init(name, listen, state, parse_labels(&labels)?).await
        }
        Cmd::Join { coordinator_addr, name, labels } => {
            let cfg = keeper::Config {
                machine: name,
                coordinator: normalize_url(&coordinator_addr),
                labels: parse_labels(&labels)?,
            };
            keeper::run(cfg).await
        }
        Cmd::Service { cmd } => match cmd {
            ServiceCmd::Run { name, image, env, on, constraints, command } => {
                let spec = ServiceSpec {
                    name,
                    image,
                    command: if command.is_empty() { None } else { Some(command) },
                    env: parse_labels(&env)?,
                    on,
                    constraints: parse_constraints(&constraints)?,
                };
                client::service_run(&cli.coordinator, &spec).await
            }
            ServiceCmd::Ls => client::service_ls(&cli.coordinator).await,
            ServiceCmd::Rm { name } => client::service_rm(&cli.coordinator, &name).await,
        },
        Cmd::Machine { cmd } => match cmd {
            MachineCmd::Ls => client::machine_ls(&cli.coordinator).await,
            MachineCmd::Label { machine, changes } => {
                let (add, remove) = parse_label_changes(&changes)?;
                client::machine_label(&cli.coordinator, &machine, add, remove).await
            }
        },
    }
}

/// Start the Coordinator and a Keeper for the first Machine in one process.
async fn cmd_init(
    name: String,
    listen: String,
    state_path: PathBuf,
    labels: BTreeMap<String, String>,
) -> Result<()> {
    let desired = state::load(&state_path).await?;
    let coord = Arc::new(coordinator::Coordinator::new(state_path.clone(), desired));
    // Place anything left unassigned by a previous run.
    coord.place_pending().await?;

    let app = coordinator::router(coord);
    let listener = tokio::net::TcpListener::bind(&listen)
        .await
        .with_context(|| format!("binding {listen}"))?;
    eprintln!(
        "roddare: Coordinator listening on http://{listen}, state file {}",
        state_path.display()
    );

    // The Keeper of the first Machine talks to the local Coordinator. A
    // wildcard listen address still means 127.0.0.1 for this connection.
    let port = listen
        .rsplit_once(':')
        .with_context(|| format!("invalid listen address {listen}"))?
        .1;
    let keeper_url = format!("http://127.0.0.1:{port}");

    let server = async { axum::serve(listener, app).await.context("Coordinator server error") };
    let keeper = keeper::run(keeper::Config { machine: name, coordinator: keeper_url, labels });
    tokio::select! {
        res = server => res,
        res = keeper => res,
    }
}

fn normalize_url(addr: &str) -> String {
    if addr.contains("://") {
        addr.to_string()
    } else {
        format!("http://{addr}")
    }
}

/// Parse `k=v` items into a map. Used for `--label`, `--env`.
fn parse_labels(items: &[String]) -> Result<BTreeMap<String, String>> {
    let mut map = BTreeMap::new();
    for item in items {
        let (k, v) = item
            .split_once('=')
            .with_context(|| format!("expected k=v, got {item:?}"))?;
        if k.is_empty() {
            bail!("key must not be empty in {item:?}");
        }
        map.insert(k.to_string(), v.to_string());
    }
    Ok(map)
}

fn parse_constraints(items: &[String]) -> Result<Vec<LabelConstraint>> {
    items
        .iter()
        .map(|item| {
            let (key, value) = item
                .split_once('=')
                .with_context(|| format!("expected k=v constraint, got {item:?}"))?;
            if key.is_empty() {
                bail!("constraint key must not be empty in {item:?}");
            }
            Ok(LabelConstraint { key: key.to_string(), value: value.to_string() })
        })
        .collect()
}

/// Parse `machine label` changes: `k=v` adds, `k-` removes.
fn parse_label_changes(items: &[String]) -> Result<(BTreeMap<String, String>, Vec<String>)> {
    let mut add = BTreeMap::new();
    let mut remove = Vec::new();
    for item in items {
        if let Some(key) = item.strip_suffix('-') {
            if key.is_empty() || key.contains('=') {
                bail!("invalid label change {item:?}: expected k=v or k-");
            }
            remove.push(key.to_string());
        } else {
            let (k, v) = item
                .split_once('=')
                .with_context(|| format!("expected k=v or k-, got {item:?}"))?;
            if k.is_empty() {
                bail!("label key must not be empty in {item:?}");
        }
            add.insert(k.to_string(), v.to_string());
        }
    }
    Ok((add, remove))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn label_changes_parse_adds_and_removes() {
        let items: Vec<String> = ["gpu=true", "disk-", "=bad".into(), "x=y-".into()]
            .iter()
            .map(|s| s.to_string())
            .collect();
        // The first two are valid; the rest must be rejected.
        let (add, remove) = parse_label_changes(&items[..2]).unwrap();
        assert_eq!(add.get("gpu").map(String::as_str), Some("true"));
        assert_eq!(remove, vec!["disk".to_string()]);
        assert!(parse_label_changes(&items[2..3]).is_err());
        assert!(parse_label_changes(&items[3..]).is_err());
    }

    #[test]
    fn urls_are_normalized() {
        assert_eq!(normalize_url("10.0.0.1:7777"), "http://10.0.0.1:7777");
        assert_eq!(normalize_url("http://host:1"), "http://host:1");
    }
}