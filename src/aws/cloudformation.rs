//! CloudFormation stack lifecycle.

use std::collections::BTreeMap;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use aws_sdk_cloudformation::types::{Capability, Parameter, StackStatus};
use aws_sdk_cloudformation::Client;
use tracing::{info, warn};

const POLL_INTERVAL: Duration = Duration::from_secs(15);
const POLL_MAX_ATTEMPTS: u32 = 60;

/// Deploy a stack from a template body and parameters; wait for completion;
/// return the named stack output.
pub async fn deploy_stack(
    client: &Client,
    stack_name: &str,
    template_body: &str,
    parameters: &BTreeMap<String, String>,
    output_key: &str,
) -> Result<String> {
    let cfn_params: Vec<Parameter> = parameters
        .iter()
        .map(|(k, v)| {
            Parameter::builder()
                .parameter_key(k)
                .parameter_value(v)
                .build()
        })
        .collect();

    info!(stack_name, "creating CloudFormation stack");
    client
        .create_stack()
        .stack_name(stack_name)
        .template_body(template_body)
        .set_parameters(Some(cfn_params))
        .capabilities(Capability::CapabilityNamedIam)
        .send()
        .await
        .with_context(|| format!("failed to create stack {stack_name}"))?;

    wait_for_create_complete(client, stack_name).await?;
    get_output(client, stack_name, output_key).await
}

async fn wait_for_create_complete(client: &Client, stack_name: &str) -> Result<()> {
    for _ in 0..POLL_MAX_ATTEMPTS {
        let resp = client
            .describe_stacks()
            .stack_name(stack_name)
            .send()
            .await
            .with_context(|| format!("describe_stacks failed for {stack_name}"))?;

        let status = resp
            .stacks()
            .first()
            .and_then(|s| s.stack_status.as_ref())
            .cloned();

        match status {
            Some(StackStatus::CreateComplete) => {
                info!(stack_name, "stack created");
                return Ok(());
            }
            Some(s) if is_terminal_failure(&s) => {
                log_failure_events(client, stack_name).await;
                bail!("stack {stack_name} entered terminal failure state: {s:?}");
            }
            _ => {
                tokio::time::sleep(POLL_INTERVAL).await;
            }
        }
    }
    log_failure_events(client, stack_name).await;
    Err(anyhow!(
        "timed out waiting for {stack_name} to reach CREATE_COMPLETE"
    ))
}

fn is_terminal_failure(status: &StackStatus) -> bool {
    matches!(
        status,
        StackStatus::CreateFailed
            | StackStatus::RollbackComplete
            | StackStatus::RollbackFailed
            | StackStatus::DeleteFailed
    )
}

async fn get_output(client: &Client, stack_name: &str, output_key: &str) -> Result<String> {
    let resp = client
        .describe_stacks()
        .stack_name(stack_name)
        .send()
        .await
        .with_context(|| format!("describe_stacks failed for {stack_name}"))?;

    let stack = resp
        .stacks()
        .first()
        .ok_or_else(|| anyhow!("stack {stack_name} not found"))?;

    for output in stack.outputs() {
        if output.output_key() == Some(output_key) {
            return output
                .output_value()
                .map(|v| v.to_string())
                .ok_or_else(|| anyhow!("output {output_key} present but empty"));
        }
    }
    Err(anyhow!(
        "output {output_key} not found on stack {stack_name}"
    ))
}

/// Best-effort stack deletion. Logs events and warnings on failure but never
/// returns an error — used in the cleanup path where the caller has already
/// committed to tearing the stack down.
pub async fn delete_stack(client: &Client, stack_name: &str) {
    info!(stack_name, "deleting CloudFormation stack");
    if let Err(err) = client.delete_stack().stack_name(stack_name).send().await {
        warn!(?err, stack_name, "delete_stack failed");
    }
}

async fn log_failure_events(client: &Client, stack_name: &str) {
    let events = match client
        .describe_stack_events()
        .stack_name(stack_name)
        .send()
        .await
    {
        Ok(r) => r,
        Err(err) => {
            warn!(?err, stack_name, "could not fetch stack events");
            return;
        }
    };

    for event in events.stack_events() {
        let status = event
            .resource_status()
            .map(|s| s.as_str())
            .unwrap_or_default();
        if status.contains("FAILED") {
            warn!(
                resource_type = event.resource_type().unwrap_or(""),
                status,
                reason = event.resource_status_reason().unwrap_or(""),
                "stack event"
            );
        }
    }
}
