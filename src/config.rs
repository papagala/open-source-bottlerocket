//! YAML config schema.

use std::fs;
use std::path::Path;

use serde::Deserialize;

/// Top-level config loaded from `--config`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SnapshotConfig {
    /// AWS region. Overridden by `--region`.
    pub region: String,

    /// Tag/name for this snapshot lineage (also used in resource names).
    /// Optional in YAML; defaults to `default` so a minimal config works.
    #[serde(default = "default_environment")]
    pub environment: String,

    /// Subnet for the temporary snapshot-builder instance. The first entry is used.
    pub subnets: Vec<String>,

    /// Bottlerocket AMI to launch.
    pub ami: AmiConfig,

    /// EC2 instance shape and IAM profile.
    pub instance: InstanceConfig,

    /// EBS data volume size (defaults applied if omitted).
    #[serde(default)]
    pub ebs: EbsConfig,

    /// Container images to pre-cache into the snapshot.
    pub images: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AmiConfig {
    pub id: String,
    #[serde(default)]
    pub description: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InstanceConfig {
    /// EC2 instance type (e.g. `t3.medium`).
    #[serde(rename = "type")]
    pub instance_type: String,
    /// IAM instance profile name. Must allow `AmazonSSMManagedInstanceCore`.
    pub profile: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EbsConfig {
    #[serde(default = "default_volume_size_gib")]
    pub volume_size_gib: u32,
}

impl Default for EbsConfig {
    fn default() -> Self {
        Self {
            volume_size_gib: default_volume_size_gib(),
        }
    }
}

fn default_environment() -> String {
    "default".to_string()
}

fn default_volume_size_gib() -> u32 {
    200
}

impl SnapshotConfig {
    /// Read and parse a YAML config file.
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let contents = fs::read_to_string(path).map_err(|source| ConfigError::Read {
            path: path.to_path_buf(),
            source,
        })?;
        let config: SnapshotConfig = serde_yaml::from_str(&contents)?;
        config.validate()?;
        Ok(config)
    }

    fn validate(&self) -> Result<(), ConfigError> {
        if self.subnets.is_empty() {
            return Err(ConfigError::Invalid(
                "`subnets` must contain at least one subnet ID".into(),
            ));
        }
        if self.images.is_empty() {
            return Err(ConfigError::Invalid(
                "`images` must contain at least one image".into(),
            ));
        }
        if self.ami.id.trim().is_empty() {
            return Err(ConfigError::Invalid("`ami.id` is required".into()));
        }
        if self.instance.profile.trim().is_empty() {
            return Err(ConfigError::Invalid(
                "`instance.profile` is required".into(),
            ));
        }
        Ok(())
    }

    /// First subnet in the list — used to launch the snapshot builder.
    pub fn primary_subnet(&self) -> &str {
        &self.subnets[0]
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("could not read config at {path}: {source}")]
    Read {
        path: std::path::PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("could not parse YAML config: {0}")]
    Parse(#[from] serde_yaml::Error),
    #[error("invalid config: {0}")]
    Invalid(String),
}
