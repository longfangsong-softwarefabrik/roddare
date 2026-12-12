//! The Keeper: joins the Coordinator under a Machine name, heartbeats to
//! receive its assignment, and reconciles that assignment against the
//! containers actually running on the Machine (ADR 0001, ADR 0002).
//!
//! When the Coordinator is unreachable the Keeper changes nothing: running
//! Instances keep running and keep being restarted as before (ADR 0003).

use crate::types::*;
use anyhow::{Context, Result};
use bollard::models::{ContainerCreateBody, ContainerSummaryStateEnum};
use bollard::query_parameters::{
    CreateContainerOptions, CreateImageOptionsBuilder, ListContainersOptions,
    RemoveContainerOptions,
};
use futures_util::StreamExt;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(3);
const RECONCILE_INTERVAL: Duration = Duration::from_secs(1);
/// Back-off cap for restarting an exited Instance (ADR 0002).
const BACKOFF_CAP_SECS: u64 = 30;
/// An Instance running this long continuously resets the back-off.
const STABLE_RESET: Duration = Duration::from_secs(60);

pub struct Config {
    pub machine: String,
    /// Coordinator base URL, e.g. `http://127.0.0.1:7777`.
    pub coordinator: String,
    /// Custom labels given at join time (`--label k=v`).
    pub labels: BTreeMap<String, String>,
}

#[derive(Default)]
struct Shared {
    /// Services assigned by the Coordinator, from the last heartbeat.
    assigned: Vec<ServiceSpec>,
    /// What each Instance is doing right now; sent at the next heartbeat.
    instances: HashMap<String, InstanceReport>,
}

type SharedState = Arc<tokio::sync::Mutex<Shared>>;

/// Runs forever: joins, then heartbeats and reconciles until the process dies.
pub async fn run(cfg: Config) -> Result<()> {
    let docker = bollard::Docker::connect_with_defaults().context(
        "connecting to the Docker daemon (set DOCKER_HOST if the socket is not at the default path)",
    )?;
    let info = docker.info().await.context("reading Docker daemon info")?;
    // Labels detected from the daemon. `os` comes from the kernel type, not
    // the daemon's branding: a Linux Machine runs Container Services.
    let mut detected: BTreeMap<String, String> = BTreeMap::new();
    if let Some(os) = &info.os_type {
        detected.insert("os".to_string(), os.to_lowercase());
    }
    if let Some(arch) = &info.architecture {
        detected.insert("arch".to_string(), arch.clone());
    }

    let http = reqwest::Client::new();
    join(&http, &cfg, &detected).await?;
    eprintln!(
        "roddare: Keeper for Machine '{}' joined {} (labels: {})",
        cfg.machine,
        cfg.coordinator,
        format_labels(&detected)
    );

    let shared: SharedState = Arc::new(tokio::sync::Mutex::new(Shared::default()));

    // Heartbeat task. It runs independently of reconciliation so a slow image
    // pull does not make the Machine look stale.
    {
        let http = http.clone();
        let cfg = Config {
            machine: cfg.machine.clone(),
            coordinator: cfg.coordinator.clone(),
            labels: BTreeMap::new(),
        };
        let detected = detected.clone();
        let shared = shared.clone();
        tokio::spawn(async move {
            loop {
                heartbeat_once(&http, &cfg, &detected, &shared).await;
                tokio::time::sleep(HEARTBEAT_INTERVAL).await;
            }
        });
    }

    // Reconciliation loop (ADR 0002): close the gap between assignment and reality.
    // Wait for the first heartbeat to complete before reconciling, so we don't
    // mistake "no assignment yet" for "everything is unassigned" and remove
    // containers that are actually ours. A Machine with zero assigned Services
    // legitimately has an empty assignment; the flag below distinguishes
    // "haven't heard yet" from "heard: run nothing".
    let keeper = Keeper { docker, machine: cfg.machine };
    let mut trackers: HashMap<String, RestartTracker> = HashMap::new();
    let mut first_heartbeat_done = false;
    loop {
        if !first_heartbeat_done {
            if shared.lock().await.assigned.is_empty()
                && shared.lock().await.instances.is_empty()
            {
                // Could still be the initial state; check again next tick.
                tokio::time::sleep(RECONCILE_INTERVAL).await;
                continue;
            }
            first_heartbeat_done = true;
        }
        if let Err(e) = keeper.reconcile(&shared, &mut trackers).await {
            eprintln!("roddare: reconcile error on {}: {e:#}", keeper.machine);
        }
        tokio::time::sleep(RECONCILE_INTERVAL).await;
    }
}

async fn heartbeat_once(
    http: &reqwest::Client,
    cfg: &Config,
    detected: &BTreeMap<String, String>,
    shared: &SharedState,
) {
    let reports = shared.lock().await.instances.values().cloned().collect();
    let body = HeartbeatRequest {
        labels: detected.clone(),
        instances: reports,
    };
    let url = format!("{}/api/v1/machines/{}/heartbeat", cfg.coordinator, cfg.machine);
    match http.post(&url).json(&body).send().await {
        Ok(resp) if resp.status() == reqwest::StatusCode::NOT_FOUND => {
            // The Coordinator lost its state; re-join as the same Machine.
            let _ = join(http, cfg, detected).await;
        }
        Ok(resp) if resp.status().is_success() => match resp.json::<HeartbeatResponse>().await {
            Ok(HeartbeatResponse { services }) => shared.lock().await.assigned = services,
            Err(e) => eprintln!("roddare: bad heartbeat response: {e}"),
        },
        Ok(resp) => eprintln!("roddare: heartbeat rejected: HTTP {}", resp.status()),
        Err(e) => eprintln!(
            "roddare: Coordinator unreachable ({e}); Instances on {} keep running",
            cfg.machine
        ),
    }
}

async fn join(
    http: &reqwest::Client,
    cfg: &Config,
    detected: &BTreeMap<String, String>,
) -> Result<()> {
    let mut labels = detected.clone();
    for (k, v) in &cfg.labels {
        labels.insert(k.clone(), v.clone());
    }
    let resp = http
        .post(format!("{}/api/v1/join", cfg.coordinator))
        .json(&JoinRequest { name: cfg.machine.clone(), labels })
        .send()
        .await?;
    if !resp.status().is_success() {
        anyhow::bail!(
            "join rejected: HTTP {} {}",
            resp.status(),
            resp.text().await.unwrap_or_default()
        );
    }
    Ok(())
}

fn format_labels(labels: &BTreeMap<String, String>) -> String {
    labels
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join(",")
}

// ---- Reconciliation --------------------------------------------------------

struct Keeper {
    docker: bollard::Docker,
    machine: String,
}

/// Restart bookkeeping for one Service's Instance (ADR 0002).
#[derive(Default)]
struct RestartTracker {
    /// Restarts performed in the current failure episode; resets after stable running.
    attempts: u32,
    /// What was last observed or done; `None` until first observation.
    stage: Option<Stage>,
}

enum Stage {
    /// Running since this instant; used for the stability reset.
    Running(Instant),
    /// Exited; waiting until this instant before restarting (back-off).
    WaitingBackoff(Instant),
    /// A start was issued; outcome unknown until the next observation.
    Started,
}

/// 1 s, doubling, capped at 30 s. `attempts` counts restarts already performed.
fn backoff_delay(attempts: u32) -> Duration {
    let secs = 2u64.saturating_pow(attempts.min(16)).min(BACKOFF_CAP_SECS);
    Duration::from_secs(secs.max(1))
}

impl Keeper {
    async fn reconcile(
        &self,
        shared: &SharedState,
        trackers: &mut HashMap<String, RestartTracker>,
    ) -> Result<()> {
        let assigned = shared.lock().await.assigned.clone();
        let by_name: HashMap<&str, &ServiceSpec> =
            assigned.iter().map(|s| (s.name.as_str(), s)).collect();

        // Only containers carrying this Machine's label are ever touched; a
        // restarted Keeper adopts them instead of recreating them (ADR 0003).
        let mut filters = HashMap::new();
        filters.insert(
            "label".to_string(),
            vec![format!("roddare.machine={}", self.machine)],
        );
        let opts = ListContainersOptions {
            all: true,
            filters: Some(filters),
            ..Default::default()
        };
        let containers = self.docker.list_containers(Some(opts)).await?;

        let mut seen: HashSet<String> = HashSet::new();
        for c in &containers {
            let Some(labels) = &c.labels else { continue };
            let Some(svc_name) = labels.get("roddare.service") else { continue };
            if labels.get("roddare.machine").is_some_and(|m| m != &self.machine) {
                continue;
            }
            let container_id = c.id.clone().context("container without id")?;

            let Some(spec) = by_name.get(svc_name.as_str()) else {
                // No longer assigned: remove the Instance.
                eprintln!("roddare: removing Instance of '{svc_name}' from {}", self.machine);
                self.remove_instance(&container_id).await?;
                trackers.remove(svc_name);
                continue;
            };
            seen.insert(svc_name.clone());

            let spec = *spec; // by_name yields &&ServiceSpec
            if labels.get("roddare.spec").map(String::as_str) != Some(spec.spec_json().as_str()) {
                // The Service changed: replace the Instance (story 20).
                eprintln!("roddare: replacing Instance of '{svc_name}' on {}", self.machine);
                let _ = self.remove_instance(&container_id).await;
                trackers.remove(svc_name);
                self.create_instance(spec, shared, trackers).await?;
                continue;
            }

            match c.state.as_ref() {
                Some(ContainerSummaryStateEnum::RUNNING) => {
                    let t = trackers.entry(svc_name.clone()).or_default();
                    match &mut t.stage {
                        Some(Stage::Running(since)) => {
                            if since.elapsed() >= STABLE_RESET {
                                t.attempts = 0;
                            }
                        }
                        _ => t.stage = Some(Stage::Running(Instant::now())),
                    }
                    self.report(shared, svc_name, InstancePhase::Running, t.attempts, None).await;
                }
                Some(ContainerSummaryStateEnum::EXITED)
                | Some(ContainerSummaryStateEnum::CREATED)
                | Some(ContainerSummaryStateEnum::DEAD) => {
                    let exit_code = if matches!(c.state.as_ref(), Some(ContainerSummaryStateEnum::EXITED)) {
                        self.exit_code(&container_id).await
                    } else {
                        None
                    };
                    let t = trackers.entry(svc_name.clone()).or_default();
                    let now = Instant::now();
                    let mut restart_now = false;
                    match &mut t.stage {
                        Some(Stage::WaitingBackoff(until)) if now >= *until => {
                            eprintln!(
                                "roddare: restarting Instance of '{svc_name}' on {} (attempt {})",
                                self.machine,
                                t.attempts + 1
                            );
                            restart_now = true;
                        }
                        // A new failure (or a first sight of an exited container):
                        // schedule the restart with back-off.
                        _ => {
                            let delay = backoff_delay(t.attempts);
                            t.stage = Some(Stage::WaitingBackoff(now + delay));
                        }
                    }
                    if restart_now {
                        self.docker.start_container(&container_id, None).await?;
                        t.attempts += 1;
                        t.stage = Some(Stage::Started);
                    }
                    self.report(shared, svc_name, InstancePhase::Exited, t.attempts, exit_code)
                        .await;
                }
                // paused / restarting / stopping: leave alone.
                _ => {}
            }
        }

        // Assigned Services without an Instance: create one.
        for (name, spec) in &by_name {
            if !seen.contains(*name) {
                self.create_instance(spec, shared, trackers).await?;
            }
        }

        // Drop reports of Services no longer assigned.
        shared
            .lock()
            .await
            .instances
            .retain(|name, _| by_name.contains_key(name.as_str()));
        Ok(())
    }

    /// Pull the image if needed, then create and start the Instance.
    async fn create_instance(
        &self,
        spec: &ServiceSpec,
        shared: &SharedState,
        trackers: &mut HashMap<String, RestartTracker>,
    ) -> Result<()> {
        let no_options: Option<bollard::query_parameters::InspectImageOptions> = None;
        if self.docker.inspect_image(&spec.image, no_options).await.is_err() {
            self.report(shared, &spec.name, InstancePhase::Pulling, 0, None).await;
            eprintln!("roddare: pulling image {} for '{}/{}'", spec.image, self.machine, spec.name);
            pull_image(&self.docker, &spec.image).await?;
        }

        let mut labels = HashMap::new();
        labels.insert("roddare.machine".to_string(), self.machine.clone());
        labels.insert("roddare.service".to_string(), spec.name.clone());
        labels.insert("roddare.spec".to_string(), spec.spec_json());
        let body = ContainerCreateBody {
            image: Some(spec.image.clone()),
            cmd: spec.command.clone(),
            env: if spec.env.is_empty() {
                None
            } else {
                Some(spec.env.iter().map(|(k, v)| format!("{k}={v}")).collect())
            },
            labels: Some(labels),
            // No restart policy: deciding when to restart is the Keeper's job (ADR 0002).
            ..Default::default()
        };
        let container_name = format!("roddare-{}", spec.name);
        eprintln!("roddare: creating Instance '{}' on {}", spec.name, self.machine);
        self.docker
            .create_container(
                Some(CreateContainerOptions { name: Some(container_name.clone()), ..Default::default() }),
                body,
            )
            .await?;
        self.docker.start_container(&container_name, None).await?;

        let t = trackers.entry(spec.name.clone()).or_default();
        t.stage = Some(Stage::Started);
        Ok(())
    }

    async fn remove_instance(&self, container_id: &str) -> Result<()> {
        // Ignore "not running"; force covers a container that refuses to stop.
        let _ = self.docker.stop_container(container_id, None).await;
        self.docker
            .remove_container(
                container_id,
                Some(RemoveContainerOptions { force: true, ..Default::default() }),
            )
            .await?;
        Ok(())
    }

    async fn exit_code(&self, container_id: &str) -> Option<i64> {
        self.docker
            .inspect_container(container_id, None)
            .await
            .ok()?
            .state
            .and_then(|s| s.exit_code)
    }

    async fn report(
        &self,
        shared: &SharedState,
        service: &str,
        phase: InstancePhase,
        restart_count: u32,
        last_exit_code: Option<i64>,
    ) {
        let mut s = shared.lock().await;
        s.instances.insert(
            service.to_string(),
            InstanceReport {
                service: service.to_string(),
                phase,
                restart_count,
                last_exit_code,
            },
        );
    }
}

// ---- Image pulling ---------------------------------------------------------

async fn pull_image(docker: &bollard::Docker, image: &str) -> Result<()> {
    let (from, tag) = split_image_ref(image);
    let mut builder = CreateImageOptionsBuilder::default().from_image(&from);
    if let Some(tag) = &tag {
        builder = builder.tag(tag);
    }
    let mut stream = docker.create_image(Some(builder.build()), None, None);
    while let Some(item) = stream.next().await {
        item?;
    }
    Ok(())
}

/// Split `repo:tag` for the pull API. Digests and untagged refs pass through;
/// a colon before the last slash is a registry port, not a tag separator.
fn split_image_ref(image: &str) -> (String, Option<String>) {
    if image.contains('@') {
        return (image.to_string(), None);
    }
    let last_slash = image.rfind('/');
    match image.rfind(':') {
        Some(i) if last_slash.is_none_or(|s| i > s) => {
            (image[..i].to_string(), Some(image[i + 1..].to_string()))
        }
        _ => (image.to_string(), None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_doubles_and_caps() {
        assert_eq!(backoff_delay(0), Duration::from_secs(1));
        assert_eq!(backoff_delay(1), Duration::from_secs(2));
        assert_eq!(backoff_delay(4), Duration::from_secs(16));
        assert_eq!(backoff_delay(5), Duration::from_secs(30)); // 32 capped
        assert_eq!(backoff_delay(100), Duration::from_secs(30));
    }

    #[test]
    fn image_refs_split_into_repo_and_tag() {
        assert_eq!(split_image_ref("nginx"), ("nginx".into(), None));
        assert_eq!(split_image_ref("nginx:alpine"), ("nginx".into(), Some("alpine".into())));
        assert_eq!(
            split_image_ref("registry.example.com:5000/team/app:v2"),
            ("registry.example.com:5000/team/app".into(), Some("v2".into()))
        );
        assert_eq!(
            split_image_ref("localhost:5000/img"),
            ("localhost:5000/img".into(), None)
        );
        assert_eq!(
            split_image_ref("nginx@sha256:abc123"),
            ("nginx@sha256:abc123".into(), None)
        );
    }
}