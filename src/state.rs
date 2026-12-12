//! The Desired state and its persistence.
//!
//! The whole state lives in one JSON file, written atomically (temporary file,
//! then rename). A PoC choice, expected to be revisited.

use crate::types::{MachineRecord, Service, ServiceSpec};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DesiredState {
    pub services: BTreeMap<String, Service>,
    pub machines: BTreeMap<String, MachineRecord>,
}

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

/// Reject declarations the cluster cannot honour. The name doubles as part of
/// a container name (`roddare-<name>`), so it follows Docker's rules and then
/// some: `[a-zA-Z0-9][a-zA-Z0-9_-]*`.
pub fn validate_spec(spec: &ServiceSpec) -> Result<(), String> {
    let name_ok = !spec.name.is_empty()
        && spec.name.chars().next().is_some_and(|c| c.is_ascii_alphanumeric())
        && spec.name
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::LabelConstraint;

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
            assert!(validate_spec(&spec).is_err(), "name {bad:?} should be rejected");
        }
        spec.name = "ok_name-1".into();
        assert!(validate_spec(&spec).is_ok());

        spec.image = "  ".into();
        assert!(validate_spec(&spec).is_err());
    }
}