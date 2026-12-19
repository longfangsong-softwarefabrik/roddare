//! The application layer: the Coordinator role's application service. It
//! owns the two states (Desired, persisted; observed, in memory),
//! orchestrates the domain operations over them, and serves them over
//! HTTP/JSON.
//!
//! The **Coordinator** of `CONTEXT.md` is a domain concept: the Desired state
//! plus the rules over it, which live in `domain.rs`. This struct is its
//! runtime host — an application service in the DDD sense: a thin layer that
//! manages concurrency and persistence around those domain objects and
//! contains no business rules of its own.
//!
//! Every method follows the same shape: take the locks, call a domain
//! operation on [`DesiredState`] or [`ObservedState`], persist if the Desired
//! state changed, project the result into a view. All cluster rules live in
//! `domain.rs`; nothing here decides anything.
//!
//! The command line is only a client of this API, so everything it does is
//! available programmatically from day one. Lock discipline: always take
//! `desired` before `observed`, never the reverse.

use super::keeper::{ExecCommand, ExecOutcome, HeartbeatRequest, HeartbeatResponse, JoinRequest};
use crate::domain::{self, DesiredState, LabelChangeError, ObservedState, ServiceStatus};
use crate::domain::{DnsEntry, InstanceReport, RoutingPeer, ServiceSpec};
use anyhow::Result;
use axum::extract::{ConnectInfo, Path, Request, State};
use axum::http::StatusCode;
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use roddare_sdk::{
    AccessKeyCreated, AccessKeyRequest, AccessKeyView, COORDINATOR_NAME, ErrorResponse,
    ExecRequest, ExecResult, LabelsRequest, MachineView, ServiceStateView, ServiceView,
    VolumeRequest, VolumeView,
};
use std::collections::BTreeMap;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::SystemTime;

pub type CoordinatorAppServiceRef = Arc<CoordinatorAppService>;

/// Exec requests waiting to be carried to a Keeper, and the HTTP callers
/// waiting for their outcomes. In memory only, like the observed state.
#[derive(Default)]
struct ExecQueue {
    next_id: u64,
    pending: BTreeMap<u64, PendingExec>,
    waiters: BTreeMap<u64, tokio::sync::oneshot::Sender<ExecResult>>,
}

struct PendingExec {
    machine: String,
    service: String,
    command: Vec<String>,
}

pub struct CoordinatorAppService {
    state_path: PathBuf,
    /// The Machine this Coordinator runs on: its bridge gateway is advertised
    /// as the reserved cluster-internal name (ADR 0008).
    own_machine: String,
    /// The Desired state. Persisted on every change (ADR 0003).
    desired: tokio::sync::Mutex<DesiredState>,
    /// What Keepers report. In memory only; rebuilt from heartbeats after a
    /// Coordinator restart (ADR 0003).
    observed: tokio::sync::Mutex<ObservedState>,
    /// One-shot exec commands on their way to Keepers and back.
    exec: tokio::sync::Mutex<ExecQueue>,
}

impl CoordinatorAppService {
    pub fn new(state_path: PathBuf, desired: DesiredState, own_machine: String) -> Self {
        CoordinatorAppService {
            state_path,
            own_machine,
            desired: tokio::sync::Mutex::new(desired),
            observed: tokio::sync::Mutex::new(ObservedState::default()),
            exec: tokio::sync::Mutex::new(ExecQueue::default()),
        }
    }

    /// Whether a request from `ip` comes from inside the cluster: a Machine's
    /// cluster subnet (`10.<index>.0.0/24`) or an already-joined Machine's LAN
    /// address (ADR 0008). Everything else is outside and needs an Access key.
    pub async fn is_in_cluster_source(&self, ip: IpAddr) -> bool {
        let desired = self.desired.lock().await;
        let observed = self.observed.lock().await;
        if let IpAddr::V4(v4) = ip {
            let octets = v4.octets();
            if octets[0] == 10
                && desired
                    .machines
                    .values()
                    .any(|m| m.subnet_index == Some(octets[1]))
            {
                return true;
            }
        }
        observed.has_lan_ip(&ip.to_string())
    }

    /// Whether `secret` matches a stored Access key.
    pub async fn verify_access_key(&self, secret: &str) -> bool {
        self.desired
            .lock()
            .await
            .verify_access_key(secret)
            .is_some()
    }

    /// This Machine's cluster subnet index, once it has joined.
    pub async fn own_subnet_index(&self) -> Option<u8> {
        self.desired
            .lock()
            .await
            .machines
            .get(&self.own_machine)
            .and_then(|m| m.subnet_index)
    }

    /// This Machine's LAN address, once its Keeper has reported it.
    pub async fn own_lan_ip(&self) -> Option<String> {
        self.observed
            .lock()
            .await
            .lan_ip_of(&self.own_machine)
            .map(str::to_string)
    }

    pub async fn list_access_keys(&self) -> Vec<AccessKeyView> {
        let desired = self.desired.lock().await;
        desired
            .access_keys
            .keys()
            .map(|name| AccessKeyView { name: name.clone() })
            .collect()
    }

    /// Create a named Access key; the plaintext is returned once.
    pub async fn create_access_key(&self, name: String) -> Result<AccessKeyCreated> {
        let mut desired = self.desired.lock().await;
        let key = desired
            .create_access_key(name.clone())
            .map_err(anyhow::Error::msg)?;
        self.save(&desired).await?;
        Ok(AccessKeyCreated { name, key })
    }

    /// Revoke an Access key immediately.
    pub async fn revoke_access_key(&self, name: String) -> Result<()> {
        let mut desired = self.desired.lock().await;
        if !desired.revoke_access_key(&name) {
            return Err(anyhow::anyhow!("Access key '{name}' does not exist"));
        }
        self.save(&desired).await
    }

    // ---- Orchestration ------------------------------------------------------
    // Lock, call a domain operation, persist if the Desired state changed.

    /// Place anything left unassigned (e.g. by a previous run) and persist.
    pub async fn place_unassigned_services(&self) -> Result<()> {
        let mut desired = self.desired.lock().await;
        domain::place_unassigned_services(&mut desired);
        self.save(&desired).await
    }

    /// A Keeper joins under its Machine name (domain: `join_machine`). A new
    /// or relabelled Machine may make waiting Services placeable. The Keeper's
    /// LAN address is recorded so its later heartbeats count as in-cluster.
    pub async fn join(
        &self,
        name: String,
        labels: BTreeMap<String, String>,
        lan_ip: Option<String>,
    ) -> Result<()> {
        let mut desired = self.desired.lock().await;
        desired.join_machine(name.clone(), labels);
        domain::place_unassigned_services(&mut desired);
        self.save(&desired).await?;
        drop(desired);
        if let Some(ip) = lan_ip {
            self.observed.lock().await.record_lan_ip(name, ip);
        }
        Ok(())
    }

    /// Record what a Machine's Keeper reports and hand back its full assignment,
    /// the cluster-wide DNS mapping (ADR 0001) and the routing facts it needs to
    /// reach other Machines (ADR 0006). Returns `None` if the Machine has not
    /// joined.
    pub async fn handle_heartbeat(
        &self,
        name: String,
        labels: BTreeMap<String, String>,
        instances: Vec<InstanceReport>,
        lan_ip: Option<String>,
        exec_results: Vec<ExecOutcome>,
    ) -> Result<Option<HeartbeatReply>> {
        // Deliver finished exec results before collecting pending commands, so
        // a result and its request never ride the same heartbeat.
        {
            let mut exec = self.exec.lock().await;
            for outcome in exec_results {
                let matches_machine = exec
                    .pending
                    .get(&outcome.id)
                    .is_some_and(|pending| pending.machine == name);
                if !matches_machine {
                    continue;
                }
                exec.pending.remove(&outcome.id);
                if let Some(tx) = exec.waiters.remove(&outcome.id) {
                    let _ = tx.send(ExecResult {
                        exit_code: outcome.exit_code,
                        stdout: outcome.stdout,
                        stderr: outcome.stderr,
                    });
                }
            }
        }

        let mut desired = self.desired.lock().await;
        if !desired.merge_detected_labels(&name, labels) {
            return Ok(None);
        }
        let services = desired.services_assigned_to(&name);
        let subnet_index = desired.machines.get(&name).and_then(|m| m.subnet_index);
        // The Volumes whose data lives on this Machine: its Keeper keeps a
        // directory for each and deletes the ones that stop being declared.
        let volumes = desired.volume_names_on(&name);

        let now = SystemTime::now();
        let mut observed = self.observed.lock().await;
        observed.record_heartbeat(name.clone(), instances, lan_ip, now);
        let mut dns_entries = domain::dns_entries(&desired, &observed);
        if let Some(index) = desired
            .machines
            .get(&self.own_machine)
            .and_then(|m| m.subnet_index)
        {
            dns_entries.push(DnsEntry {
                name: COORDINATOR_NAME.to_string(),
                ip: format!("10.{index}.0.1"),
            });
            dns_entries.sort_by(|a, b| a.name.cmp(&b.name));
        }
        // Peers are computed after recording this heartbeat so a Machine that has
        // just reported its LAN address becomes a route target immediately.
        let peers = domain::routing_peers(&desired, &observed, &name);
        let exec_requests = {
            let exec = self.exec.lock().await;
            exec.pending
                .iter()
                .filter(|(_, pending)| pending.machine == name)
                .map(|(id, pending)| ExecCommand {
                    id: *id,
                    service: pending.service.clone(),
                    command: pending.command.clone(),
                })
                .collect()
        };
        Ok(Some(HeartbeatReply {
            services,
            dns_entries,
            subnet_index,
            peers,
            volumes,
            exec_requests,
        }))
    }

    /// Queue a one-shot command for the Instance of Service `name` and wait
    /// for its Keeper to report the outcome. The request travels to the Keeper
    /// in a heartbeat response and the result returns in the next heartbeat
    /// (ADR 0001 — Keepers initiate all communication).
    pub async fn exec_service(&self, name: String, command: Vec<String>) -> Result<ExecResult> {
        if command.is_empty() {
            return Err(anyhow::anyhow!("command must not be empty"));
        }
        let machine = {
            let desired = self.desired.lock().await;
            let service = desired
                .services
                .get(&name)
                .ok_or_else(|| anyhow::anyhow!("service '{name}' does not exist"))?;
            service
                .machine
                .clone()
                .ok_or_else(|| anyhow::anyhow!("service '{name}' is not assigned to a Machine"))?
        };
        let rx = {
            let mut exec = self.exec.lock().await;
            let id = exec.next_id;
            exec.next_id = exec.next_id.wrapping_add(1);
            let (tx, rx) = tokio::sync::oneshot::channel();
            exec.pending.insert(
                id,
                PendingExec {
                    machine,
                    service: name,
                    command,
                },
            );
            exec.waiters.insert(id, tx);
            rx
        };
        rx.await
            .map_err(|_| anyhow::anyhow!("exec request was dropped before it completed"))
    }

    /// Add or remove operator-set labels on a Machine (domain:
    /// `apply_label_changes`). A new label may make waiting Services placeable.
    pub async fn update_labels(
        &self,
        name: String,
        add: BTreeMap<String, String>,
        remove: Vec<String>,
    ) -> Result<(), LabelChangeError> {
        let mut desired = self.desired.lock().await;
        match desired.apply_label_changes(&name, add, remove) {
            Ok(false) => return Err(LabelChangeError::NotJoined),
            Ok(true) => {}
            Err(e) => return Err(e),
        }
        domain::place_unassigned_services(&mut desired);
        self.save(&desired)
            .await
            .map_err(LabelChangeError::SaveFailed)?;
        Ok(())
    }

    /// Declare a Service (domain: `create_service` + placement). A duplicate
    /// name is rejected (story 19).
    pub async fn create_service(&self, spec: ServiceSpec) -> Result<ServiceView> {
        let mut desired = self.desired.lock().await;
        let name = spec.name.clone();
        desired.create_service(spec).map_err(anyhow::Error::msg)?;
        domain::place_unassigned_services(&mut desired);
        self.save(&desired).await?;
        let observed = self.observed.lock().await;
        Ok(self.service_view(&name, &desired, &observed))
    }

    /// Replace a Service's declaration (domain: `update_service` + placement).
    /// Its Instance is replaced with a brief interruption (story 20).
    pub async fn update_service(&self, name: String, spec: ServiceSpec) -> Result<ServiceView> {
        let mut desired = self.desired.lock().await;
        if !desired
            .update_service(&name, spec)
            .map_err(anyhow::Error::msg)?
        {
            return Err(anyhow::anyhow!("service '{name}' does not exist"));
        }
        domain::place_unassigned_services(&mut desired);
        self.save(&desired).await?;
        let observed = self.observed.lock().await;
        Ok(self.service_view(&name, &desired, &observed))
    }

    /// Remove a Service (domain: `delete_service`). Its Instance is removed by
    /// its Keeper at the next heartbeat. Its Volumes are untouched.
    pub async fn delete_service(&self, name: String) -> Result<()> {
        let mut desired = self.desired.lock().await;
        if !desired.delete_service(&name) {
            return Err(anyhow::anyhow!("service '{name}' does not exist"));
        }
        self.save(&desired).await
    }

    /// Declare a Volume on a Machine (domain: `create_volume`).
    pub async fn create_volume(&self, name: String, machine: String) -> Result<VolumeView> {
        let mut desired = self.desired.lock().await;
        desired
            .create_volume(name.clone(), machine)
            .map_err(anyhow::Error::msg)?;
        self.save(&desired).await?;
        Ok(self.volume_view(&name, &desired))
    }

    /// Remove a Volume (domain: `delete_volume`). Its Keeper deletes the data
    /// at the next heartbeat.
    pub async fn delete_volume(&self, name: String) -> Result<()> {
        let mut desired = self.desired.lock().await;
        desired.delete_volume(&name).map_err(anyhow::Error::msg)?;
        self.save(&desired).await
    }

    /// Everything `volume ls` shows: each Volume with its Machine and its users
    /// (story 44).
    pub async fn list_volumes(&self) -> Vec<VolumeView> {
        let desired = self.desired.lock().await;
        desired
            .volumes
            .keys()
            .map(|name| self.volume_view(name, &desired))
            .collect()
    }

    /// Everything `service ls` shows.
    pub async fn list_services(&self) -> Vec<ServiceView> {
        let desired = self.desired.lock().await;
        let observed = self.observed.lock().await;
        desired
            .services
            .keys()
            .map(|name| self.service_view(name, &desired, &observed))
            .collect()
    }

    /// One Service as `service ls` shows it.
    pub async fn get_service(&self, name: String) -> Result<ServiceView> {
        let desired = self.desired.lock().await;
        if !desired.services.contains_key(&name) {
            return Err(anyhow::anyhow!("service '{name}' does not exist"));
        }
        let observed = self.observed.lock().await;
        Ok(self.service_view(&name, &desired, &observed))
    }

    /// Everything `machine ls` shows. Machines cannot be removed.
    pub async fn list_machines(&self) -> Vec<MachineView> {
        let desired = self.desired.lock().await;
        let observed = self.observed.lock().await;
        let now = SystemTime::now();
        desired
            .machines
            .keys()
            .map(|name| MachineView {
                name: name.clone(),
                labels: desired.machines[name].labels.clone(),
                heartbeat_age_secs: observed.heartbeat_age_secs(name, now),
                stale: observed.machine_is_stale(name, now),
                services: desired.service_names_assigned_to(name),
                subnet_index: desired.machines[name].subnet_index,
                lan_ip: observed.lan_ip_of(name).map(str::to_string),
            })
            .collect()
    }

    // ---- Internals ---------------------------------------------------------

    /// Persist the Desired state. The caller must hold the `desired` lock.
    async fn save(&self, desired: &DesiredState) -> Result<()> {
        domain::save_atomic(&self.state_path, desired).await
    }

    /// Project one Service into what the command line shows: its declaration
    /// plus its status and restart count from the observed state.
    fn service_view(
        &self,
        name: &str,
        desired: &DesiredState,
        observed: &ObservedState,
    ) -> ServiceView {
        let spec = &desired.services[name].spec;
        let state = match domain::service_status(desired, observed, name) {
            Some(ServiceStatus::Waiting { reason }) => ServiceStateView::Waiting { reason },
            Some(ServiceStatus::Starting) => ServiceStateView::Starting,
            Some(ServiceStatus::Pulling) => ServiceStateView::Pulling,
            Some(ServiceStatus::Running) => ServiceStateView::Running,
            Some(ServiceStatus::Restarting { last_exit_code }) => {
                ServiceStateView::Restarting { last_exit_code }
            }
            None => ServiceStateView::Starting, // unreachable: name comes from the state
        };
        // The count outlives the exit: it stays visible while the Instance runs.
        let restarts = domain::restart_count(desired, observed, name).unwrap_or(0);
        ServiceView {
            name: spec.name.clone(),
            image: spec.image.clone(),
            command: spec.command.clone(),
            env: spec.env.clone(),
            user: spec.user.clone(),
            on: spec.on.clone(),
            constraints: spec.constraints.clone(),
            ports: spec.ports.clone(),
            mounts: spec.mounts.clone(),
            files: spec.files.clone(),
            machine: desired.services[name].machine.clone(),
            state,
            restarts,
        }
    }

    /// Project one Volume into what `volume ls` shows.
    fn volume_view(&self, name: &str, desired: &DesiredState) -> VolumeView {
        VolumeView {
            name: name.to_string(),
            machine: desired.volumes[name].machine.clone(),
            users: desired.volume_users(name),
        }
    }
}

// ---- Coordinator wire shapes ------------------------------------------------

/// Everything one heartbeat response carries back to its Keeper.
pub struct HeartbeatReply {
    pub services: Vec<ServiceSpec>,
    pub dns_entries: Vec<DnsEntry>,
    /// The requesting Machine's subnet index, if the Coordinator assigned one.
    pub subnet_index: Option<u8>,
    /// Other Machines to route to, with the LAN address each is reached through.
    pub peers: Vec<RoutingPeer>,
    /// The Volumes whose data lives on this Machine: their Keeper keeps a
    /// directory for each of them.
    pub volumes: Vec<String>,
    /// One-shot exec commands waiting for this Machine's Keeper.
    pub exec_requests: Vec<ExecCommand>,
}

// ---- HTTP layer -------------------------------------------------------------
// Thin adapters: parse the request, call an application service method,
// wrap the result. All cluster logic lives in `domain.rs`.

pub fn router(coord: CoordinatorAppServiceRef) -> Router {
    Router::new()
        .route("/api/v1/join", post(join))
        .route("/api/v1/machines", get(list_machines))
        .route("/api/v1/machines/{name}/heartbeat", post(handle_heartbeat))
        .route("/api/v1/machines/{name}/labels", post(update_labels))
        .route("/api/v1/services", get(list_services).post(create_service))
        .route(
            "/api/v1/services/{name}",
            get(get_service).put(update_service).delete(delete_service),
        )
        .route("/api/v1/services/{name}/exec", post(exec_service))
        .route("/api/v1/volumes", get(list_volumes).post(create_volume))
        .route("/api/v1/volumes/{name}", delete(delete_volume))
        .route("/api/v1/keys", get(list_keys).post(create_key))
        .route("/api/v1/keys/{name}", delete(revoke_key))
        .layer(middleware::from_fn_with_state(coord.clone(), require_auth))
        .with_state(coord)
}

/// Every request must come from inside the cluster or carry a valid Access key
/// (ADR 0008).
async fn require_auth(
    State(c): State<CoordinatorAppServiceRef>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    req: Request,
    next: Next,
) -> Response {
    if c.is_in_cluster_source(addr.ip()).await {
        return next.run(req).await;
    }
    let key = req
        .headers()
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "))
        .map(str::trim)
        .filter(|s| !s.is_empty());
    match key {
        Some(key) if c.verify_access_key(key).await => next.run(req).await,
        _ => {
            ApiError::new(StatusCode::UNAUTHORIZED, "missing or invalid Access key").into_response()
        }
    }
}

#[derive(Debug)]
struct ApiError {
    status: StatusCode,
    message: String,
}

impl ApiError {
    fn new(status: StatusCode, message: impl Into<String>) -> Self {
        ApiError {
            status,
            message: message.into(),
        }
    }

    fn bad_request(msg: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, msg)
    }

    fn not_found(msg: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, msg)
    }
}

impl From<anyhow::Error> for ApiError {
    fn from(e: anyhow::Error) -> Self {
        ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}"))
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (
            self.status,
            Json(ErrorResponse {
                error: self.message,
            }),
        )
            .into_response()
    }
}

/// A Keeper joins under its Machine name.
async fn join(
    State(c): State<CoordinatorAppServiceRef>,
    Json(req): Json<JoinRequest>,
) -> Result<impl IntoResponse, ApiError> {
    if req.name.trim().is_empty() {
        return Err(ApiError::bad_request("machine name must not be empty"));
    }
    c.join(req.name, req.labels, req.lan_ip).await?;
    Ok(StatusCode::OK)
}

/// Reports the Machine's Instances and receives its full assignment, DNS entries
/// and routing peers (ADR 0001, ADR 0006).
async fn handle_heartbeat(
    State(c): State<CoordinatorAppServiceRef>,
    Path(name): Path<String>,
    Json(req): Json<HeartbeatRequest>,
) -> Result<Json<HeartbeatResponse>, ApiError> {
    let reply = match c
        .handle_heartbeat(
            name,
            req.labels,
            req.instances,
            req.lan_ip,
            req.exec_results,
        )
        .await?
    {
        Some(r) => r,
        None => return Err(ApiError::not_found("Machine has not joined")),
    };
    Ok(Json(HeartbeatResponse {
        services: reply.services,
        dns_entries: reply.dns_entries,
        subnet_index: reply.subnet_index,
        peers: reply.peers,
        volumes: reply.volumes,
        exec_requests: reply.exec_requests,
    }))
}

/// Add or remove operator-set labels. `os` and `arch` are detected from the
/// Docker daemon and cannot be set by hand.
async fn update_labels(
    State(c): State<CoordinatorAppServiceRef>,
    Path(name): Path<String>,
    Json(req): Json<LabelsRequest>,
) -> Result<impl IntoResponse, ApiError> {
    match c.update_labels(name.clone(), req.add, req.remove).await {
        Ok(()) => Ok(StatusCode::OK),
        Err(LabelChangeError::NotJoined) => Err(ApiError::not_found(format!(
            "Machine '{name}' has not joined"
        ))),
        Err(LabelChangeError::SaveFailed(e)) => Err(ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("{e:#}"),
        )),
        Err(LabelChangeError::DetectedKeys(keys)) => Err(ApiError::bad_request(format!(
            "{:?} {} detected from the Docker daemon and cannot be set by hand",
            keys.join("', '"),
            if keys.len() == 1 { "is" } else { "are" },
        ))),
    }
}

async fn list_services(State(c): State<CoordinatorAppServiceRef>) -> Json<Vec<ServiceView>> {
    Json(c.list_services().await)
}

async fn get_service(
    State(c): State<CoordinatorAppServiceRef>,
    Path(name): Path<String>,
) -> Result<Json<ServiceView>, ApiError> {
    match c.get_service(name.clone()).await {
        Ok(view) => Ok(Json(view)),
        Err(e) if e.to_string().contains("does not exist") => Err(ApiError::not_found(format!(
            "Service '{name}' does not exist"
        ))),
        Err(e) => Err(e.into()),
    }
}

/// Create a Service. A duplicate name is rejected (story 19); updating an
/// existing Service goes through `PUT /services/{name}`.
async fn create_service(
    State(c): State<CoordinatorAppServiceRef>,
    Json(spec): Json<ServiceSpec>,
) -> Result<impl IntoResponse, ApiError> {
    match c.create_service(spec).await {
        Ok(view) => Ok((StatusCode::CREATED, Json(view))),
        Err(e) if e.to_string().contains("already exists") => {
            Err(ApiError::new(StatusCode::CONFLICT, format!("{e:#}")))
        }
        Err(e) => Err(e.into()),
    }
}

/// Replace a Service's declaration. Its Instance is replaced with a brief
/// interruption (story 20).
async fn update_service(
    State(c): State<CoordinatorAppServiceRef>,
    Path(name): Path<String>,
    Json(spec): Json<ServiceSpec>,
) -> Result<Json<ServiceView>, ApiError> {
    if spec.name != name {
        return Err(ApiError::bad_request(
            "name in the body does not match the path",
        ));
    }
    Ok(Json(c.update_service(name, spec).await?))
}

async fn delete_service(
    State(c): State<CoordinatorAppServiceRef>,
    Path(name): Path<String>,
) -> Result<StatusCode, ApiError> {
    c.delete_service(name).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Run a one-off command inside a Service's Instance. Non-interactive: returns
/// the command's exit code and captured output.
async fn exec_service(
    State(c): State<CoordinatorAppServiceRef>,
    Path(name): Path<String>,
    Json(req): Json<ExecRequest>,
) -> Result<Json<ExecResult>, ApiError> {
    if req.command.is_empty() {
        return Err(ApiError::bad_request("command must not be empty"));
    }
    match c.exec_service(name.clone(), req.command).await {
        Ok(result) => Ok(Json(result)),
        Err(e) if e.to_string().contains("does not exist") => Err(ApiError::not_found(format!(
            "Service '{name}' does not exist"
        ))),
        Err(e) if e.to_string().contains("not assigned") => {
            Err(ApiError::new(StatusCode::CONFLICT, format!("{e:#}")))
        }
        Err(e) => Err(e.into()),
    }
}

async fn list_machines(State(c): State<CoordinatorAppServiceRef>) -> Json<Vec<MachineView>> {
    Json(c.list_machines().await)
}

async fn list_volumes(State(c): State<CoordinatorAppServiceRef>) -> Json<Vec<VolumeView>> {
    Json(c.list_volumes().await)
}

/// Declare a Volume on a Machine (story 38). A duplicate name is rejected, like
/// a duplicate Service name.
async fn create_volume(
    State(c): State<CoordinatorAppServiceRef>,
    Json(req): Json<VolumeRequest>,
) -> Result<impl IntoResponse, ApiError> {
    if req.name.trim().is_empty() || req.machine.trim().is_empty() {
        return Err(ApiError::bad_request("a Volume needs a name and a Machine"));
    }
    match c.create_volume(req.name, req.machine).await {
        Ok(view) => Ok((StatusCode::CREATED, Json(view))),
        Err(e) if e.to_string().contains("already exists") => {
            Err(ApiError::new(StatusCode::CONFLICT, format!("{e:#}")))
        }
        Err(e) if e.to_string().contains("invalid volume name") => {
            Err(ApiError::bad_request(format!("{e:#}")))
        }
        Err(e) => Err(e.into()),
    }
}

/// Remove a Volume (story 43). A Volume still mounted by a Service is refused:
/// the data loss would be invisible to that Service.
async fn delete_volume(
    State(c): State<CoordinatorAppServiceRef>,
    Path(name): Path<String>,
) -> Result<StatusCode, ApiError> {
    match c.delete_volume(name.clone()).await {
        Ok(()) => Ok(StatusCode::NO_CONTENT),
        Err(e) if e.to_string().contains("does not exist") => Err(ApiError::not_found(format!(
            "Volume '{name}' does not exist"
        ))),
        Err(e) if e.to_string().contains("is used by") => {
            Err(ApiError::new(StatusCode::CONFLICT, format!("{e:#}")))
        }
        Err(e) => Err(e.into()),
    }
}

async fn list_keys(State(c): State<CoordinatorAppServiceRef>) -> Json<Vec<AccessKeyView>> {
    Json(c.list_access_keys().await)
}

async fn create_key(
    State(c): State<CoordinatorAppServiceRef>,
    Json(req): Json<AccessKeyRequest>,
) -> Result<impl IntoResponse, ApiError> {
    if req.name.trim().is_empty() {
        return Err(ApiError::bad_request("Access key name must not be empty"));
    }
    match c.create_access_key(req.name).await {
        Ok(created) => Ok((StatusCode::CREATED, Json(created))),
        Err(e) if e.to_string().contains("already exists") => {
            Err(ApiError::new(StatusCode::CONFLICT, format!("{e:#}")))
        }
        Err(e) => Err(e.into()),
    }
}

async fn revoke_key(
    State(c): State<CoordinatorAppServiceRef>,
    Path(name): Path<String>,
) -> Result<StatusCode, ApiError> {
    match c.revoke_access_key(name.clone()).await {
        Ok(()) => Ok(StatusCode::NO_CONTENT),
        Err(e) if e.to_string().contains("does not exist") => Err(ApiError::not_found(format!(
            "Access key '{name}' does not exist"
        ))),
        Err(e) => Err(e.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn in_cluster_sources_include_subnets_and_joined_lan_addresses() {
        let path =
            std::env::temp_dir().join(format!("roddare-coord-test-{}.json", std::process::id()));
        let desired = DesiredState::default();
        let app = CoordinatorAppService::new(path, desired, "m1".to_string());
        app.join("m1".to_string(), BTreeMap::new(), None)
            .await
            .unwrap();
        app.join(
            "m2".to_string(),
            BTreeMap::new(),
            Some("192.168.139.108".to_string()),
        )
        .await
        .unwrap();
        assert!(app.is_in_cluster_source("10.1.0.5".parse().unwrap()).await);
        assert!(app.is_in_cluster_source("10.2.0.5".parse().unwrap()).await);
        assert!(
            app.is_in_cluster_source("192.168.139.108".parse().unwrap())
                .await
        );
        assert!(!app.is_in_cluster_source("127.0.0.1".parse().unwrap()).await);
        assert!(
            !app.is_in_cluster_source("192.168.139.50".parse().unwrap())
                .await
        );
    }

    #[tokio::test]
    async fn exec_requests_travel_through_heartbeats_and_return_their_result() {
        let path = std::env::temp_dir().join(format!(
            "roddare-coord-exec-test-{}.json",
            std::process::id()
        ));
        let desired = DesiredState::default();
        let app = Arc::new(CoordinatorAppService::new(path, desired, "m1".to_string()));
        app.join("m1".to_string(), BTreeMap::new(), None)
            .await
            .unwrap();
        let spec = ServiceSpec {
            name: "web".to_string(),
            image: "nginx:alpine".to_string(),
            command: None,
            env: BTreeMap::new(),
            user: None,
            on: Some("m1".to_string()),
            constraints: Vec::new(),
            ports: Vec::new(),
            mounts: Vec::new(),
            files: Vec::new(),
        };
        app.create_service(spec).await.unwrap();

        let exec_app = app.clone();
        let waiter = tokio::spawn(async move {
            exec_app
                .exec_service(
                    "web".to_string(),
                    vec!["echo".to_string(), "hi".to_string()],
                )
                .await
                .unwrap()
        });

        // Wait for the HTTP caller to queue its request, then pick it up in a
        // heartbeat response. It stays pending until the result arrives.
        let reply = loop {
            let reply = app
                .handle_heartbeat(
                    "m1".to_string(),
                    BTreeMap::new(),
                    Vec::new(),
                    None,
                    Vec::new(),
                )
                .await
                .unwrap()
                .unwrap();
            if !reply.exec_requests.is_empty() {
                break reply;
            }
            tokio::task::yield_now().await;
        };
        assert_eq!(reply.exec_requests.len(), 1);
        let request = &reply.exec_requests[0];
        assert_eq!(request.service, "web");
        assert_eq!(request.command, vec!["echo", "hi"]);

        let repeated = app
            .handle_heartbeat(
                "m1".to_string(),
                BTreeMap::new(),
                Vec::new(),
                None,
                Vec::new(),
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(repeated.exec_requests.len(), 1);
        assert_eq!(repeated.exec_requests[0].id, request.id);

        let done = app
            .handle_heartbeat(
                "m1".to_string(),
                BTreeMap::new(),
                Vec::new(),
                None,
                vec![ExecOutcome {
                    id: request.id,
                    service: "web".to_string(),
                    exit_code: 0,
                    stdout: "hi\n".to_string(),
                    stderr: String::new(),
                }],
            )
            .await
            .unwrap()
            .unwrap();
        assert!(done.exec_requests.is_empty());
        let result = waiter.await.unwrap();
        assert_eq!(result.exit_code, 0);
        assert_eq!(result.stdout, "hi\n");
        assert!(result.stderr.is_empty());
    }

    #[tokio::test]
    async fn heartbeat_dns_entries_include_the_reserved_coordinator_name() {
        let path = std::env::temp_dir().join(format!(
            "roddare-coord-dns-test-{}.json",
            std::process::id()
        ));
        let desired = DesiredState::default();
        let app = CoordinatorAppService::new(path, desired, "m1".to_string());
        app.join("m1".to_string(), BTreeMap::new(), None)
            .await
            .unwrap();
        let reply = app
            .handle_heartbeat(
                "m1".to_string(),
                BTreeMap::new(),
                Vec::new(),
                None,
                Vec::new(),
            )
            .await
            .unwrap()
            .unwrap();
        let entry = reply
            .dns_entries
            .iter()
            .find(|e| e.name == COORDINATOR_NAME)
            .expect("coordinator entry");
        assert_eq!(entry.ip, "10.1.0.1");
    }
}
