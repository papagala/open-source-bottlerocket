//! End-to-end workflow.
//!
//! [`run`] is the entry point used by the binary. [`run_with_clients`] takes
//! pre-built AWS SDK clients so tests can inject mocks.

use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use aws_config::BehaviorVersion;
use aws_config::Region;
use aws_sdk_cloudformation::Client as CfnClient;
use aws_sdk_ec2::Client as Ec2Client;
use aws_sdk_ssm::Client as SsmClient;
use tracing::info;

use crate::aws::{cloudformation, ec2, ssm};
use crate::cli::Cli;
use crate::config::SnapshotConfig;
use crate::images::puller;
use crate::CFN_TEMPLATE;

/// Output of a successful run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotResult {
    pub snapshot_id: String,
    pub region: String,
    pub environment: String,
}

/// Build SDK clients from the ambient AWS environment and run the workflow.
pub async fn run(cli: Cli) -> Result<SnapshotResult> {
    let config = SnapshotConfig::load(&cli.config).context("loading config")?;
    let region = cli.region.clone().unwrap_or_else(|| config.region.clone());

    let aws_cfg = aws_config::defaults(BehaviorVersion::latest())
        .region(Region::new(region.clone()))
        .load()
        .await;
    let cfn = CfnClient::new(&aws_cfg);
    let ec2 = Ec2Client::new(&aws_cfg);
    let ssm = SsmClient::new(&aws_cfg);

    run_with_clients(
        &cfn,
        &ec2,
        &ssm,
        &config,
        &region,
        cli.base_snapshot_id.as_deref(),
    )
    .await
}

/// Workflow body, with all AWS clients injected. Tests call this directly.
pub async fn run_with_clients(
    cfn: &CfnClient,
    ec2_client: &Ec2Client,
    ssm_client: &SsmClient,
    config: &SnapshotConfig,
    region: &str,
    base_snapshot_id: Option<&str>,
) -> Result<SnapshotResult> {
    let environment = config.environment.clone();
    let unique_suffix = make_unique_suffix();
    let stack_name = format!("bottlerocket-snapshot-{environment}-{unique_suffix}");

    let subnet_id = config.primary_subnet();
    let vpc_id = ec2::get_vpc_from_subnet(ec2_client, subnet_id)
        .await
        .with_context(|| format!("looking up VPC for subnet {subnet_id}"))?;

    let params = build_stack_parameters(config, &vpc_id, &unique_suffix, base_snapshot_id);

    print_banner(config, region, &stack_name, base_snapshot_id);

    // From here on, the stack must be cleaned up regardless of outcome.
    let instance_id =
        match cloudformation::deploy_stack(cfn, &stack_name, CFN_TEMPLATE, &params, "InstanceId")
            .await
        {
            Ok(id) => id,
            Err(err) => {
                cloudformation::delete_stack(cfn, &stack_name).await;
                return Err(err);
            }
        };

    let result = run_after_stack(
        ec2_client,
        ssm_client,
        &instance_id,
        &unique_suffix,
        config,
        base_snapshot_id,
        region,
        &environment,
    )
    .await;

    cloudformation::delete_stack(cfn, &stack_name).await;
    result
}

#[allow(clippy::too_many_arguments)]
async fn run_after_stack(
    ec2_client: &Ec2Client,
    ssm_client: &SsmClient,
    instance_id: &str,
    unique_suffix: &str,
    config: &SnapshotConfig,
    base_snapshot_id: Option<&str>,
    region: &str,
    environment: &str,
) -> Result<SnapshotResult> {
    info!(instance_id, "instance launched");
    ec2::tag_attached_volumes(ec2_client, instance_id, unique_suffix).await?;

    info!("waiting for SSM agent to come online");
    ssm::wait_for_agent(ssm_client, instance_id).await?;

    puller::stop_kubelet(ssm_client, instance_id).await?;

    let cached = if base_snapshot_id.is_some() {
        let cached = puller::list_cached_images(ssm_client, instance_id).await;
        info!(count = cached.len(), "found cached images on base snapshot");
        cached
    } else {
        Vec::new()
    };

    let summary = puller::pull_all(ssm_client, instance_id, &config.images, &cached).await?;
    info!(
        pulled = summary.pulled,
        skipped = summary.skipped,
        failed = summary.failed.len(),
        "image pull summary"
    );
    summary.into_result()?;

    ec2::stop_instance(ec2_client, instance_id).await?;
    let volume_id = ec2::get_data_volume_id(ec2_client, instance_id, "/dev/xvdb").await?;
    info!(%volume_id, "creating EBS snapshot");

    let snapshot_id = ec2::create_snapshot(ec2_client, &volume_id, environment).await?;
    info!(%snapshot_id, "snapshot created — waiting for completion");
    ec2::wait_for_snapshot(ec2_client, &snapshot_id).await?;

    Ok(SnapshotResult {
        snapshot_id,
        region: region.to_string(),
        environment: environment.to_string(),
    })
}

fn build_stack_parameters(
    config: &SnapshotConfig,
    vpc_id: &str,
    unique_suffix: &str,
    base_snapshot_id: Option<&str>,
) -> BTreeMap<String, String> {
    let mut params: BTreeMap<String, String> = BTreeMap::new();
    params.insert("AmiId".into(), config.ami.id.clone());
    params.insert("SubnetId".into(), config.primary_subnet().to_string());
    params.insert("VpcId".into(), vpc_id.to_string());
    params.insert("UniqueSuffix".into(), unique_suffix.to_string());
    params.insert("InstanceProfile".into(), config.instance.profile.clone());
    params.insert("InstanceType".into(), config.instance.instance_type.clone());
    params.insert(
        "DataVolumeSize".into(),
        config.ebs.volume_size_gib.to_string(),
    );
    if let Some(base) = base_snapshot_id {
        params.insert("BaseSnapshotId".into(), base.to_string());
    }
    params
}

fn make_unique_suffix() -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let pid = std::process::id();
    format!("{now}-{pid}")
}

fn print_banner(
    config: &SnapshotConfig,
    region: &str,
    stack_name: &str,
    base_snapshot_id: Option<&str>,
) {
    info!("==========================================");
    info!("Bottlerocket EBS snapshot builder");
    info!("==========================================");
    info!(environment = %config.environment, "environment");
    info!(%region, "region");
    info!(stack_name, "cloudformation stack");
    info!(ami = %config.ami.id, "ami");
    info!(instance = %config.instance.instance_type, "instance type");
    info!(data_volume_gib = config.ebs.volume_size_gib, "data volume");
    if let Some(base) = base_snapshot_id {
        info!(%base, "incremental snapshot from base");
    }
    info!(images = config.images.len(), "images to cache");
    for img in &config.images {
        info!("  - {img}");
    }
}
