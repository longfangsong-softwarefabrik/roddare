//! The application layer: use-case orchestration over the domain.
//!
//! Submodules:
//! - [`coordinator`]: the Coordinator role's application service — it owns
//!   the two states, manages concurrency and persistence around them, and
//!   serves the HTTP/JSON API.
//! - [`keeper`]: the Keeper role's application service — it heartbeats to the
//!   Coordinator and executes reconciliation decisions against Docker.
//!
//! Everything here is orchestration; all cluster rules live in `domain/`.

pub mod coordinator;
pub mod keeper;
