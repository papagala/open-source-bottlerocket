//! Thin wrappers around the AWS SDK clients.
//!
//! Each module owns one SDK service and exposes only the operations the
//! orchestrator actually needs. Tests in `tests/` use the Smithy mock client
//! to replace these clients with canned responses.

pub mod cloudformation;
pub mod ec2;
pub mod ssm;
