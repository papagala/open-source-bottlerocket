use std::io::Write;

use open_source_bottlerocket::config::{ConfigError, SnapshotConfig};
use tempfile::NamedTempFile;

fn write_yaml(yaml: &str) -> NamedTempFile {
    let mut f = NamedTempFile::new().expect("tempfile");
    f.write_all(yaml.as_bytes()).expect("write");
    f
}

#[test]
fn parses_minimal_config() {
    let yaml = r"
region: us-east-1
subnets:
  - subnet-aaaaaaaaaaaaaaaaa
ami:
  id: ami-0123456789abcdef0
instance:
  type: t3.medium
  profile: TestProfile
images:
  - public.ecr.aws/foo/bar:1.0
";
    let f = write_yaml(yaml);
    let cfg = SnapshotConfig::load(f.path()).expect("load");
    assert_eq!(cfg.region, "us-east-1");
    assert_eq!(cfg.environment, "default");
    assert_eq!(cfg.primary_subnet(), "subnet-aaaaaaaaaaaaaaaaa");
    assert_eq!(cfg.ami.id, "ami-0123456789abcdef0");
    assert_eq!(cfg.instance.instance_type, "t3.medium");
    assert_eq!(cfg.instance.profile, "TestProfile");
    assert_eq!(cfg.ebs.volume_size_gib, 200);
    assert_eq!(cfg.images.len(), 1);
}

#[test]
fn applies_environment_override() {
    let yaml = r"
region: eu-central-1
environment: prod
subnets:
  - subnet-x
ami:
  id: ami-x
instance:
  type: t3.medium
  profile: TestProfile
ebs:
  volume_size_gib: 400
images:
  - foo:bar
";
    let f = write_yaml(yaml);
    let cfg = SnapshotConfig::load(f.path()).expect("load");
    assert_eq!(cfg.environment, "prod");
    assert_eq!(cfg.ebs.volume_size_gib, 400);
}

#[test]
fn rejects_empty_subnets() {
    let yaml = r"
region: us-east-1
subnets: []
ami:
  id: ami-x
instance:
  type: t3.medium
  profile: TestProfile
images:
  - foo:bar
";
    let f = write_yaml(yaml);
    let err = SnapshotConfig::load(f.path()).unwrap_err();
    match err {
        ConfigError::Invalid(msg) => assert!(msg.contains("subnets"), "got: {msg}"),
        other => panic!("expected Invalid, got {other:?}"),
    }
}

#[test]
fn rejects_empty_images() {
    let yaml = r"
region: us-east-1
subnets:
  - subnet-x
ami:
  id: ami-x
instance:
  type: t3.medium
  profile: TestProfile
images: []
";
    let f = write_yaml(yaml);
    let err = SnapshotConfig::load(f.path()).unwrap_err();
    match err {
        ConfigError::Invalid(msg) => assert!(msg.contains("images"), "got: {msg}"),
        other => panic!("expected Invalid, got {other:?}"),
    }
}

#[test]
fn rejects_unknown_field() {
    // `deny_unknown_fields` catches typos so a misspelt key doesn't silently
    // mean "default value applied".
    let yaml = r"
region: us-east-1
subnets:
  - subnet-x
ami:
  id: ami-x
instance:
  type: t3.medium
  profile: TestProfile
images:
  - foo:bar
extra_unknown_thing: oops
";
    let f = write_yaml(yaml);
    let err = SnapshotConfig::load(f.path()).unwrap_err();
    assert!(matches!(err, ConfigError::Parse(_)), "got {err:?}");
}

#[test]
fn rejects_missing_required_field() {
    // `instance.profile` is required.
    let yaml = r"
region: us-east-1
subnets:
  - subnet-x
ami:
  id: ami-x
instance:
  type: t3.medium
images:
  - foo:bar
";
    let f = write_yaml(yaml);
    let err = SnapshotConfig::load(f.path()).unwrap_err();
    assert!(matches!(err, ConfigError::Parse(_)), "got {err:?}");
}

#[test]
fn surfaces_io_error_for_missing_file() {
    let err = SnapshotConfig::load(std::path::Path::new("/nonexistent/path.yaml")).unwrap_err();
    assert!(matches!(err, ConfigError::Read { .. }), "got {err:?}");
}
