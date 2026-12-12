//! Where each Service runs.
//!
//! The Coordinator keeps a Service on its Machine once placed. Placement only
//! happens for Services without a Machine, or after an update whose new
//! constraints the current Machine no longer satisfies (the handler in
//! `coordinator.rs` clears the assignment in that case).

use crate::state::DesiredState;
use crate::types::{MachineRecord, ServiceSpec};
use std::collections::BTreeMap;

/// Does this Machine satisfy every constraint of the declaration?
pub fn machine_satisfies(machine: &MachineRecord, spec: &ServiceSpec) -> bool {
    #[allow(clippy::collapsible_if)]
    if let Some(on) = &spec.on {
        if machine.name != *on {
            return false;
        }
    }
    spec.constraints.iter().all(|c| {
        machine
            .labels
            .get(&c.key)
            .is_some_and(|v| v == &c.value)
    })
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
        candidates.retain(|m| {
            m.labels
               .get(&c.key)
               .is_some_and(|v| v == &c.value)
        });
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
pub fn place_unassigned(state: &mut DesiredState) {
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
            if best.as_ref().is_none_or(|(_, best_load)| *load < *best_load) {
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
    use crate::types::{LabelConstraint, MachineRecord, Service, ServiceSpec};
    use std::collections::BTreeMap;

    fn machine(name: &str, labels: &[(&str, &str)]) -> MachineRecord {
        MachineRecord {
            name: name.into(),
            labels: labels.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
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
            machines: names.iter().map(|n| ((*n).to_string(), machine(n, &[]))).collect(),
        }
    }

    #[test]
    fn two_new_services_land_on_different_machines() {
        let mut state = state_with_machines(&["m1", "m2"]);
        for name in ["a", "b"] {
            state.services.insert(name.into(), Service { spec: spec(name), machine: None });
        }
        place_unassigned(&mut state);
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
            constraints: vec![LabelConstraint { key: "gpu".into(), value: "true".into() }],
            ..spec("g1")
        };
        state.services.insert("g1".into(), Service { spec: gpu.clone(), machine: None });
        state.services.insert("g2".into(), Service { spec: ServiceSpec { constraints: gpu.constraints.clone(), ..spec("g2") }, machine: None });
        place_unassigned(&mut state);
        // m1 never qualifies; among m2 and m3 the first is emptier, then the second.
        assert_eq!(state.services["g1"].machine.as_deref(), Some("m2"));
        assert_eq!(state.services["g2"].machine.as_deref(), Some("m3"));
    }

    #[test]
    fn on_constraint_pins_to_the_named_machine() {
        let mut state = state_with_machines(&["m1", "m2"]);
        let pinned = ServiceSpec { on: Some("m2".into()), ..spec("p") };
        state.services.insert("p".into(), Service { spec: pinned, machine: None });
        place_unassigned(&mut state);
        assert_eq!(state.services["p"].machine.as_deref(), Some("m2"));
    }

    #[test]
    fn existing_assignment_is_kept_even_when_another_machine_is_emptier() {
        let mut state = state_with_machines(&["m1", "m2"]);
        state.services.insert(
            "s".into(),
            Service { spec: spec("s"), machine: Some("m2".into()) },
        );
        place_unassigned(&mut state);
        assert_eq!(state.services["s"].machine.as_deref(), Some("m2"));
    }

    #[test]
    fn unplaceable_service_waits_with_a_reason() {
        let mut state = state_with_machines(&["m1"]);
        let gpu = ServiceSpec {
            constraints: vec![LabelConstraint { key: "gpu".into(), value: "true".into() }],
            ..spec("g")
        };
        state.services.insert("g".into(), Service { spec: gpu.clone(), machine: None });
        place_unassigned(&mut state);
        assert_eq!(state.services["g"].machine, None);
        assert_eq!(
            waiting_reason(&gpu, &state.machines),
            "no Machine with label gpu=true"
        );

        // A suitable Machine appears: the Service is placed without resubmission.
        state.machines.insert("m2".into(), machine("m2", &[("gpu", "true")]));
        place_unassigned(&mut state);
        assert_eq!(state.services["g"].machine.as_deref(), Some("m2"));
    }

    #[test]
    fn waiting_reasons_name_the_missing_machine_or_label() {
        let state = state_with_machines(&["m1"]);
        let missing_machine = ServiceSpec { on: Some("m9".into()), ..spec("x") };
        assert_eq!(waiting_reason(&missing_machine, &state.machines), "no Machine named m9");

        let mut m1 = machine("m1", &[]);
        let lacks_label = ServiceSpec {
            on: Some("m1".into()),
            constraints: vec![LabelConstraint { key: "gpu".into(), value: "true".into() }],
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
                LabelConstraint { key: "gpu".into(), value: "true".into() },
                LabelConstraint { key: "tier".into(), value: "slow".into() },
            ],
            ..spec("z")
        };
        assert!(!machine_satisfies(&m, &both)); // tier mismatch
        let ok = ServiceSpec {
            on: Some("m1".into()),
            constraints: vec![LabelConstraint { key: "gpu".into(), value: "true".into() }],
            ..spec("z")
        };
        assert!(machine_satisfies(&m, &ok));
    }
}