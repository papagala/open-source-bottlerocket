//! Library entry point.
//!
//! The binary in `src/main.rs` is a thin wrapper that parses CLI args and
//! hands off to [`orchestrator::run`]. Everything testable lives here so it
//! can be exercised with the Smithy mock client in `tests/`.

pub mod aws;
pub mod cli;
pub mod config;
pub mod images;
pub mod orchestrator;

pub use config::SnapshotConfig;
pub use orchestrator::{run, run_with_clients, SnapshotResult};

/// CloudFormation template baked into the binary so it ships as a single
/// artefact. Kept in sync with `cloudformation/snapshot_instance.yaml`.
pub const CFN_TEMPLATE: &str = include_str!("../cloudformation/snapshot_instance.yaml");
