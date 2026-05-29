//! SSM command execution on the Bottlerocket instance.
//!
//! All SSM-side state on Bottlerocket lives behind the admin host-container
//! and `apiclient exec admin sheltie`. The puller composes shell commands and
//! ships them through `send_command` / `get_command_invocation`.

use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use aws_sdk_ssm::types::CommandInvocationStatus;
use aws_sdk_ssm::Client;
use tracing::{debug, warn};

/// Bottlerocket runs containers under containerd in the `k8s.io` namespace and
/// requires going through the admin host-container's `sheltie` shell to reach
/// the underlying root filesystem. This is the canonical incantation.
pub const CTR_CMD: &str =
    "apiclient exec admin sheltie ctr -a /run/containerd/containerd.sock -n k8s.io";

const AGENT_POLL_INTERVAL: Duration = Duration::from_secs(5);
const AGENT_TIMEOUT: Duration = Duration::from_secs(5 * 60);

const COMMAND_POLL_INTERVAL: Duration = Duration::from_secs(10);
const DEFAULT_COMMAND_TIMEOUT: Duration = Duration::from_secs(5 * 60);
const FIRE_AND_FORGET_TIMEOUT: Duration = Duration::from_secs(60);

/// Wait until the SSM agent on `instance_id` reports `Online`.
pub async fn wait_for_agent(client: &Client, instance_id: &str) -> Result<()> {
    let attempts = AGENT_TIMEOUT.as_secs() / AGENT_POLL_INTERVAL.as_secs();
    for _ in 0..attempts {
        let resp = client
            .describe_instance_information()
            .filters(
                aws_sdk_ssm::types::InstanceInformationStringFilter::builder()
                    .key("InstanceIds")
                    .values(instance_id)
                    .build()
                    .context("building SSM filter")?,
            )
            .send()
            .await?;

        let online = resp
            .instance_information_list()
            .iter()
            .any(|info| info.ping_status().map(|p| p.as_str()) == Some("Online"));

        if online {
            return Ok(());
        }
        tokio::time::sleep(AGENT_POLL_INTERVAL).await;
    }
    bail!(
        "SSM agent on {instance_id} did not come online within {:?}",
        AGENT_TIMEOUT
    )
}

/// Send a shell command and wait for it to complete. Returns stdout.
pub async fn run_command(
    client: &Client,
    instance_id: &str,
    command: &str,
    comment: &str,
) -> Result<String> {
    let cmd_id = send(
        client,
        instance_id,
        command,
        comment,
        FIRE_AND_FORGET_TIMEOUT,
    )
    .await?;
    wait_for_command(client, &cmd_id, instance_id, DEFAULT_COMMAND_TIMEOUT).await?;
    get_stdout(client, &cmd_id, instance_id).await
}

/// Send a shell command and return as soon as SSM accepts it. Used for
/// long-running tasks that should outlive the SSM document worker (e.g. image
/// pulls wrapped in `nohup ... &`).
pub async fn send_fire_and_forget(
    client: &Client,
    instance_id: &str,
    command: &str,
    comment: &str,
) -> Result<String> {
    send(
        client,
        instance_id,
        command,
        comment,
        FIRE_AND_FORGET_TIMEOUT,
    )
    .await
}

/// Like `run_command` but returns `Ok("")` instead of an error if the command
/// fails — used for best-effort `ctr images check` polls where transient
/// failures shouldn't abort the whole run.
pub async fn quick_check(
    client: &Client,
    instance_id: &str,
    command: &str,
    comment: &str,
) -> String {
    match run_command(client, instance_id, command, comment).await {
        Ok(out) => out,
        Err(err) => {
            debug!(?err, comment, "quick_check failed");
            String::new()
        }
    }
}

async fn send(
    client: &Client,
    instance_id: &str,
    command: &str,
    comment: &str,
    timeout: Duration,
) -> Result<String> {
    let comment_truncated = comment.chars().take(100).collect::<String>();
    let resp = client
        .send_command()
        .instance_ids(instance_id)
        .document_name("AWS-RunShellScript")
        .comment(comment_truncated)
        .parameters("commands", vec![command.to_string()])
        .timeout_seconds(timeout.as_secs() as i32)
        .send()
        .await
        .with_context(|| format!("send_command failed: {comment}"))?;

    resp.command()
        .and_then(|c| c.command_id())
        .map(|s| s.to_string())
        .ok_or_else(|| anyhow!("send_command returned no CommandId"))
}

async fn wait_for_command(
    client: &Client,
    cmd_id: &str,
    instance_id: &str,
    timeout: Duration,
) -> Result<()> {
    let attempts = timeout.as_secs() / COMMAND_POLL_INTERVAL.as_secs();
    for _ in 0..attempts {
        let resp = client
            .list_command_invocations()
            .command_id(cmd_id)
            .instance_id(instance_id)
            .send()
            .await?;

        let status = resp
            .command_invocations()
            .first()
            .and_then(|i| i.status())
            .cloned();

        match status {
            Some(CommandInvocationStatus::Success) => return Ok(()),
            Some(CommandInvocationStatus::Failed)
            | Some(CommandInvocationStatus::Cancelled)
            | Some(CommandInvocationStatus::TimedOut) => {
                log_command_output(client, cmd_id, instance_id).await;
                bail!("SSM command {cmd_id} terminated with status {status:?}");
            }
            _ => tokio::time::sleep(COMMAND_POLL_INTERVAL).await,
        }
    }
    bail!("SSM command {cmd_id} did not complete within {timeout:?}")
}

async fn get_stdout(client: &Client, cmd_id: &str, instance_id: &str) -> Result<String> {
    let resp = client
        .get_command_invocation()
        .command_id(cmd_id)
        .instance_id(instance_id)
        .send()
        .await
        .with_context(|| format!("get_command_invocation failed for {cmd_id}"))?;

    Ok(resp
        .standard_output_content()
        .unwrap_or_default()
        .trim()
        .to_string())
}

async fn log_command_output(client: &Client, cmd_id: &str, instance_id: &str) {
    let Ok(resp) = client
        .get_command_invocation()
        .command_id(cmd_id)
        .instance_id(instance_id)
        .send()
        .await
    else {
        return;
    };
    let stdout = resp.standard_output_content().unwrap_or_default().trim();
    let stderr = resp.standard_error_content().unwrap_or_default().trim();
    if !stdout.is_empty() {
        warn!(stdout = truncate(stdout, 500), "ssm stdout");
    }
    if !stderr.is_empty() {
        warn!(stderr = truncate(stderr, 500), "ssm stderr");
    }
}

fn truncate(s: &str, n: usize) -> String {
    if s.len() <= n {
        s.to_string()
    } else {
        format!("{}…", &s[..n])
    }
}
