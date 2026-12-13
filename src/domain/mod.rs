//! The domain layer: the cluster's rules, with no knowledge of HTTP.
//!
//! Submodules:
//! - [`model`]: the core nouns — Services, Machines, Instances and their
//!   labels. Everything else in the domain is defined over these.
//! - [`state`]: the Desired state — what it is, how it persists, and its rules
//!   (validation, placement, labels).
//! - [`reconcile`]: the Keeper's reconciliation rules — which Instances to
//!   create, replace or remove as assignment diverges from reality.
//! - [`restart`]: the Keeper's restart policy for exited Instances (ADR 0002).
//!
//! Everything here is pure domain logic; the application layer
//! (`application/coordinator.rs`, `application/keeper.rs`) calls these
//! functions, never the other way round.

pub mod model;
pub mod reconcile;
pub mod restart;
pub mod state;

pub use model::{
    DnsEntry, InstancePhase, InstanceReport, LabelConstraint, MachineRecord, Service, ServiceSpec,
};

pub use state::{
    DesiredState, LabelChangeError, ObservedState, ServiceStatus, load, place_unassigned_services,
    save_atomic,
};
