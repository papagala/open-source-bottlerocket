//! Command-line interface.

use std::path::PathBuf;

use clap::Parser;

/// Pre-bake container images into a Bottlerocket EBS data-volume snapshot.
///
/// Reads a YAML config describing the AWS region, subnet, AMI, instance shape,
/// and the list of images to cache. Deploys a temporary CloudFormation stack
/// with one Bottlerocket EC2 instance, pulls every image into containerd via
/// SSM, snapshots `/dev/xvdb`, and prints the new snapshot ID on stdout.
#[derive(Debug, Parser)]
#[command(name = "open-source-bottlerocket", version, about, long_about = None)]
pub struct Cli {
    /// Path to the YAML config file (see `examples/config.yaml`).
    #[arg(short, long, env = "SNAPSHOT_CONFIG")]
    pub config: PathBuf,

    /// AWS region. Overrides `region` in the config file.
    #[arg(short, long, env = "SNAPSHOT_REGION")]
    pub region: Option<String>,

    /// Existing snapshot to use as the base for `/dev/xvdb` (incremental mode).
    /// Without this, the data volume starts empty and every image is pulled fresh.
    #[arg(long, env = "SNAPSHOT_BASE_SNAPSHOT_ID")]
    pub base_snapshot_id: Option<String>,
}
