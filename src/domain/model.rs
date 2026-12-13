//! The cluster's core nouns: what an operator declares and what the Keeper
//! observes. Pure domain vocabulary — no HTTP shapes, no views. The wire
//! protocols live with the application services that speak them
//! (`application/keeper.rs`, `application/coordinator.rs`).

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

impl ServiceSpec {
    /// Canonical JSON of this declaration alone (used by the Keeper, which only
    /// holds a `ServiceSpec`).
    pub fn spec_json(&self) -> String {
        serde_json::to_string(self).expect("ServiceSpec always serializes")
    }
}

/// A Service in the Desired state: its declaration plus where it is assigned.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Service {
    pub spec: ServiceSpec,
    /// The Machine this Service is assigned to; `None` while it waits to be placed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine: Option<String>,
}

/// A Machine in the Desired state.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MachineRecord {
    pub name: String,
    /// Detected labels (`os`, `arch`) plus operator-set ones.
    pub labels: BTreeMap<String, String>,
}

/// One DNS entry: a Service name mapped to the IP of its Machine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DnsEntry {
    /// The Service name (without the `.roddare` suffix).
    pub name: String,
    /// The Machine's IP address as a dotted-quad string.
    pub ip: String,
}

/// What an Instance is doing right now, as seen by its Keeper.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum InstancePhase {
    Pulling,
    Running,
    Exited,
}

/// One Instance's current state as the Keeper reports it; carried in the
/// heartbeat to the Coordinator.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstanceReport {
    pub service: String,
    pub phase: InstancePhase,
    #[serde(default)]
    pub restart_count: u32,
    #[serde(default)]
    pub last_exit_code: Option<i64>,
}
