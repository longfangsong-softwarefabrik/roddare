//! The Coordinator: the HTTP/JSON API, the Desired state, placement and the
//! observed state reported by Keepers.
//!
//! The command line is only a client of this API, so everything it does is
//! available programmatically from day one. Lock discipline: always take
//! `desired` before `observed`, never the reverse.

use crate::placement;
use crate::state::{self, DesiredState};
use crate::types::*;
use anyhow::Result;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

/// A Machine whose heartbeat is older than this is shown as `stale`. Nothing
/// else happens: failure handling is out of scope for the PoC.
const STALE_AFTER_SECS: u64 = 10;

pub type AppState = Arc<Coordinator>;

#[derive(Default)]
struct MachineObservation {
    last_heartbeat: Option<SystemTime>,
    instances: HashMap<String, InstanceReport>,
}

pub struct Coordinator {
    state_path: PathBuf,
    /// The Desired state. Persisted on every change (ADR 0003).
    desired: tokio::sync::Mutex<DesiredState>,
    /// What Keepers report. In memory only; rebuilt from heartbeats after a
    /// Coordinator restart (ADR 0003).
    observed: tokio::sync::Mutex<HashMap<String, MachineObservation>>,
}

impl Coordinator {
    pub fn new(state_path: PathBuf, desired: DesiredState) -> Self {
        Coordinator {
            state_path,
            desired: tokio::sync::Mutex::new(desired),
            observed: tokio::sync::Mutex::new(HashMap::new()),
        }
    }

    /// Place anything left unassigned (e.g. by a previous run) and persist.
    pub async fn place_pending(&self) -> Result<()> {
        let mut d = self.desired.lock().await;
        placement::place_unassigned(&mut d);
        self.save(&d).await
    }

    /// Persist the Desired state. The caller must hold the `desired` lock.
    async fn save(&self, d: &DesiredState) -> Result<()> {
        state::save_atomic(&self.state_path, d).await
    }
}

pub fn router(coord: AppState) -> Router {
    Router::new()
        .route("/api/v1/join", post(join))
        .route("/api/v1/machines", get(list_machines))
        .route("/api/v1/machines/{name}/heartbeat", post(heartbeat))
        .route("/api/v1/machines/{name}/labels", post(set_labels))
        .route("/api/v1/services", get(list_services).post(create_service))
        .route(
            "/api/v1/services/{name}",
            get(get_service).put(update_service).delete(delete_service),
        )
        .with_state(coord)
}

#[derive(Debug)]
struct ApiError(StatusCode, String);

impl ApiError {
    fn new(code: StatusCode, msg: impl Into<String>) -> Self {
        ApiError(code, msg.into())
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
        (self.0, Json(ErrorResponse { error: self.1 })).into_response()
    }
}

// ---- Keeper protocol -------------------------------------------------------

/// A Keeper joins under its Machine name. Rejoining under an existing name is
/// the same Machine reconnecting; the labels it sends are merged in, so labels
/// set from the command line survive a Keeper restart.
async fn join(
    State(c): State<AppState>,
    Json(req): Json<JoinRequest>,
) -> Result<impl IntoResponse, ApiError> {
    if req.name.trim().is_empty() {
        return Err(ApiError::bad_request("machine name must not be empty"));
    }
    let mut d = c.desired.lock().await;
    let machine = d
        .machines
        .entry(req.name.clone())
        .or_insert_with(|| MachineRecord { name: req.name.clone(), labels: BTreeMap::new() });
    for (k, v) in req.labels {
        machine.labels.insert(k, v);
    }
    // A new or relabelled Machine may make waiting Services placeable.
    placement::place_unassigned(&mut d);
    c.save(&d).await?;
    drop(d);

    let mut obs = c.observed.lock().await;
    let o = obs.entry(req.name).or_default();
    o.last_heartbeat = Some(SystemTime::now());
    Ok(StatusCode::OK)
}

/// Reports the Machine's Instances and receives its full assignment (ADR 0001).
async fn heartbeat(
    State(c): State<AppState>,
    Path(name): Path<String>,
    Json(req): Json<HeartbeatRequest>,
) -> Result<Json<HeartbeatResponse>, ApiError> {
    let mut d = c.desired.lock().await;
    let machine = d.machines.get_mut(&name).ok_or_else(|| {
        ApiError::not_found(format!("Machine '{name}' has not joined"))
    })?;
    // The Keeper reports only the labels it detects (os, arch); operator-set
    // ones survive across heartbeats.
    for (k, v) in req.labels {
        machine.labels.insert(k, v);
    }
    let services: Vec<ServiceSpec> = d
        .services
        .values()
        .filter(|s| s.machine.as_deref() == Some(name.as_str()))
        .map(|s| s.spec.clone())
        .collect();
    drop(d);

    {
        let mut obs = c.observed.lock().await;
        let o = obs.entry(name).or_default();
        o.last_heartbeat = Some(SystemTime::now());
        o.instances = req.instances.into_iter().map(|r| (r.service.clone(), r)).collect();
    }
    Ok(Json(HeartbeatResponse { services }))
}

/// Add or remove operator-set labels. `os` and `arch` are detected from the
/// Docker daemon and cannot be set by hand.
async fn set_labels(
    State(c): State<AppState>,
    Path(name): Path<String>,
    Json(req): Json<LabelsRequest>,
) -> Result<impl IntoResponse, ApiError> {
    for key in req.add.keys().chain(req.remove.iter()) {
        if key == "os" || key == "arch" {
            return Err(ApiError::bad_request(format!(
                "'{key}' is detected from the Docker daemon and cannot be set by hand"
            )));
        }
    }
    let mut d = c.desired.lock().await;
    let machine = d
        .machines
        .get_mut(&name)
        .ok_or_else(|| ApiError::not_found(format!("Machine '{name}' has not joined")))?;
    for (k, v) in req.add {
        machine.labels.insert(k, v);
    }
    for k in req.remove {
        machine.labels.remove(&k);
    }
    // A new label may make waiting Services placeable.
    placement::place_unassigned(&mut d);
    c.save(&d).await?;
    Ok(StatusCode::OK)
}

// ---- Operator API ----------------------------------------------------------

async fn list_services(State(c): State<AppState>) -> Result<Json<Vec<ServiceView>>, ApiError> {
    let d = c.desired.lock().await;
    let obs = c.observed.lock().await;
    let views = d
        .services
        .values()
        .map(|s| service_view(s, &d.machines, &obs))
        .collect();
    Ok(Json(views))
}

async fn get_service(
    State(c): State<AppState>,
    Path(name): Path<String>,
) -> Result<Json<ServiceView>, ApiError> {
    let d = c.desired.lock().await;
    let svc = d
        .services
        .get(&name)
        .ok_or_else(|| ApiError::not_found(format!("service '{name}' does not exist")))?;
    let obs = c.observed.lock().await;
    Ok(Json(service_view(svc, &d.machines, &obs)))
}

/// Create a Service. A duplicate name is rejected (story 19); updating an
/// existing Service goes through `PUT /services/{name}`.
async fn create_service(
    State(c): State<AppState>,
    Json(spec): Json<ServiceSpec>,
) -> Result<impl IntoResponse, ApiError> {
    state::validate_spec(&spec).map_err(ApiError::bad_request)?;
    let mut d = c.desired.lock().await;
    if d.services.contains_key(&spec.name) {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            format!("service '{}' already exists", spec.name),
        ));
    }
    let name = spec.name.clone();
    d.services.insert(name.clone(), Service { spec, machine: None });
    placement::place_unassigned(&mut d);
    c.save(&d).await?;
    let svc = d.services.get(&name).expect("just inserted");
    let obs = c.observed.lock().await;
    Ok((StatusCode::CREATED, Json(service_view(svc, &d.machines, &obs))))
}

/// Replace a Service's declaration. Its Instance is replaced with a brief
/// interruption (story 20); if the new constraints no longer fit the current
/// Machine, the Service is placed again.
async fn update_service(
    State(c): State<AppState>,
    Path(name): Path<String>,
    Json(spec): Json<ServiceSpec>,
) -> Result<impl IntoResponse, ApiError> {
    if spec.name != name {
        return Err(ApiError::bad_request("name in the body does not match the path"));
    }
    state::validate_spec(&spec).map_err(ApiError::bad_request)?;
    let mut d = c.desired.lock().await;
    // Check whether the current Machine still satisfies the new declaration
    // before mutating anything (borrow discipline: read, then write).
    let current_machine = d.services.get(&name).and_then(|s| s.machine.clone());
    if let Some(m) = &current_machine {
        let still_fits = d
            .machines
            .get(m)
            .is_some_and(|machine| placement::machine_satisfies(machine, &spec));
        #[allow(clippy::collapsible_if)]
        if !still_fits {
            if let Some(svc) = d.services.get_mut(&name) {
                svc.machine = None;
            }
        }
    }
    let svc = d
        .services
        .get_mut(&name)
        .ok_or_else(|| ApiError::not_found(format!("service '{name}' does not exist")))?;
    svc.spec = spec;
    placement::place_unassigned(&mut d);
    c.save(&d).await?;
    let svc = d.services.get(&name).expect("just updated");
    let obs = c.observed.lock().await;
    Ok(Json(service_view(svc, &d.machines, &obs)))
}

async fn delete_service(
    State(c): State<AppState>,
    Path(name): Path<String>,
) -> Result<StatusCode, ApiError> {
    let mut d = c.desired.lock().await;
    if d.services.remove(&name).is_none() {
        return Err(ApiError::not_found(format!("service '{name}' does not exist")));
    }
    c.save(&d).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn list_machines(State(c): State<AppState>) -> Result<Json<Vec<MachineView>>, ApiError> {
    let d = c.desired.lock().await;
    let obs = c.observed.lock().await;
    let now = SystemTime::now();
    let mut views = Vec::new();
    for (name, m) in &d.machines {
        let services: Vec<String> = d
            .services
            .values()
            .filter(|s| s.machine.as_deref() == Some(name))
            .map(|s| s.spec.name.clone())
            .collect();
        let (age, stale) = match obs.get(name).and_then(|o| o.last_heartbeat) {
            Some(t) => {
                let age = now.duration_since(t).unwrap_or_default().as_secs();
                (Some(age), age > STALE_AFTER_SECS)
            }
            None => (None, true),
        };
        views.push(MachineView {
            name: name.clone(),
            labels: m.labels.clone(),
            heartbeat_age_secs: age,
            stale,
            services,
        });
    }
    Ok(Json(views))
}

fn service_view(
    svc: &Service,
    machines: &BTreeMap<String, MachineRecord>,
    obs: &HashMap<String, MachineObservation>,
) -> ServiceView {
    let (state, restarts) = match &svc.machine {
        None => (
            ServiceStateView::Waiting {
                reason: placement::waiting_reason(&svc.spec, machines),
            },
            0,
        ),
        Some(m) => match obs.get(m).and_then(|o| o.instances.get(&svc.spec.name)) {
            None => (ServiceStateView::Starting, 0),
            Some(r) => (
                match r.phase {
                    InstancePhase::Pulling => ServiceStateView::Pulling,
                    InstancePhase::Running => ServiceStateView::Running,
                    InstancePhase::Exited => {
                        ServiceStateView::Restarting { last_exit_code: r.last_exit_code }
                    }
                },
                r.restart_count,
            ),
        },
    };
    ServiceView {
        name: svc.spec.name.clone(),
        image: svc.spec.image.clone(),
        command: svc.spec.command.clone(),
        env: svc.spec.env.clone(),
        on: svc.spec.on.clone(),
        constraints: svc.spec.constraints.clone(),
        machine: svc.machine.clone(),
        state,
        restarts,
    }
}

/// Unix seconds now; kept as a function so tests could freeze time if needed.
#[allow(dead_code)]
fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}