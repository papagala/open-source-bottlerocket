//! EC2 instance, volume and snapshot operations.

use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use aws_sdk_ec2::types::{Filter, ResourceType, Tag, TagSpecification};
use aws_sdk_ec2::Client;
use tracing::info;

const SNAPSHOT_POLL_INTERVAL: Duration = Duration::from_secs(10);
const SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(20 * 60);

const INSTANCE_STOP_POLL_INTERVAL: Duration = Duration::from_secs(10);
const INSTANCE_STOP_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// Resolve the VPC ID for a given subnet.
pub async fn get_vpc_from_subnet(client: &Client, subnet_id: &str) -> Result<String> {
    let resp = client
        .describe_subnets()
        .subnet_ids(subnet_id)
        .send()
        .await
        .with_context(|| format!("describe_subnets failed for {subnet_id}"))?;

    resp.subnets()
        .first()
        .and_then(|s| s.vpc_id().map(|v| v.to_string()))
        .ok_or_else(|| anyhow!("subnet {subnet_id} not found or has no VPC"))
}

/// Stop an instance and wait until it reaches the `stopped` state.
pub async fn stop_instance(client: &Client, instance_id: &str) -> Result<()> {
    info!(instance_id, "stopping instance");
    client
        .stop_instances()
        .instance_ids(instance_id)
        .send()
        .await
        .with_context(|| format!("stop_instances failed for {instance_id}"))?;

    let attempts = INSTANCE_STOP_TIMEOUT.as_secs() / INSTANCE_STOP_POLL_INTERVAL.as_secs();
    for _ in 0..attempts {
        let resp = client
            .describe_instances()
            .instance_ids(instance_id)
            .send()
            .await?;
        let state = resp
            .reservations()
            .first()
            .and_then(|r| r.instances().first())
            .and_then(|i| i.state())
            .and_then(|s| s.name())
            .map(|n| n.as_str().to_string());

        if matches!(state.as_deref(), Some("stopped")) {
            return Ok(());
        }
        tokio::time::sleep(INSTANCE_STOP_POLL_INTERVAL).await;
    }
    bail!("timed out waiting for {instance_id} to stop")
}

/// Look up the EBS volume ID attached at a given device name (e.g. `/dev/xvdb`).
pub async fn get_data_volume_id(
    client: &Client,
    instance_id: &str,
    device_name: &str,
) -> Result<String> {
    let resp = client
        .describe_instances()
        .instance_ids(instance_id)
        .send()
        .await?;

    let instance = resp
        .reservations()
        .first()
        .and_then(|r| r.instances().first())
        .ok_or_else(|| anyhow!("instance {instance_id} not found"))?;

    for mapping in instance.block_device_mappings() {
        if mapping.device_name() == Some(device_name) {
            if let Some(ebs) = mapping.ebs() {
                if let Some(vol_id) = ebs.volume_id() {
                    return Ok(vol_id.to_string());
                }
            }
        }
    }
    Err(anyhow!("device {device_name} not found on {instance_id}"))
}

/// Create a snapshot from a volume, tagged with the standard set so users can
/// find it later.
pub async fn create_snapshot(
    client: &Client,
    volume_id: &str,
    environment: &str,
) -> Result<String> {
    let now = chrono::Utc::now();
    let date_str = now.format("%Y%m%d").to_string();
    let timestamp = now.format("%Y-%m-%dT%H:%M:%SZ").to_string();
    let name = format!("bottlerocket-{environment}-{date_str}");

    let tags = TagSpecification::builder()
        .resource_type(ResourceType::Snapshot)
        .tags(Tag::builder().key("Name").value(name).build())
        .tags(Tag::builder().key("Environment").value(environment).build())
        .tags(
            Tag::builder()
                .key("SnapshotType")
                .value("bottlerocket")
                .build(),
        )
        .tags(Tag::builder().key("CreatedAt").value(timestamp).build())
        .tags(
            Tag::builder()
                .key("ManagedBy")
                .value("open-source-bottlerocket")
                .build(),
        )
        .build();

    let resp = client
        .create_snapshot()
        .volume_id(volume_id)
        .description(format!(
            "Bottlerocket data volume snapshot for {environment}"
        ))
        .tag_specifications(tags)
        .send()
        .await
        .with_context(|| format!("create_snapshot failed for {volume_id}"))?;

    resp.snapshot_id()
        .map(|s| s.to_string())
        .ok_or_else(|| anyhow!("create_snapshot returned no snapshot_id"))
}

/// Poll until the snapshot reaches `completed` or fails.
pub async fn wait_for_snapshot(client: &Client, snapshot_id: &str) -> Result<()> {
    let attempts = SNAPSHOT_TIMEOUT.as_secs() / SNAPSHOT_POLL_INTERVAL.as_secs();
    for _ in 0..attempts {
        let resp = client
            .describe_snapshots()
            .snapshot_ids(snapshot_id)
            .send()
            .await?;
        let state = resp
            .snapshots()
            .first()
            .and_then(|s| s.state())
            .map(|s| s.as_str().to_string());

        match state.as_deref() {
            Some("completed") => return Ok(()),
            Some("error") => bail!("snapshot {snapshot_id} entered error state"),
            _ => tokio::time::sleep(SNAPSHOT_POLL_INTERVAL).await,
        }
    }
    bail!(
        "snapshot {snapshot_id} did not complete within {:?}",
        SNAPSHOT_TIMEOUT
    )
}

/// Tag every volume attached to the instance, so leftover volumes are easy to
/// spot if cleanup ever leaks resources.
pub async fn tag_attached_volumes(
    client: &Client,
    instance_id: &str,
    unique_suffix: &str,
) -> Result<()> {
    let filter = Filter::builder()
        .name("attachment.instance-id")
        .values(instance_id)
        .build();

    let resp = client
        .describe_volumes()
        .filters(filter)
        .send()
        .await
        .with_context(|| format!("describe_volumes failed for {instance_id}"))?;

    for volume in resp.volumes() {
        let Some(vol_id) = volume.volume_id() else {
            continue;
        };
        client
            .create_tags()
            .resources(vol_id)
            .tags(
                Tag::builder()
                    .key("Name")
                    .value(format!("Bottlerocket-Snapshot-Volume-{unique_suffix}"))
                    .build(),
            )
            .tags(
                Tag::builder()
                    .key("purpose")
                    .value("Short-lived EBS volume for Bottlerocket snapshot")
                    .build(),
            )
            .send()
            .await
            .with_context(|| format!("create_tags failed for {vol_id}"))?;
    }
    Ok(())
}
