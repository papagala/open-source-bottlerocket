# open-source-bottlerocket

Pre-bake container images into a Bottlerocket data-volume EBS snapshot, in Rust.

EKS pods that pull a multi-gigabyte image at start-up can sit in `ContainerCreating` for a minute or more on every cold node. [AWS published a pattern](https://aws.amazon.com/blogs/containers/reduce-container-startup-time-on-amazon-eks-with-bottlerocket-data-volume/) that fixes this by pre-pulling the images on a temporary Bottlerocket instance, snapshotting `/dev/xvdb`, and pointing every Karpenter-launched node at that snapshot. New nodes come up with the images already on disk and pods start in seconds.

This repo automates the snapshot side of that pattern. It reads a YAML config, deploys a one-shot CloudFormation stack, drives the instance over SSM to pull every image, snapshots the data volume, tears the stack down, and prints the new snapshot ID.

```
$ open-source-bottlerocket --config examples/config.yaml
snap-0fa1b2c3d4e5f6789
```

That ID is then plugged into a Karpenter `EC2NodeClass` (see `examples/ec2nodeclass.yaml`).

## What it does, end to end

1. Parse the YAML config.
2. Resolve the VPC for the configured subnet.
3. Deploy the CloudFormation stack at `cloudformation/snapshot_instance.yaml`. The stack provisions an egress security group and a single Bottlerocket EC2 instance with two `gp3` volumes (`/dev/xvda` for the OS, `/dev/xvdb` for the image cache).
4. Wait for the SSM agent to come online.
5. Stop kubelet on the instance, then for every image in the config:
   - Send a backgrounded `apiclient exec admin sheltie ctr ... images pull --platform amd64 <image>` over SSM.
   - Poll `ctr images check` until the image is fully present.
6. Stop the instance.
7. Snapshot `/dev/xvdb` and tag the resulting snapshot.
8. Wait for the snapshot to reach `completed`.
9. Delete the CloudFormation stack.
10. Print the snapshot ID on stdout.

Logs go to **stderr**; the snapshot ID is the only thing on stdout, so you can capture it cleanly:

```
SNAPSHOT_ID=$(open-source-bottlerocket --config examples/config.yaml)
```

## Build & install

Requires Rust **1.91+**.

```
cargo build --release
./target/release/open-source-bottlerocket --help
```

To install the binary into your `~/.cargo/bin`:

```
cargo install --path .
```

## Prerequisites in your AWS account

- A subnet with outbound internet access (NAT gateway or public subnet) so the snapshot builder can reach the registries you list.
- An IAM instance profile attached to the snapshot builder. The Bottlerocket admin host-container connects to SSM, so the profile needs at least `AmazonSSMManagedInstanceCore`. Add `AmazonEC2ContainerRegistryReadOnly` if you ever want to extend this tool to pull from your private ECR (out of scope for v1 — see "Limitations").
- The IAM principal that runs the binary needs permission to: `cloudformation:CreateStack` / `DescribeStacks` / `DescribeStackEvents` / `DeleteStack`, `ec2:RunInstances` / `Describe*` / `CreateTags` / `CreateSnapshot` / `StopInstances`, and `ssm:SendCommand` / `ListCommandInvocations` / `GetCommandInvocation` / `DescribeInstanceInformation`.

## Configuration

Copy `examples/config.yaml` and edit it. Every key is documented inline. Required fields:

| Key | Purpose |
| --- | --- |
| `region` | AWS region. CLI `--region` overrides. |
| `environment` | Tag value applied to the snapshot (`Environment=<value>`). Defaults to `default`. |
| `subnets[0]` | Subnet for the snapshot builder. |
| `ami.id` | Bottlerocket AMI ID — look up under `/aws/service/bottlerocket/aws-k8s-<ver>/x86_64/latest/image_id`. |
| `instance.type` | EC2 instance type. `t3.medium` is plenty for an image-pull workload. |
| `instance.profile` | IAM instance profile name. |
| `ebs.volume_size_gib` | Size of `/dev/xvdb` (and the snapshot). Defaults to `200`. |
| `images` | List of image references to pre-cache. |

## Usage

```
open-source-bottlerocket --config examples/config.yaml
```

Optional flags:

```
--region <REGION>                Override the region in the config.
--base-snapshot-id <SNAP-ID>     Use an existing snapshot as the base for /dev/xvdb.
                                 Lets the builder skip layers that are already cached
                                 from a previous run.
```

The same flags can be set as environment variables (`SNAPSHOT_CONFIG`, `SNAPSHOT_REGION`, `SNAPSHOT_BASE_SNAPSHOT_ID`).

A typical first run takes ~5 minutes for a small handful of small images. Larger images (multi-GB ML model containers) can stretch it to 15–30 minutes — the binary will keep polling.

## Consuming the snapshot

See `examples/ec2nodeclass.yaml`. Substitute the snapshot ID printed by the tool:

```yaml
blockDeviceMappings:
  - deviceName: /dev/xvdb
    ebs:
      snapshotID: snap-0fa1b2c3d4e5f6789      # <-- here
```

Apply it on a Karpenter-equipped cluster:

```
kubectl apply -f examples/ec2nodeclass.yaml
```

When Karpenter launches a node from this NodeClass, `/dev/xvdb` will be restored from the snapshot. Bottlerocket mounts that volume as the containerd image store, so any pod scheduled on the node finds its images already on disk and skips the pull entirely (provided the deployment uses `imagePullPolicy: IfNotPresent`, which is the default).

## Tags applied to the snapshot

| Tag key | Value |
| --- | --- |
| `Name` | `bottlerocket-<environment>-<YYYYMMDD>` |
| `Environment` | The `environment` value from the config. |
| `SnapshotType` | `bottlerocket` |
| `CreatedAt` | ISO 8601 UTC. |
| `ManagedBy` | `open-source-bottlerocket` |

## Tests

```
cargo test
```

Unit tests cover config parsing and the SSM command builders. Integration tests use [`aws-smithy-mocks`](https://docs.rs/aws-smithy-mocks) to drive the orchestrator end-to-end against canned AWS responses — no network or credentials required.

## Limitations (v1)

- **Anonymous pulls only.** Public registries work (Docker Hub, `public.ecr.aws/*`, `quay.io`, `gcr.io/...`). Private ECR, GHCR, NGC, etc. are not yet supported. The single hook is `images::puller::build_pull_command`.
- **`amd64` only.** The pull command hard-codes `--platform amd64`. arm64 is one line away.
- **One snapshot per run.** The binary builds one snapshot from one AMI; loop it if you need both CPU and GPU lineages.
- **No Fast Snapshot Restore lifecycle.** Enabling FSR on the resulting snapshot is one extra `aws ec2 enable-fast-snapshot-restores` call you can run yourself.
- **Cleanup on Ctrl-C is best-effort.** If the binary is interrupted mid-deploy, the CloudFormation stack may need to be torn down manually (`aws cloudformation delete-stack --stack-name bottlerocket-snapshot-<env>-<suffix>`).

## License

Apache-2.0. See [LICENSE](LICENSE).
