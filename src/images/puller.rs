//! Pull container images via SSM into the Bottlerocket data volume.
//!
//! Each pull is wrapped in `nohup ... &` so the long-running download survives
//! the SSM document worker timeout. The puller then polls
//! `ctr images check` until the image is fully present.
//!
//! v1 supports anonymous pulls only — public images (Docker Hub,
//! `public.ecr.aws/*`, `quay.io`, etc.). Private registry credentials are an
//! intentional follow-up; the single hook is [`build_pull_command`].

use std::time::Duration;

use anyhow::{bail, Result};
use aws_sdk_ssm::Client as SsmClient;
use tracing::{info, warn};

use crate::aws::ssm::{self, CTR_CMD};

/// Time between `ctr images check` polls.
const POLL_INTERVAL: Duration = Duration::from_secs(30);
/// Maximum total wait for a single image.
const PULL_TIMEOUT: Duration = Duration::from_secs(60 * 60);
/// After this many polls, an absent image is treated as a dead pull.
const EARLY_FAIL_POLLS: u32 = 4;

const COMMENT_MAX: usize = 80;

/// Build the shell command sent to the instance to pull an image.
///
/// Returns a backgrounded subshell wrapped in `nohup` writing to a per-image
/// log file, so that:
///   - the SSM document-worker timeout (~30 s) doesn't kill the pull,
///   - failures can be inspected via `cat /tmp/pull_*.log`.
pub fn build_pull_command(image: &str, log_path: &str) -> String {
    format!("nohup sh -c '( {CTR_CMD} images pull --platform amd64 {image} ) > {log_path} 2>&1' >/dev/null 2>&1 &")
}

/// Build the `ctr images check` poll command.
///
/// Multi-arch images produce multiple lines per ref: the index manifest goes
/// `complete` quickly while layers are still downloading. We require the image
/// to appear AND have zero `incomplete` lines.
pub fn build_check_command(image: &str) -> String {
    format!(
        "{CTR_CMD} images check | grep -F '{image}' > /tmp/img_check_result \
         && [ -s /tmp/img_check_result ] \
         && ! grep -q incomplete /tmp/img_check_result \
         && echo 1 || echo 0"
    )
}

/// Build the existence check used by the early-fail path.
pub fn build_exists_command(image: &str) -> String {
    format!(
        "{CTR_CMD} images ls -q | grep -cF '{image}' \
         | awk '{{if ($1 > 0) print \"EXISTS\"; else print \"MISSING\"}}'"
    )
}

/// True for `<acct>.dkr.ecr.<region>.amazonaws.com/...` references.
/// Public ECR (`public.ecr.aws/...`) is anonymous and returns `false`.
pub fn is_ecr_image(image: &str) -> bool {
    let mut parts = image.splitn(2, '/');
    let host = match parts.next() {
        Some(h) => h,
        None => return false,
    };
    let segments: Vec<&str> = host.split('.').collect();
    segments.len() >= 6
        && segments
            .first()
            .is_some_and(|s| !s.is_empty() && s.chars().all(|c| c.is_ascii_digit()))
        && segments.get(1) == Some(&"dkr")
        && segments.get(2) == Some(&"ecr")
        && segments.last() == Some(&"com")
        && segments.get(segments.len().saturating_sub(2)) == Some(&"amazonaws")
}

/// Stop kubelet on the instance so it releases its containerd lock.
pub async fn stop_kubelet(client: &SsmClient, instance_id: &str) -> Result<()> {
    info!("stopping kubelet on the snapshot builder");
    ssm::run_command(
        client,
        instance_id,
        "apiclient exec admin sheltie systemctl stop kubelet",
        "Stop kubelet",
    )
    .await
    .map(|_| ())
}

/// List images already in the cache, used in incremental mode to skip re-pulls.
pub async fn list_cached_images(client: &SsmClient, instance_id: &str) -> Vec<String> {
    let cmd = format!("{CTR_CMD} images check | grep -w complete | awk '{{print $1}}'");
    let out = ssm::quick_check(client, instance_id, &cmd, "list cached images").await;
    out.lines()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

/// Pull every image in `images` that isn't already cached. Returns the list of
/// images that failed so the caller can decide whether to abort.
pub async fn pull_all(
    client: &SsmClient,
    instance_id: &str,
    images: &[String],
    cached: &[String],
) -> Result<PullSummary> {
    let mut summary = PullSummary::default();

    for (idx, image) in images.iter().enumerate() {
        if cached.iter().any(|c| c.contains(image)) {
            info!(image, "image already cached — skipping");
            summary.skipped += 1;
            continue;
        }

        let log_path = format!("/tmp/pull_{}.log", idx);
        info!(image, "pulling image");
        if pull_one(client, instance_id, image, &log_path).await? {
            summary.pulled += 1;
        } else {
            warn!(image, "image pull failed");
            summary.failed.push(image.clone());
        }
    }

    Ok(summary)
}

async fn pull_one(
    client: &SsmClient,
    instance_id: &str,
    image: &str,
    log_path: &str,
) -> Result<bool> {
    let pull_cmd = build_pull_command(image, log_path);
    let comment = format!("Pull {}", truncate(image, COMMENT_MAX));

    if let Err(err) = ssm::send_fire_and_forget(client, instance_id, &pull_cmd, &comment).await {
        warn!(?err, image, "could not launch background pull");
        return Ok(false);
    }

    Ok(poll_until_complete(client, instance_id, image, log_path).await)
}

async fn poll_until_complete(
    client: &SsmClient,
    instance_id: &str,
    image: &str,
    log_path: &str,
) -> bool {
    let check_cmd = build_check_command(image);
    let exists_cmd = build_exists_command(image);
    let comment_check = format!("Check {}", truncate(image, COMMENT_MAX));
    let comment_exists = format!("Exists {}", truncate(image, COMMENT_MAX));

    let attempts = (PULL_TIMEOUT.as_secs() / POLL_INTERVAL.as_secs()) as u32;

    for poll in 1..=attempts {
        tokio::time::sleep(POLL_INTERVAL).await;

        let result = ssm::quick_check(client, instance_id, &check_cmd, &comment_check).await;
        if result.trim() == "1" {
            info!(image, "image pull complete");
            return true;
        }

        if poll >= EARLY_FAIL_POLLS {
            let exists = ssm::quick_check(client, instance_id, &exists_cmd, &comment_exists).await;
            if exists.contains("MISSING") {
                surface_dead_pull(client, instance_id, image, log_path).await;
                return false;
            }
        }
    }
    warn!(image, "image pull timed out");
    false
}

async fn surface_dead_pull(client: &SsmClient, instance_id: &str, image: &str, log_path: &str) {
    let cmd = format!("cat {log_path} 2>&1 | tail -20");
    let log = ssm::quick_check(client, instance_id, &cmd, "read pull log").await;
    if log.is_empty() {
        warn!(image, "background pull died with empty log");
    } else {
        warn!(image, log = %log, "background pull died");
    }
}

/// Result of a `pull_all` invocation.
#[derive(Debug, Default)]
pub struct PullSummary {
    pub pulled: usize,
    pub skipped: usize,
    pub failed: Vec<String>,
}

impl PullSummary {
    pub fn into_result(self) -> Result<Self> {
        if !self.failed.is_empty() {
            bail!(
                "{} image(s) failed to pull: {:?}",
                self.failed.len(),
                self.failed
            );
        }
        Ok(self)
    }
}

fn truncate(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        s.chars().take(n).collect()
    }
}
