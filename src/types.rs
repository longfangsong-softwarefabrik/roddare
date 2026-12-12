//! Types shared by the Coordinator, the Keeper and the command line client.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// A label equality a Machine must satisfy to run a Service.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LabelConstraint {
    pub key: String,
    pub value: String,
}

/// A Container Service as declared by the operator.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ServiceSpec {
    /// Unique across the cluster; also the container name suffix (`roddare-<name>`).
    pub name: String,
    /// Image from a public registry.
    pub image: String,
    /// Overrides the image's command.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    /// Placement constraint: only this Machine may run the Service.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on: Option<String>,
    /// Placement constraints: label equalities the Machine must have.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub constraints: Vec<LabelConstraint>,
}

/// A Service in the Desired state: its declaration plus where it is assigned.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Service {
    pub spec: ServiceSpec,
    /// The Machine this Service is assigned to; `None` while it waits to be placed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine: Option<String>,
}

impl ServiceSpec {
    /// Canonical JSON of this declaration alone (used by the Keeper, which only
    /// holds a `ServiceSpec`).
    pub fn spec_json(&self) -> String {
        serde_json::to_string(self).expect("ServiceSpec always serializes")
    }
}

/// A Machine in the Desired state.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MachineRecord {
    pub name: String,
    /// Detected labels (`os`, `arch`) plus operator-set ones.
    pub labels: BTreeMap<String, String>,
}

// ---- Heartbeat protocol (Keeper -> Coordinator) ---------------------------

/// What an Instance is doing right now, as seen by its Keeper.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum InstancePhase {
    Pulling,
    Running,
    Exited,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstanceReport {
    pub service: String,
    pub phase: InstancePhase,
    #[serde(default)]
    pub restart_count: u32,
    #[serde(default)]
    pub last_exit_code: Option<i64>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct HeartbeatRequest {
    /// Labels detected from the Docker daemon (`os`, `arch`). Operator-set
    /// labels are not sent here, so they survive across heartbeats.
    pub labels: BTreeMap<String, String>,
    pub instances: Vec<InstanceReport>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct JoinRequest {
    pub name: String,
    /// Detected and custom (`--label`) labels at join time.
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct HeartbeatResponse {
    /// Every Service assigned to the Machine, in full (ADR 0001).
    pub services: Vec<ServiceSpec>,
}

// ---- Operator API (command line -> Coordinator) ---------------------------

/// What `service ls` shows for one Service.
#[derive(Debug, Serialize, Deserialize)]
pub struct ServiceView {
    pub name: String,
    pub image: String,
    pub command: Option<Vec<String>>,
    pub env: BTreeMap<String, String>,
    pub on: Option<String>,
    pub constraints: Vec<LabelConstraint>,
    /// The Machine this Service is assigned to.
    pub machine: Option<String>,
    pub state: ServiceStateView,
    /// Restarts performed by the Keeper for the current Instance.
    pub restarts: u32,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum ServiceStateView {
    Waiting { reason: String },
    Starting,
    Pulling,
    Running,
    Restarting { last_exit_code: Option<i64> },
}

/// What `machine ls` shows for one Machine.
#[derive(Debug, Serialize, Deserialize)]
pub struct MachineView {
    pub name: String,
    pub labels: BTreeMap<String, String>,
    /// Seconds since the last heartbeat, computed by the Coordinator.
    pub heartbeat_age_secs: Option<u64>,
    pub stale: bool,
    /// Names of Services assigned to this Machine.
    pub services: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct LabelsRequest {
    #[serde(default)]
    pub add: BTreeMap<String, String>,
    #[serde(default)]
    pub remove: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ErrorResponse {
    pub error: String,
}