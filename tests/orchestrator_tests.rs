//! Integration tests that drive the orchestrator with mocked AWS SDK clients.
//!
//! Uses `aws-smithy-mocks` to intercept SDK calls — no network, no creds.
//! Time is paused so the polling loops in `wait_for_*` don't actually wait.

use std::time::Duration;

use aws_sdk_cloudformation::operation::create_stack::CreateStackOutput;
use aws_sdk_cloudformation::operation::delete_stack::DeleteStackOutput;
use aws_sdk_cloudformation::operation::describe_stack_events::DescribeStackEventsOutput;
use aws_sdk_cloudformation::operation::describe_stacks::DescribeStacksOutput;
use aws_sdk_cloudformation::types::error::AlreadyExistsException;
use aws_sdk_cloudformation::types::{Output as CfnOutput, Stack, StackStatus};
use aws_sdk_cloudformation::Client as CfnClient;

use aws_sdk_ec2::operation::create_snapshot::CreateSnapshotOutput;
use aws_sdk_ec2::operation::create_tags::CreateTagsOutput;
use aws_sdk_ec2::operation::describe_instances::DescribeInstancesOutput;
use aws_sdk_ec2::operation::describe_snapshots::DescribeSnapshotsOutput;
use aws_sdk_ec2::operation::describe_subnets::DescribeSubnetsOutput;
use aws_sdk_ec2::operation::describe_volumes::DescribeVolumesOutput;
use aws_sdk_ec2::operation::stop_instances::StopInstancesOutput;
use aws_sdk_ec2::types::{
    EbsInstanceBlockDevice, Instance, InstanceBlockDeviceMapping, InstanceState, Reservation,
    Snapshot, SnapshotState, Subnet, Volume,
};
use aws_sdk_ec2::Client as Ec2Client;

use aws_sdk_ssm::operation::describe_instance_information::DescribeInstanceInformationOutput;
use aws_sdk_ssm::operation::get_command_invocation::GetCommandInvocationOutput;
use aws_sdk_ssm::operation::list_command_invocations::ListCommandInvocationsOutput;
use aws_sdk_ssm::operation::send_command::SendCommandOutput;
use aws_sdk_ssm::types::{
    Command, CommandInvocation, CommandInvocationStatus, InstanceInformation, PingStatus,
};
use aws_sdk_ssm::Client as SsmClient;

use aws_smithy_mocks::{mock, mock_client, Rule, RuleMode};
use aws_smithy_runtime_api::client::orchestrator::HttpResponse;
use aws_smithy_types::body::SdkBody;
use aws_smithy_types::date_time::DateTime;

use open_source_bottlerocket::config::{AmiConfig, EbsConfig, InstanceConfig, SnapshotConfig};
use open_source_bottlerocket::run_with_clients;

const INSTANCE_ID: &str = "i-0123456789abcdef0";
const VPC_ID: &str = "vpc-0123456789abcdef0";
const SUBNET_ID: &str = "subnet-0123456789abcdef0";
const DATA_VOLUME_ID: &str = "vol-0123456789abcdef0";
const SNAPSHOT_ID: &str = "snap-0123456789abcdef0";

fn test_config() -> SnapshotConfig {
    SnapshotConfig {
        region: "us-east-1".into(),
        environment: "test".into(),
        subnets: vec![SUBNET_ID.into()],
        ami: AmiConfig {
            id: "ami-test".into(),
            description: "test".into(),
        },
        instance: InstanceConfig {
            instance_type: "t3.medium".into(),
            profile: "TestProfile".into(),
        },
        ebs: EbsConfig {
            volume_size_gib: 200,
        },
        images: vec!["public.ecr.aws/foo/bar:1.0".into()],
    }
}

// ----- CloudFormation rules ------------------------------------------------

fn cfn_create_stack_ok() -> Rule {
    mock!(CfnClient::create_stack).then_output(|| CreateStackOutput::builder().build())
}

fn cfn_create_stack_fails() -> Rule {
    // Returning an error — we use `AlreadyExistsException` because it's a
    // concrete modeled error and the body is rejected by `create_stack` so the
    // SDK surfaces it as a service error, exercising the cleanup path.
    mock!(CfnClient::create_stack).then_error(|| {
        aws_sdk_cloudformation::operation::create_stack::CreateStackError::AlreadyExistsException(
            AlreadyExistsException::builder()
                .message("already exists")
                .build(),
        )
    })
}

fn cfn_describe_stacks_complete() -> Rule {
    mock!(CfnClient::describe_stacks).then_output(|| {
        let stack = Stack::builder()
            .stack_name("any")
            .stack_status(StackStatus::CreateComplete)
            .creation_time(DateTime::from_secs(0))
            .outputs(
                CfnOutput::builder()
                    .output_key("InstanceId")
                    .output_value(INSTANCE_ID)
                    .build(),
            )
            .build();
        DescribeStacksOutput::builder().stacks(stack).build()
    })
}

fn cfn_describe_stack_events_empty() -> Rule {
    mock!(CfnClient::describe_stack_events)
        .then_output(|| DescribeStackEventsOutput::builder().build())
}

fn cfn_delete_stack_ok() -> Rule {
    mock!(CfnClient::delete_stack).then_output(|| DeleteStackOutput::builder().build())
}

// ----- EC2 rules -----------------------------------------------------------

fn ec2_describe_subnets_ok() -> Rule {
    mock!(Ec2Client::describe_subnets).then_output(|| {
        DescribeSubnetsOutput::builder()
            .subnets(Subnet::builder().vpc_id(VPC_ID).build())
            .build()
    })
}

fn ec2_describe_volumes_ok() -> Rule {
    mock!(Ec2Client::describe_volumes).then_output(|| {
        DescribeVolumesOutput::builder()
            .volumes(Volume::builder().volume_id(DATA_VOLUME_ID).build())
            .build()
    })
}

fn ec2_create_tags_ok() -> Rule {
    mock!(Ec2Client::create_tags).then_output(|| CreateTagsOutput::builder().build())
}

fn ec2_stop_instances_ok() -> Rule {
    mock!(Ec2Client::stop_instances).then_output(|| StopInstancesOutput::builder().build())
}

fn ec2_describe_instances_stopped_with_data_volume() -> Rule {
    // Returns an instance that is already `stopped` AND advertises a data
    // volume at /dev/xvdb. Both `stop_instance`'s polling loop and
    // `get_data_volume_id` are satisfied by the same response shape.
    mock!(Ec2Client::describe_instances).then_output(|| {
        let mapping = InstanceBlockDeviceMapping::builder()
            .device_name("/dev/xvdb")
            .ebs(
                EbsInstanceBlockDevice::builder()
                    .volume_id(DATA_VOLUME_ID)
                    .build(),
            )
            .build();
        let instance = Instance::builder()
            .instance_id(INSTANCE_ID)
            .state(
                InstanceState::builder()
                    .name(aws_sdk_ec2::types::InstanceStateName::Stopped)
                    .build(),
            )
            .block_device_mappings(mapping)
            .build();
        DescribeInstancesOutput::builder()
            .reservations(Reservation::builder().instances(instance).build())
            .build()
    })
}

fn ec2_create_snapshot_ok() -> Rule {
    mock!(Ec2Client::create_snapshot).then_output(|| {
        CreateSnapshotOutput::builder()
            .snapshot_id(SNAPSHOT_ID)
            .build()
    })
}

fn ec2_describe_snapshots_completed() -> Rule {
    mock!(Ec2Client::describe_snapshots).then_output(|| {
        DescribeSnapshotsOutput::builder()
            .snapshots(
                Snapshot::builder()
                    .snapshot_id(SNAPSHOT_ID)
                    .state(SnapshotState::Completed)
                    .build(),
            )
            .build()
    })
}

// ----- SSM rules -----------------------------------------------------------

fn ssm_describe_instance_info_online() -> Rule {
    mock!(SsmClient::describe_instance_information).then_output(|| {
        DescribeInstanceInformationOutput::builder()
            .instance_information_list(
                InstanceInformation::builder()
                    .instance_id(INSTANCE_ID)
                    .ping_status(PingStatus::Online)
                    .build(),
            )
            .build()
    })
}

fn ssm_send_command_ok() -> Rule {
    mock!(SsmClient::send_command).then_output(|| {
        SendCommandOutput::builder()
            .command(Command::builder().command_id("cmd-1").build())
            .build()
    })
}

fn ssm_list_command_invocations_success() -> Rule {
    mock!(SsmClient::list_command_invocations).then_output(|| {
        ListCommandInvocationsOutput::builder()
            .command_invocations(
                CommandInvocation::builder()
                    .command_id("cmd-1")
                    .status(CommandInvocationStatus::Success)
                    .build(),
            )
            .build()
    })
}

fn ssm_get_command_invocation_returns_one() -> Rule {
    // The poll command (`build_check_command`) emits "1" when the image is
    // fully present. Returning "1" for every get_command_invocation call lets
    // the very first poll cycle succeed.
    mock!(SsmClient::get_command_invocation).then_output(|| {
        GetCommandInvocationOutput::builder()
            .standard_output_content("1")
            .build()
    })
}

// ----- Tests ---------------------------------------------------------------

#[tokio::test(start_paused = true)]
async fn happy_path_returns_snapshot_id_and_deletes_stack() {
    let cfn_create = cfn_create_stack_ok();
    let cfn_describe = cfn_describe_stacks_complete();
    let cfn_delete = cfn_delete_stack_ok();

    let ec2_subnets = ec2_describe_subnets_ok();
    let ec2_volumes = ec2_describe_volumes_ok();
    let ec2_tags = ec2_create_tags_ok();
    let ec2_stop = ec2_stop_instances_ok();
    let ec2_instances = ec2_describe_instances_stopped_with_data_volume();
    let ec2_create_snap = ec2_create_snapshot_ok();
    let ec2_describe_snap = ec2_describe_snapshots_completed();

    let ssm_info = ssm_describe_instance_info_online();
    let ssm_send = ssm_send_command_ok();
    let ssm_list = ssm_list_command_invocations_success();
    let ssm_get = ssm_get_command_invocation_returns_one();

    let cfn = mock_client!(
        aws_sdk_cloudformation,
        RuleMode::MatchAny,
        &[&cfn_create, &cfn_describe, &cfn_delete]
    );
    let ec2 = mock_client!(
        aws_sdk_ec2,
        RuleMode::MatchAny,
        &[
            &ec2_subnets,
            &ec2_volumes,
            &ec2_tags,
            &ec2_stop,
            &ec2_instances,
            &ec2_create_snap,
            &ec2_describe_snap,
        ]
    );
    let ssm = mock_client!(
        aws_sdk_ssm,
        RuleMode::MatchAny,
        &[&ssm_info, &ssm_send, &ssm_list, &ssm_get]
    );

    let config = test_config();
    let result = run_with_clients(&cfn, &ec2, &ssm, &config, "us-east-1", None)
        .await
        .expect("run succeeds");

    assert_eq!(result.snapshot_id, SNAPSHOT_ID);
    assert_eq!(result.region, "us-east-1");
    assert_eq!(result.environment, "test");

    assert!(cfn_create.num_calls() >= 1, "create_stack should be called");
    assert!(
        cfn_delete.num_calls() >= 1,
        "delete_stack must run as cleanup"
    );
    assert!(ec2_create_snap.num_calls() >= 1);
}

#[tokio::test(start_paused = true)]
async fn deploy_failure_still_deletes_the_stack() {
    let cfn_create = cfn_create_stack_fails();
    let cfn_events = cfn_describe_stack_events_empty();
    let cfn_delete = cfn_delete_stack_ok();
    let ec2_subnets = ec2_describe_subnets_ok();

    let cfn = mock_client!(
        aws_sdk_cloudformation,
        RuleMode::MatchAny,
        &[&cfn_create, &cfn_events, &cfn_delete]
    );
    let ec2 = mock_client!(aws_sdk_ec2, RuleMode::MatchAny, &[&ec2_subnets]);
    // No SSM rules needed — we never reach SSM if deploy fails.
    let ssm: SsmClient = mock_client!(aws_sdk_ssm, RuleMode::MatchAny, &[] as &[&Rule]);

    let config = test_config();
    let err = run_with_clients(&cfn, &ec2, &ssm, &config, "us-east-1", None)
        .await
        .expect_err("deploy must fail");

    let _ = err; // we only care that an error came back
    assert!(
        cfn_delete.num_calls() >= 1,
        "delete_stack must run on the failure path so we don't leak the stack"
    );
}

// Unused import guard: keep the imports list honest in case the SDK changes
// types behind us.
#[allow(dead_code)]
fn _ensure_imports_compile(_: HttpResponse, _: SdkBody, _: Duration) {}
