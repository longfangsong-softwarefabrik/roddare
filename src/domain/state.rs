//! The Desired state: what the cluster is asked to maintain, how it
//! persists, and the rules over it (validation, placement, labels).
//!
//! Pure domain logic — no HTTP, no axum.

use crate::domain::{DnsEntry, InstancePhase, InstanceReport, MachineRecord, Service, ServiceSpec};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;
use std::time::{Duration, SystemTime};

/// Why a label change was refused. The application layer maps each variant
/// to an HTTP status; the domain never sees one.
#[derive(Debug)]
pub enum LabelChangeError {
    /// The Machine has not joined, so it has no labels to change.
    NotJoined,
    /// `os` and `arch` are detected from the Docker daemon and cannot be
    /// set by hand; the rejected keys are listed here.
    DetectedKeys(Vec<String>),
    /// The Desired state could not be persisted. Carries the cause.
    SaveFailed(anyhow::Error),
}

impl std::fmt::Display for LabelChangeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LabelChangeError::NotJoined => write!(f, "Machine has not joined"),
            LabelChangeError::DetectedKeys(keys) => write!(
                f,
                "{} detected from the Docker daemon and cannot be set by hand",
                keys.join(", ")
            ),
            LabelChangeError::SaveFailed(e) => write!(f, "{e:#}"),
        }
    }
}

impl std::error::Error for LabelChangeError {}

/// A Machine whose heartbeat is older than this is shown as `stale`. Nothing
/// else happens: failure handling is out of scope for the PoC.
const STALE_AFTER: Duration = Duration::from_secs(10);

// ---- Desired state ---------------------------------------------------------

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DesiredState {
    pub services: BTreeMap<String, Service>,
    pub machines: BTreeMap<String, MachineRecord>,
}

impl DesiredState {
    /// A Keeper joins under its Machine name. Rejoining under an existing
    /// name is the same Machine reconnecting; labels merge, so operator-set
    /// ones survive a Keeper restart.
    pub fn join_machine(&mut self, name: String, labels: BTreeMap<String, String>) {
        let needs_index = match self.machines.get(&name) {
            Some(m) => m.subnet_index.is_none(),
            None => true,
        };
        // Computed before any mutable borrow of `machines` is live:
        // `next_free_subnet_index` reads every Machine's index.
        let index = if needs_index {
            next_free_subnet_index(&self.machines)
        } else {
            None
        };

        // The entry is created under the Machine's own name; `or_insert_with`
        // cannot see it, so the name is filled in here rather than left empty.
        let machine = self.machines.entry(name.clone()).or_insert_with(|| MachineRecord {
            name: String::new(),
            labels: BTreeMap::new(),
            subnet_index: None,
        });
        machine.name = name;
        for (k, v) in labels {
            machine.labels.insert(k, v);
        }
        if needs_index {
            machine.subnet_index = index;
        }
    }

    /// Declare a Service. A duplicate name is rejected (story 19). The new
    /// Service starts unassigned; `place_unassigned_services` gives it a
    /// Machine if one qualifies.
    pub fn create_service(&mut self, spec: ServiceSpec) -> Result<(), String> {
        validate_spec(&spec)?;
        if self.services.contains_key(&spec.name) {
            return Err(format!("service '{}' already exists", spec.name));
        }
        let name = spec.name.clone();
        self.services.insert(
            name,
            Service {
                spec,
                machine: None,
            },
        );
        Ok(())
    }

    /// Replace a Service's declaration. If the new constraints no longer fit
    /// the current Machine, the assignment is cleared so the Service is
    /// placed again (story 20). Returns whether the Service exists.
    pub fn update_service(&mut self, name: &str, spec: ServiceSpec) -> Result<bool, String> {
        validate_spec(&spec)?;
        let Some(svc) = self.services.get_mut(name) else {
            return Ok(false);
        };
        let still_fits = svc.machine.as_ref().is_none_or(|m| {
            self.machines
                .get(m)
                .is_some_and(|machine| machine_satisfies(machine, &spec))
        });
        if !still_fits {
            svc.machine = None;
        }
        svc.spec = spec;
        Ok(true)
    }

    /// Remove a Service. Returns whether it existed. Its Instance is removed
    /// by its Keeper at the next heartbeat, when it stops being assigned.
    pub fn delete_service(&mut self, name: &str) -> bool {
        self.services.remove(name).is_some()
    }

    /// Add or remove operator-set labels on a Machine. `os` and `arch` are
    /// detected from the Docker daemon and cannot be set by hand. Returns
    /// whether the Machine exists.
    pub fn apply_label_changes(
        &mut self,
        name: &str,
        add: BTreeMap<String, String>,
        remove: Vec<String>,
    ) -> Result<bool, LabelChangeError> {
        let mut rejected = Vec::new();
        for key in add.keys().chain(remove.iter()) {
            if key == "os" || key == "arch" {
                rejected.push(key.clone());
            }
        }
        if !rejected.is_empty() {
            return Err(LabelChangeError::DetectedKeys(rejected));
        }
        let Some(machine) = self.machines.get_mut(name) else {
            return Ok(false);
        };
        for (k, v) in add {
            machine.labels.insert(k, v);
        }
        for k in remove {
            machine.labels.remove(&k);
        }
        Ok(true)
    }

    /// Merge the labels a Keeper detects (`os`, `arch`) into its Machine.
    /// Operator-set labels are not sent by Keepers, so they survive. Returns
    /// whether the Machine exists.
    pub fn merge_detected_labels(&mut self, name: &str, labels: BTreeMap<String, String>) -> bool {
        let Some(machine) = self.machines.get_mut(name) else {
            return false;
        };
        for (k, v) in labels {
            machine.labels.insert(k, v);
        }
        true
    }

    /// The full assignment for one Machine: every Service assigned to it.
    pub fn services_assigned_to(&self, machine: &str) -> Vec<ServiceSpec> {
        self.services
            .values()
            .filter(|s| s.machine.as_deref() == Some(machine))
            .map(|s| s.spec.clone())
            .collect()
    }

    /// The names of the Services assigned to one Machine.
    pub fn service_names_on(&self, machine: &str) -> Vec<String> {
        self.services
            .values()
            .filter(|s| s.machine.as_deref() == Some(machine))
            .map(|s| s.spec.name.clone())
            .collect()
    }

    /// What one Service is doing right now, from the Desired state and what
    /// its Keeper reports. A placed Service whose Keeper has not reported yet
    /// is `Starting`; an unplaced one waits with a reason.
    pub fn service_status(&self, name: &str, observed: &ObservedState) -> Option<ServiceStatus> {
        let svc = self.services.get(name)?;
        Some(match &svc.machine {
            None => ServiceStatus::Waiting {
                reason: waiting_reason(&svc.spec, &self.machines),
            },
            Some(m) => match observed.instances_of(m).get(name) {
                None => ServiceStatus::Starting,
                Some(report) => match report.phase {
                    InstancePhase::Pulling => ServiceStatus::Pulling,
                    InstancePhase::Running => ServiceStatus::Running,
                    InstancePhase::Exited => ServiceStatus::Restarting {
                        last_exit_code: report.last_exit_code,
                    },
                },
            },
        })
    }

    /// How many restarts its Keeper has performed for one Service.
    pub fn restart_count(&self, name: &str, observed: &ObservedState) -> Option<u32> {
        let svc = self.services.get(name)?;
        let machine = svc.machine.as_ref()?;
        observed
            .instances_of(machine)
            .get(name)
            .map(|r| r.restart_count)
    }

    /// Whether one Machine is `stale`: its last heartbeat is older than
    /// [`STALE_AFTER`], or it has never been heard from.
    pub fn machine_is_stale(&self, name: &str, observed: &ObservedState, now: SystemTime) -> bool {
        match observed.last_heartbeat(name) {
            Some(t) => now.duration_since(t).unwrap_or_default() > STALE_AFTER,
            None => true,
        }
    }

    /// Seconds since one Machine's last heartbeat, for display.
    pub fn heartbeat_age_secs(
        &self,
        name: &str,
        observed: &ObservedState,
        now: SystemTime,
    ) -> Option<u64> {
        observed
            .last_heartbeat(name)
            .and_then(|t| now.duration_since(t).ok())
            .map(|d| d.as_secs())
    }
}

// ---- Observed state --------------------------------------------------------

/// What Keepers report: each Machine's last heartbeat and its Instances'
/// current phases. In memory only; rebuilt from heartbeats after a
/// Coordinator restart (ADR 0003).
#[derive(Debug, Default)]
pub struct ObservedState {
    machines: HashMap<String, MachineObservation>,
}

#[derive(Debug, Default)]
struct MachineObservation {
    last_heartbeat: Option<SystemTime>,
    instances: HashMap<String, InstanceReport>,
    /// The Machine's LAN IP address as reported by its Keeper. Peers route to
    /// this address to reach the Machine's subnet (ADR 0006).
    ip: Option<String>,
}

/// Another Machine a Keeper must be able to route to: which subnet, and the LAN
/// address that subnet is reached through. Crosses the heartbeat boundary, so it
/// serialises.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoutingPeer {
    /// The peer's subnet index; its Instances live on `10.<index>.0/24`.
    pub subnet_index: u8,
    /// The peer's LAN IP, the next hop for that subnet.
    pub lan_ip: String,
}

impl ObservedState {
    /// Record one heartbeat: when it arrived, what the Instances are doing,
    /// and the Machine's IP address.
    pub fn record_heartbeat(
        &mut self,
        machine: String,
        instances: Vec<InstanceReport>,
        lan_ip: Option<String>,
        now: SystemTime,
    ) {
        let observation = self.machines.entry(machine).or_default();
        observation.last_heartbeat = Some(now);
        observation.instances = instances
            .into_iter()
            .map(|r| (r.service.clone(), r))
            .collect();
        if lan_ip.is_some() {
            observation.ip = lan_ip;
        }
    }

    pub fn last_heartbeat(&self, machine: &str) -> Option<SystemTime> {
        self.machines.get(machine)?.last_heartbeat
    }

    /// The LAN IP one Machine's Keeper last reported.
    pub fn lan_ip_of(&self, machine: &str) -> Option<&str> {
        self.machines.get(machine)?.ip.as_deref()
    }

    /// Every other Machine that has a subnet index and a LAN IP its peers can
    /// route to. This is the peer list each Keeper needs to build routes and NAT
    /// exclusions (ADR 0006); a Machine that has not reported an IP yet cannot be
    /// a route target, so it is left out.
    pub fn routing_peers(&self, desired: &DesiredState, except: &str) -> Vec<RoutingPeer> {
        let mut peers: Vec<RoutingPeer> = desired
            .machines
            .values()
            .filter_map(|m| {
                if m.name == except {
                    return None;
                }
                Some(RoutingPeer {
                    subnet_index: m.subnet_index?,
                    lan_ip: self.lan_ip_of(&m.name)?.to_string(),
                })
            })
            .collect();
        peers.sort_by_key(|p| p.subnet_index);
        peers
    }

    /// The Instances one Machine's Keeper has reported, by Service name.
    pub fn instances_of(&self, machine: &str) -> &HashMap<String, InstanceReport> {
        static EMPTY: std::sync::LazyLock<HashMap<String, InstanceReport>> =
            std::sync::LazyLock::new(HashMap::new);
        self.machines.get(machine).map_or(&EMPTY, |o| &o.instances)
    }

    /// Generate the full cluster-wide DNS mapping: every Service whose Instance
    /// is Running and has reported a bridge IP. Returns entries sorted by name
    /// for determinism.
    ///
    /// The address is the Instance's own bridge IP, not its Machine's LAN IP:
    /// a container listens only inside its namespace, so the Machine address
    /// would hand callers something nothing accepts (ADR 0006).
    pub fn dns_entries(&self, desired: &DesiredState) -> Vec<DnsEntry> {
        let mut entries: Vec<DnsEntry> = desired
            .services
            .values()
            .filter_map(|svc| {
                let machine_name = svc.machine.as_deref()?;
                let obs = self.machines.get(machine_name)?;
                // Only resolve services whose Instance is actually running.
                let report = obs.instances.get(&svc.spec.name)?;
                if report.phase != InstancePhase::Running {
                    return None;
                }
                Some(DnsEntry {
                    name: svc.spec.name.clone(),
                    ip: report.ip.clone()?,
                })
            })
            .collect();
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        entries
    }
}

// ---- Service status --------------------------------------------------------

/// What one Service is doing right now, as the cluster sees it.
#[derive(Debug, Clone, PartialEq)]
pub enum ServiceStatus {
    /// No Machine can take it yet; carries why.
    Waiting {
        reason: String,
    },
    /// Assigned, but its Keeper has not reported on it yet.
    Starting,
    Pulling,
    Running,
    Restarting {
        last_exit_code: Option<i64>,
    },
}

// ---- Persistence -----------------------------------------------------------

/// Load the state file; a missing file means an empty cluster. A corrupt file
/// is an error rather than a silent reset: losing the Desired state is only
/// ever an explicit act.
pub async fn load(path: &Path) -> Result<DesiredState> {
    match tokio::fs::read(path).await {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .with_context(|| format!("state file {} is corrupt", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(DesiredState::default()),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

/// Write atomically: temporary file in the same directory, then rename.
pub async fn save_atomic(path: &Path, state: &DesiredState) -> Result<()> {
    let json = serde_json::to_string_pretty(state)?;
    let mut tmp = path.to_path_buf();
    let name = format!(
        ".{}.tmp",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("roddare-state")
    );
    tmp.set_file_name(name);
    tokio::fs::write(&tmp, json).await?;
    tokio::fs::rename(&tmp, path).await?;
    Ok(())
}

// ---- Rules -----------------------------------------------------------------

/// Reject declarations the cluster cannot honour. The name doubles as part of
/// a container name (`roddare-<name>`), so it follows Docker's rules and then
/// some: `[a-zA-Z0-9][a-zA-Z0-9_-]*`.
pub fn validate_spec(spec: &ServiceSpec) -> Result<(), String> {
    let name_ok = !spec.name.is_empty()
        && spec
            .name
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric())
        && spec
            .name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    if !name_ok {
        return Err(format!(
            "invalid service name {:?}: must match [a-zA-Z0-9][a-zA-Z0-9_-]*",
            spec.name
        ));
    }
    if spec.image.trim().is_empty() {
        return Err("image must not be empty".to_string());
    }
    Ok(())
}

/// Does this Machine satisfy every constraint of the declaration?
pub fn machine_satisfies(machine: &MachineRecord, spec: &ServiceSpec) -> bool {
    #[allow(clippy::collapsible_if)]
    if let Some(on) = &spec.on {
        if machine.name != *on {
            return false;
        }
    }
    spec.constraints
        .iter()
        .all(|c| machine.labels.get(&c.key).is_some_and(|v| v == &c.value))
}

/// The lowest subnet index (1–254) no Machine holds yet, or `None` when the
/// space is exhausted. Index 0 is skipped: `10.0.0.0/24` would read as a network
/// address rather than a usable one.
fn next_free_subnet_index(machines: &BTreeMap<String, MachineRecord>) -> Option<u8> {
    let taken: BTreeSet<u8> = machines.values().filter_map(|m| m.subnet_index).collect();
    (1..=254u8).find(|i| !taken.contains(i))
}

/// Why no Machine can take this Service, for `service ls`.
pub fn waiting_reason(spec: &ServiceSpec, machines: &BTreeMap<String, MachineRecord>) -> String {
    let mut candidates: Vec<&MachineRecord> = machines.values().collect();
    if let Some(on) = &spec.on {
        candidates.retain(|m| m.name == *on);
        if candidates.is_empty() {
            return format!("no Machine named {on}");
        }
    }
    for c in &spec.constraints {
        candidates.retain(|m| m.labels.get(&c.key).is_some_and(|v| v == &c.value));
        if candidates.is_empty() {
            return match &spec.on {
                Some(on) => format!("Machine {on} does not have label {}={}", c.key, c.value),
                None => format!("no Machine with label {}={}", c.key, c.value),
            };
        }
    }
    // Unreachable: non-empty candidates mean the Service is placeable.
    "no suitable Machine".to_string()
}

/// Place every Service that has no Machine yet.
///
/// Services are processed in name order for determinism, and each placement
/// counts towards its Machine's load, so two new Services land on different
/// Machines when both start empty. The qualifying Machine with the fewest
/// assigned Services wins; ties go to the alphabetically first name.
pub fn place_unassigned_services(state: &mut DesiredState) {
    let mut loads: BTreeMap<String, usize> =
        state.machines.keys().map(|m| (m.clone(), 0)).collect();
    for svc in state.services.values() {
        if let Some(m) = &svc.machine {
            *loads.entry(m.clone()).or_insert(0) += 1;
        }
    }

    let pending: Vec<String> = state
        .services
        .iter()
        .filter(|(_, s)| s.machine.is_none())
        .map(|(n, _)| n.clone())
        .collect();

    for name in pending {
        // `state.services` and `state.machines` are disjoint fields, so the
        // mutable borrow of one does not conflict with reads of the other.
        let Some(service) = state.services.get_mut(&name) else {
            continue;
        };
        let mut best: Option<(String, usize)> = None;
        for (machine_name, load) in &loads {
            if !machine_satisfies(&state.machines[machine_name], &service.spec) {
                continue;
            }
            if best
                .as_ref()
                .is_none_or(|(_, best_load)| *load < *best_load)
            {
                best = Some((machine_name.clone(), *load));
            }
        }
        if let Some((machine_name, _)) = best {
            *loads.get_mut(&machine_name).expect("loaded above") += 1;
            service.machine = Some(machine_name);
        }
        // Otherwise the Service stays unassigned; `service ls` explains why.
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::LabelConstraint;

    fn sample_state() -> DesiredState {
        let mut services = BTreeMap::new();
        services.insert(
            "web".to_string(),
            Service {
                spec: ServiceSpec {
                    name: "web".into(),
                    image: "nginx:alpine".into(),
                    command: Some(vec!["nginx".into(), "-g".into(), "daemon off;".into()]),
                    env: [("PORT".to_string(), "80".to_string())].into(),
                    on: None,
                    constraints: vec![LabelConstraint {
                        key: "gpu".into(),
                        value: "true".into(),
                    }],
                },
                machine: Some("m1".into()),
            },
        );
        let mut machines = BTreeMap::new();
        machines.insert(
            "m1".to_string(),
            MachineRecord {
                name: "m1".into(),
                labels: [("os".to_string(), "linux".to_string())].into(),
                subnet_index: None,
            },
        );
        DesiredState { services, machines }
    }

    #[tokio::test]
    async fn persistence_round_trip() {
        let dir = std::env::temp_dir().join(format!("roddare-state-test-{}", std::process::id()));
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let path = dir.join("desired-state.json");
        let state = sample_state();

        save_atomic(&path, &state).await.unwrap();
        assert_eq!(load(&path).await.unwrap(), state);
        // No temporary file left behind.
        assert!(!dir.join(".desired-state.json.tmp").exists());
        tokio::fs::remove_dir_all(&dir).await.unwrap();
    }

    #[tokio::test]
    async fn missing_file_is_an_empty_cluster() {
        let path = std::env::temp_dir().join("roddare-definitely-missing.json");
        let _ = tokio::fs::remove_file(&path).await;
        assert_eq!(load(&path).await.unwrap(), DesiredState::default());
    }

    #[test]
    fn validation_rejects_bad_names_and_images() {
        let mut spec = ServiceSpec {
            name: "web-1".into(),
            image: "nginx:alpine".into(),
            command: None,
            env: BTreeMap::new(),
            on: None,
            constraints: vec![],
        };
        assert!(validate_spec(&spec).is_ok());

        for bad in ["", "-web", "a b", "web!", ".hidden"] {
            spec.name = bad.into();
            assert!(
                validate_spec(&spec).is_err(),
                "name {bad:?} should be rejected"
            );
        }
        spec.name = "ok_name-1".into();
        assert!(validate_spec(&spec).is_ok());

        spec.image = "  ".into();
        assert!(validate_spec(&spec).is_err());
    }

    fn machine(name: &str, labels: &[(&str, &str)]) -> MachineRecord {
        MachineRecord {
            name: name.into(),
            labels: labels
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            subnet_index: None,
        }
    }

    fn spec(name: &str) -> ServiceSpec {
        ServiceSpec {
            name: name.into(),
            image: "nginx:alpine".into(),
            command: None,
            env: BTreeMap::new(),
            on: None,
            constraints: vec![],
        }
    }

    fn state_with_machines(names: &[&str]) -> DesiredState {
        DesiredState {
            services: BTreeMap::new(),
            machines: names
                .iter()
                .map(|n| ((*n).to_string(), machine(n, &[])))
                .collect(),
        }
    }

    #[test]
    fn two_new_services_land_on_different_machines() {
        let mut state = state_with_machines(&["m1", "m2"]);
        for name in ["a", "b"] {
            state.services.insert(
                name.into(),
                Service {
                    spec: spec(name),
                    machine: None,
                },
            );
        }
        place_unassigned_services(&mut state);
        assert_eq!(state.services["a"].machine.as_deref(), Some("m1"));
        assert_eq!(state.services["b"].machine.as_deref(), Some("m2"));
    }

    #[test]
    fn least_loaded_qualifying_machine_wins() {
        let mut state = DesiredState {
            services: BTreeMap::new(),
            machines: [
                ("m1".to_string(), machine("m1", &[("gpu", "false")])),
                ("m2".to_string(), machine("m2", &[("gpu", "true")])),
                ("m3".to_string(), machine("m3", &[("gpu", "true")])),
            ]
            .into(),
        };
        let gpu = ServiceSpec {
            constraints: vec![LabelConstraint {
                key: "gpu".into(),
                value: "true".into(),
            }],
            ..spec("g1")
        };
        state.services.insert(
            "g1".into(),
            Service {
                spec: gpu.clone(),
                machine: None,
            },
        );
        state.services.insert(
            "g2".into(),
            Service {
                spec: ServiceSpec {
                    constraints: gpu.constraints.clone(),
                    ..spec("g2")
                },
                machine: None,
            },
        );
        place_unassigned_services(&mut state);
        // m1 never qualifies; among m2 and m3 the first is emptier, then the second.
        assert_eq!(state.services["g1"].machine.as_deref(), Some("m2"));
        assert_eq!(state.services["g2"].machine.as_deref(), Some("m3"));
    }

    #[test]
    fn on_constraint_pins_to_the_named_machine() {
        let mut state = state_with_machines(&["m1", "m2"]);
        let pinned = ServiceSpec {
            on: Some("m2".into()),
            ..spec("p")
        };
        state.services.insert(
            "p".into(),
            Service {
                spec: pinned,
                machine: None,
            },
        );
        place_unassigned_services(&mut state);
        assert_eq!(state.services["p"].machine.as_deref(), Some("m2"));
    }

    #[test]
    fn existing_assignment_is_kept_even_when_another_machine_is_emptier() {
        let mut state = state_with_machines(&["m1", "m2"]);
        state.services.insert(
            "s".into(),
            Service {
                spec: spec("s"),
                machine: Some("m2".into()),
            },
        );
        place_unassigned_services(&mut state);
        assert_eq!(state.services["s"].machine.as_deref(), Some("m2"));
    }

    #[test]
    fn unplaceable_service_waits_with_a_reason() {
        let mut state = state_with_machines(&["m1"]);
        let gpu = ServiceSpec {
            constraints: vec![LabelConstraint {
                key: "gpu".into(),
                value: "true".into(),
            }],
            ..spec("g")
        };
        state.services.insert(
            "g".into(),
            Service {
                spec: gpu.clone(),
                machine: None,
            },
        );
        place_unassigned_services(&mut state);
        assert_eq!(state.services["g"].machine, None);
        assert_eq!(
            waiting_reason(&gpu, &state.machines),
            "no Machine with label gpu=true"
        );

        // A suitable Machine appears: the Service is placed without resubmission.
        state
            .machines
            .insert("m2".into(), machine("m2", &[("gpu", "true")]));
        place_unassigned_services(&mut state);
        assert_eq!(state.services["g"].machine.as_deref(), Some("m2"));
    }

    #[test]
    fn waiting_reasons_name_the_missing_machine_or_label() {
        let state = state_with_machines(&["m1"]);
        let missing_machine = ServiceSpec {
            on: Some("m9".into()),
            ..spec("x")
        };
        assert_eq!(
            waiting_reason(&missing_machine, &state.machines),
            "no Machine named m9"
        );

        let mut m1 = machine("m1", &[]);
        let lacks_label = ServiceSpec {
            on: Some("m1".into()),
            constraints: vec![LabelConstraint {
                key: "gpu".into(),
                value: "true".into(),
            }],
            ..spec("y")
        };
        m1.labels.clear();
        assert_eq!(
            waiting_reason(&lacks_label, &state.machines),
            "Machine m1 does not have label gpu=true"
        );
    }

    #[test]
    fn machine_satisfies_checks_every_constraint() {
        let m = machine("m1", &[("gpu", "true"), ("tier", "fast")]);
        let both = ServiceSpec {
            on: Some("m1".into()),
            constraints: vec![
                LabelConstraint {
                    key: "gpu".into(),
                    value: "true".into(),
                },
                LabelConstraint {
                    key: "tier".into(),
                    value: "slow".into(),
                },
            ],
            ..spec("z")
        };
        assert!(!machine_satisfies(&m, &both)); // tier mismatch
        let ok = ServiceSpec {
            on: Some("m1".into()),
            constraints: vec![LabelConstraint {
                key: "gpu".into(),
                value: "true".into(),
            }],
            ..spec("z")
        };
        assert!(machine_satisfies(&m, &ok));
    }

    #[test]
    fn label_changes_apply_and_reject_detected_labels() {
        let mut state = state_with_machines(&["m1"]);
        state
            .machines
            .get_mut("m1")
            .unwrap()
            .labels
            .insert("os".into(), "linux".into());

        state
            .apply_label_changes(
                "m1",
                [("gpu".to_string(), "true".to_string())].into(),
                vec!["old".to_string()],
            )
            .unwrap();
        let m = &state.machines["m1"];
        assert_eq!(m.labels.get("gpu").map(String::as_str), Some("true"));

        let err = state
            .apply_label_changes("m1", [("os".to_string(), "mac".to_string())].into(), vec![])
            .unwrap_err();
        assert!(matches!(err, LabelChangeError::DetectedKeys(ref keys) if keys == &["os"]));
        // Nothing was applied when a key was rejected.
        assert_eq!(
            state.machines["m1"].labels.get("os").map(String::as_str),
            Some("linux")
        );

        // An unknown Machine reports "does not exist" rather than panicking.
        assert!(
            !state
                .apply_label_changes("nope", BTreeMap::new(), vec![])
                .unwrap()
        );
    }

    #[test]
    fn create_rejects_duplicates_and_update_clears_bad_assignment() {
        let mut state = state_with_machines(&["m1", "m2"]);
        state
            .machines
            .get_mut("m2")
            .unwrap()
            .labels
            .insert("gpu".into(), "true".into());

        state.create_service(spec("web")).unwrap();
        place_unassigned_services(&mut state);
        assert_eq!(state.services["web"].machine.as_deref(), Some("m1"));

        let err = state.create_service(spec("web")).unwrap_err();
        assert!(err.contains("already exists"));

        // An update whose constraints no longer fit clears the assignment.
        let gpu_only = ServiceSpec {
            constraints: vec![LabelConstraint {
                key: "gpu".into(),
                value: "true".into(),
            }],
            ..spec("web")
        };
        assert!(state.update_service("web", gpu_only).unwrap());
        assert_eq!(state.services["web"].machine, None);
        place_unassigned_services(&mut state);
        assert_eq!(state.services["web"].machine.as_deref(), Some("m2"));

        // An update that still fits keeps the assignment.
        assert!(state.update_service("web", spec("web")).unwrap());
        assert_eq!(state.services["web"].machine.as_deref(), Some("m2"));

        assert!(!state.delete_service("nope"));
        assert!(state.delete_service("web"));
    }

    #[test]
    fn service_status_follows_desired_and_observed() {
        let mut state = state_with_machines(&["m1"]);
        state.create_service(spec("web")).unwrap();
        place_unassigned_services(&mut state);

        // Assigned, but the Keeper has not reported yet.
        let observed = ObservedState::default();
        assert_eq!(
            state.service_status("web", &observed),
            Some(ServiceStatus::Starting)
        );

        // The Keeper reports a phase.
        let mut observed = ObservedState::default();
        observed.record_heartbeat(
            "m1".into(),
            vec![InstanceReport {
                service: "web".into(),
                phase: InstancePhase::Running,
                restart_count: 2,
                last_exit_code: None,
                ip: None,
            }],
            None,
            SystemTime::now(),
        );
        assert_eq!(
            state.service_status("web", &observed),
            Some(ServiceStatus::Running)
        );
        assert_eq!(state.restart_count("web", &observed), Some(2));

        // Unassigned: waiting with a reason (m1 exists but carries no labels).
        state.services.get_mut("web").unwrap().machine = None;
        match state.service_status("web", &observed) {
            Some(ServiceStatus::Waiting { .. }) => {}
            other => panic!("expected Waiting, got {other:?}"),
        }
    }

    #[test]
    fn machine_stale_follows_the_heartbeat_age() {
        let mut observed = ObservedState::default();
        let now = SystemTime::now();

        // Never heard from: stale.
        assert!(DesiredState::default().machine_is_stale("m1", &observed, now));

        observed.record_heartbeat("m1".into(), vec![], None, now);
        assert!(!DesiredState::default().machine_is_stale("m1", &observed, now));
        assert_eq!(
            DesiredState::default().heartbeat_age_secs("m1", &observed, now),
            Some(0)
        );

        // Older than the threshold: stale.
        let old = now - Duration::from_secs(11);
        observed.record_heartbeat("m1".into(), vec![], None, old);
        assert!(DesiredState::default().machine_is_stale("m1", &observed, now));
        assert_eq!(
            DesiredState::default().heartbeat_age_secs("m1", &observed, now),
            Some(11)
        );
    }

    #[test]
    fn dns_entries_use_the_instance_bridge_ip_not_the_machine_lan_ip() {
        let mut state = state_with_machines(&["m1", "m2"]);
        state.create_service(spec("web")).unwrap();
        state.create_service(spec("api")).unwrap();
        place_unassigned_services(&mut state);

        let mut observed = ObservedState::default();
        let now = SystemTime::now();

        // m1 reports its LAN IP and a running instance with a bridge IP. The
        // entry must carry the bridge IP: the LAN IP is where peers route *to*
        // the Machine, not where a container listens (ADR 0006).
        observed.record_heartbeat(
            "m1".into(),
            vec![InstanceReport {
                service: "api".into(),
                phase: InstancePhase::Running,
                restart_count: 0,
                last_exit_code: None,
                ip: Some("10.1.0.2".into()),
            }],
            Some("192.168.1.10".into()),
            now,
        );
        // m2's instance is not running yet.
        observed.record_heartbeat(
            "m2".into(),
            vec![InstanceReport {
                service: "web".into(),
                phase: InstancePhase::Pulling,
                restart_count: 0,
                last_exit_code: None,
                ip: Some("10.2.0.2".into()),
            }],
            Some("192.168.1.11".into()),
            now,
        );

        let entries = observed.dns_entries(&state);
        // Only api is running; web is still pulling.
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "api");
        assert_eq!(entries[0].ip, "10.1.0.2");

        // Now m2's instance starts running.
        observed.record_heartbeat(
            "m2".into(),
            vec![InstanceReport {
                service: "web".into(),
                phase: InstancePhase::Running,
                restart_count: 0,
                last_exit_code: None,
                ip: Some("10.2.0.2".into()),
            }],
            Some("192.168.1.11".into()),
            now,
        );
        let entries = observed.dns_entries(&state);
        assert_eq!(entries.len(), 2);
        // Sorted by name.
        assert_eq!(entries[0].name, "api");
        assert_eq!(entries[0].ip, "10.1.0.2");
        assert_eq!(entries[1].name, "web");
        assert_eq!(entries[1].ip, "10.2.0.2");
    }

    #[test]
    fn dns_entries_skip_running_instances_with_no_bridge_ip_yet() {
        // A Running report whose network is not wired up yet must not produce an
        // entry: handing out a name with no address would send callers nowhere.
        let mut state = state_with_machines(&["m1"]);
        state.create_service(spec("web")).unwrap();
        place_unassigned_services(&mut state);

        let mut observed = ObservedState::default();
        observed.record_heartbeat(
            "m1".into(),
            vec![InstanceReport {
                service: "web".into(),
                phase: InstancePhase::Running,
                restart_count: 0,
                last_exit_code: None,
                ip: None,
            }],
            Some("192.168.1.10".into()),
            SystemTime::now(),
        );
        assert!(observed.dns_entries(&state).is_empty());
    }

    #[test]
    fn joining_machines_are_handed_distinct_subnet_indices() {
        let mut state = DesiredState::default();
        state.join_machine("m1".into(), BTreeMap::new());
        state.join_machine("m2".into(), BTreeMap::new());
        state.join_machine("m3".into(), BTreeMap::new());

        let indices: Vec<Option<u8>> = ["m1", "m2", "m3"]
            .iter()
            .map(|n| state.machines[*n].subnet_index)
            .collect();
        assert_eq!(indices, vec![Some(1), Some(2), Some(3)]);

        // Rejoining keeps the index: a Keeper restart must not move its Instances
        // to another subnet and invalidate every DNS entry in the cluster.
        state.join_machine("m2".into(), BTreeMap::new());
        assert_eq!(state.machines["m2"].subnet_index, Some(2));
    }

    #[test]
    fn routing_peers_list_every_other_machine_that_has_reported_an_ip() {
        // Indices come from join_machine, so the Machines must go through it
        // rather than being inserted directly.
        let mut desired = DesiredState::default();
        for name in ["m1", "m2", "m3"] {
            desired.join_machine(name.into(), BTreeMap::new());
        }
        let mut observed = ObservedState::default();
        let now = SystemTime::now();
        // m3 has joined but not heartbeated: no LAN IP, so nobody can route to it.
        observed.record_heartbeat("m1".into(), vec![], Some("192.168.1.10".into()), now);
        observed.record_heartbeat("m2".into(), vec![], Some("192.168.1.11".into()), now);

        // From m1's point of view: m2 is a peer, m3 is not yet reachable.
        assert_eq!(
            observed.routing_peers(&desired, "m1"),
            vec![RoutingPeer {
                subnet_index: 2,
                lan_ip: "192.168.1.11".into(),
            }]
        );
        // Sorted by subnet index regardless of join order.
        assert_eq!(
            observed.routing_peers(&desired, "m3"),
            vec![
                RoutingPeer {
                    subnet_index: 1,
                    lan_ip: "192.168.1.10".into(),
                },
                RoutingPeer {
                    subnet_index: 2,
                    lan_ip: "192.168.1.11".into(),
                },
            ]
        );
    }
}
