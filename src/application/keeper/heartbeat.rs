//! Talking to the Coordinator: the heartbeat and join wire shapes, and the
//! loop that sends them (ADR 0001 — Keepers initiate all communication).

use super::{Config, MachineNetwork, SharedKeeperState};
use crate::domain::{DnsEntry, InstanceReport, RoutingPeer, ServiceSpec};
use crate::infra::{container, dns};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

pub(super) async fn heartbeat_once(
    http: &reqwest::Client,
    cfg: &Config,
    detected: &BTreeMap<String, String>,
    shared: &SharedKeeperState,
    lan_ip: &str,
    dns_entries: &dns::Entries,
    exec_notify: &Arc<tokio::sync::Notify>,
) {
    let (reports, exec_results) = {
        let state = shared.lock().await;
        (
            state.instances.values().cloned().collect(),
            state.exec_results.values().cloned().collect(),
        )
    };
    let body = HeartbeatRequest {
        labels: detected.clone(),
        instances: reports,
        lan_ip: Some(lan_ip.to_string()),
        exec_results,
    };
    let url = format!(
        "{}/api/v1/machines/{}/heartbeat",
        cfg.coordinator, cfg.machine
    );
    let mut resp = http.post(&url).json(&body).send().await;
    if let Ok(r) = &resp
        && r.status() == reqwest::StatusCode::UNAUTHORIZED
        && let Some(key) = &cfg.access_key
    {
        // A Machine whose LAN address changed looks external; re-authenticate
        // with its Access key, which also lets the Coordinator learn the new
        // address from the heartbeat body (ADR 0008).
        resp = http.post(&url).bearer_auth(key).json(&body).send().await;
    }
    match resp {
        Ok(resp) if resp.status() == reqwest::StatusCode::NOT_FOUND => {
            // The Coordinator lost its state; re-join as the same Machine.
            let _ = join(http, cfg, detected, lan_ip).await;
        }
        Ok(resp) if resp.status().is_success() => match resp.json::<HeartbeatResponse>().await {
            Ok(HeartbeatResponse {
                services,
                dns_entries: entries,
                subnet_index,
                peers,
                volumes,
                exec_requests,
            }) => {
                // Replace the responder's mapping in one go: it is sent in full
                // every heartbeat, so a missed response is harmless (ADR 0001).
                *dns_entries.write().unwrap() =
                    entries.into_iter().map(|e| (e.name, e.ip)).collect();
                let to_run = {
                    let mut state = shared.lock().await;
                    state.assigned = services;
                    state.volumes = volumes;
                    // The subnet index arrives with every heartbeat but is assigned
                    // once at join, so this only ever fills in the first time; the
                    // peer list does change as Machines join and report IPs.
                    if let Some(index) = subnet_index {
                        state.network = Some(MachineNetwork {
                            subnet_index: index,
                            peers,
                        });
                    }
                    // The Coordinator repeats a pending exec until it has the
                    // result. Once an id disappears from its list the result
                    // was received, so the stored copy can be dropped; a
                    // repeated id must not run the command twice.
                    let current: BTreeSet<u64> =
                        exec_requests.iter().map(|request| request.id).collect();
                    state.exec_results.retain(|id, _| current.contains(id));
                    let mut to_run = Vec::new();
                    for request in exec_requests {
                        if state.exec_results.contains_key(&request.id)
                            || state.in_flight_execs.contains(&request.id)
                        {
                            continue;
                        }
                        state.in_flight_execs.insert(request.id);
                        to_run.push(request);
                    }
                    to_run
                };
                for request in to_run {
                    spawn_exec(request, shared.clone(), exec_notify.clone());
                }
            }
            Err(e) => eprintln!("roddare: bad heartbeat response: {e}"),
        },
        Ok(resp) => eprintln!("roddare: heartbeat rejected: HTTP {}", resp.status()),
        Err(e) => eprintln!(
            "roddare: Coordinator unreachable ({e}); Instances on {} keep running",
            cfg.machine
        ),
    }
}

pub(super) async fn join(
    http: &reqwest::Client,
    cfg: &Config,
    detected: &BTreeMap<String, String>,
    lan_ip: &str,
) -> Result<()> {
    let mut labels = detected.clone();
    for (k, v) in &cfg.labels {
        labels.insert(k.clone(), v.clone());
    }
    let mut req = http
        .post(format!("{}/api/v1/join", cfg.coordinator))
        .json(&JoinRequest {
            name: cfg.machine.clone(),
            labels,
            lan_ip: Some(lan_ip.to_string()),
        });
    if let Some(key) = &cfg.access_key {
        req = req.bearer_auth(key);
    }
    let resp = req.send().await?;
    if !resp.status().is_success() {
        anyhow::bail!(
            "join rejected: HTTP {} {}",
            resp.status(),
            resp.text().await.unwrap_or_default()
        );
    }
    Ok(())
}

pub(super) fn format_labels(labels: &BTreeMap<String, String>) -> String {
    labels
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join(",")
}

// ---- Heartbeat protocol (Keeper -> Coordinator) ---------------------------
// The wire shapes between the two application services; they carry domain
// types (ServiceSpec, InstanceReport) across the boundary.

#[derive(Debug, Serialize, Deserialize)]
pub struct HeartbeatRequest {
    /// Labels detected from the kernel (`os`, `arch`). Operator-set
    /// labels are not sent here, so they survive across heartbeats.
    pub labels: BTreeMap<String, String>,
    pub instances: Vec<InstanceReport>,
    /// This Machine's LAN address, as detected by its Keeper.
    #[serde(default, alias = "ip")]
    pub lan_ip: Option<String>,
    /// Outcomes of exec commands this Keeper has finished, sent back until
    /// the Coordinator stops asking for their ids.
    #[serde(default)]
    pub exec_results: Vec<ExecOutcome>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct JoinRequest {
    pub name: String,
    /// Detected and custom (`--label`) labels at join time.
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    /// This Machine's LAN address, so its heartbeats count as in-cluster.
    #[serde(default)]
    pub lan_ip: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct HeartbeatResponse {
    /// Every Service assigned to the Machine, in full (ADR 0001).
    pub services: Vec<ServiceSpec>,
    /// The cluster-wide DNS mapping: every running Service → its Instance's
    /// bridge IP. Sent in full on every heartbeat so a missed response is
    /// harmless.
    #[serde(default)]
    pub dns_entries: Vec<DnsEntry>,
    /// This Machine's subnet index, assigned when it joined (ADR 0006). Absent
    /// only if the Coordinator could not hand out one.
    #[serde(default)]
    pub subnet_index: Option<u8>,
    /// The other Machines whose subnets must be routed to, and the LAN address
    /// each is reached through. Sent in full so a Machine that joins or changes
    /// its LAN IP is picked up without any push from the Coordinator.
    #[serde(default)]
    pub peers: Vec<RoutingPeer>,
    /// The Volumes whose data lives on this Machine: the Keeper keeps a
    /// directory for each of them under its volume store. Sent in full every
    /// heartbeat, like the assignment.
    #[serde(default)]
    pub volumes: Vec<String>,
    /// Exec commands the Coordinator is waiting for this Machine to run.
    /// Pending commands are repeated until their result arrives.
    #[serde(default)]
    pub exec_requests: Vec<ExecCommand>,
}

/// One command the Coordinator asks a Keeper to run inside an Instance.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExecCommand {
    pub id: u64,
    pub service: String,
    pub command: Vec<String>,
}

/// The outcome of one exec command, carried back in the heartbeat.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExecOutcome {
    pub id: u64,
    pub service: String,
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
}

fn spawn_exec(
    request: ExecCommand,
    shared: SharedKeeperState,
    exec_notify: Arc<tokio::sync::Notify>,
) {
    tokio::spawn(async move {
        let service = request.service.clone();
        let command = request.command.clone();
        let outcome =
            match tokio::task::spawn_blocking(move || container::exec(&service, &command)).await {
                Ok(Ok(output)) => ExecOutcome {
                    id: request.id,
                    service: request.service.clone(),
                    exit_code: output.exit_code,
                    stdout: output.stdout,
                    stderr: output.stderr,
                },
                Ok(Err(e)) => ExecOutcome {
                    id: request.id,
                    service: request.service.clone(),
                    exit_code: 1,
                    stdout: String::new(),
                    stderr: format!("{e:#}"),
                },
                Err(e) => ExecOutcome {
                    id: request.id,
                    service: request.service.clone(),
                    exit_code: 1,
                    stdout: String::new(),
                    stderr: format!("exec task failed: {e}"),
                },
            };
        {
            let mut state = shared.lock().await;
            state.in_flight_execs.remove(&request.id);
            state.exec_results.insert(request.id, outcome);
        }
        // Wake the heartbeat loop so the result goes back promptly instead of
        // waiting out the regular heartbeat interval.
        exec_notify.notify_one();
    });
}
