use open_source_bottlerocket::images::puller::{
    build_check_command, build_exists_command, build_pull_command, is_ecr_image,
};

#[test]
fn pull_command_uses_ctr_with_amd64() {
    let cmd = build_pull_command("public.ecr.aws/foo/bar:1.0", "/tmp/pull.log");
    // Backgrounded with nohup so it survives the SSM document worker timeout.
    assert!(cmd.starts_with("nohup sh -c"), "got: {cmd}");
    // Ends with `&` to detach.
    assert!(cmd.trim_end().ends_with('&'), "got: {cmd}");
    // Includes the canonical Bottlerocket ctr invocation.
    assert!(
        cmd.contains(
            "apiclient exec admin sheltie ctr -a /run/containerd/containerd.sock -n k8s.io"
        ),
        "got: {cmd}"
    );
    // Hard-coded amd64 (arm64 support is intentionally out of scope for v1).
    assert!(cmd.contains("--platform amd64"), "got: {cmd}");
    assert!(cmd.contains("public.ecr.aws/foo/bar:1.0"), "got: {cmd}");
    assert!(cmd.contains("/tmp/pull.log"), "got: {cmd}");
}

#[test]
fn check_command_requires_no_incomplete_layers() {
    let cmd = build_check_command("public.ecr.aws/foo/bar:1.0");
    assert!(cmd.contains("ctr"), "got: {cmd}");
    assert!(cmd.contains("images check"), "got: {cmd}");
    // We must require no `incomplete` lines — multi-arch images report
    // `complete` for the index manifest while layers are still downloading.
    assert!(cmd.contains("! grep -q incomplete"), "got: {cmd}");
    assert!(cmd.contains("public.ecr.aws/foo/bar:1.0"), "got: {cmd}");
}

#[test]
fn exists_command_returns_exists_or_missing() {
    let cmd = build_exists_command("public.ecr.aws/foo/bar:1.0");
    assert!(cmd.contains("EXISTS"), "got: {cmd}");
    assert!(cmd.contains("MISSING"), "got: {cmd}");
    assert!(cmd.contains("public.ecr.aws/foo/bar:1.0"), "got: {cmd}");
}

#[test]
fn is_ecr_image_recognises_private_ecr() {
    assert!(is_ecr_image(
        "123456789012.dkr.ecr.us-east-1.amazonaws.com/my/repo:tag"
    ));
    assert!(is_ecr_image(
        "987654321098.dkr.ecr.eu-central-1.amazonaws.com/x"
    ));
}

#[test]
fn is_ecr_image_excludes_public_ecr() {
    // public.ecr.aws is anonymous; it should NOT be classified as private ECR.
    assert!(!is_ecr_image(
        "public.ecr.aws/eks-distro/kubernetes/pause:3.10"
    ));
}

#[test]
fn is_ecr_image_excludes_other_registries() {
    assert!(!is_ecr_image("docker.io/library/nginx:1.27"));
    assert!(!is_ecr_image("ghcr.io/owner/repo:tag"));
    assert!(!is_ecr_image("quay.io/foo/bar:latest"));
    assert!(!is_ecr_image("nvcr.io/nvidia/pytorch:24.10-py3"));
    assert!(!is_ecr_image("nginx:1.27"));
    assert!(!is_ecr_image(""));
}
