use prost::Message;
use prost_types::FileDescriptorSet;
use std::collections::HashMap;

#[derive(Clone, PartialEq, Message)]
struct LegacyStartReceiveRequest {
    #[prost(message, optional, tag = "1")]
    operation: Option<gmv_protocol::common::v1::OperationRef>,
    #[prost(string, tag = "2")]
    stream_id: String,
    #[prost(string, tag = "3")]
    route_id: String,
    #[prost(string, tag = "4")]
    lease_id: String,
    #[prost(message, optional, tag = "5")]
    expected_stream: Option<gmv_protocol::common::v1::NodeIdentity>,
    #[prost(message, repeated, tag = "6")]
    preferred_endpoints: Vec<gmv_protocol::common::v1::Endpoint>,
}

#[test]
fn model_actual_assignment_marker_roundtrips() {
    use gmv_protocol::gmv_center_agent::v1::ModelActualObservation;

    let descriptor = descriptor();
    let center = descriptor_file(&descriptor, "gmv.center_agent.v1");
    let message = descriptor_message(center, "ModelActualObservation");
    assert_eq!(
        descriptor_field_number(message, "completed_model_assignment_id"),
        Some(9)
    );

    let mut observation = ModelActualObservation {
        component_id: "avai-1".into(),
        contract_version: 1,
        probe_state: 1,
        collection_started_at_epoch_ms: 1,
        collection_completed_at_epoch_ms: 2,
        list_observed_at_epoch_ms: 2,
        stable_error_code: String::new(),
        models: Vec::new(),
        completed_model_assignment_id: String::new(),
    };
    for assignment in ["", "assignment-1"] {
        observation.completed_model_assignment_id = assignment.into();
        assert_eq!(
            ModelActualObservation::decode(observation.encode_to_vec().as_slice()).unwrap(),
            observation
        );
    }
}

#[test]
fn execution_environment_contract_is_additive_and_read_only() {
    let descriptor = descriptor();
    let management = descriptor_file(&descriptor, "gmv.avai.model_management.v1");
    let capability = descriptor_message(management, "GetManagementCapabilitiesResponse");
    assert_eq!(
        descriptor_field_number(capability, "execution_environment_contract_version"),
        Some(3)
    );
    let service = management
        .service
        .iter()
        .find(|service| service.name() == "AvaiModelManagement")
        .unwrap();
    let method = service
        .method
        .iter()
        .find(|method| method.name() == "QueryExecutionEnvironment")
        .unwrap();
    assert_eq!(
        method.input_type(),
        ".gmv.avai.model_management.v1.QueryExecutionEnvironmentRequest"
    );
    assert_eq!(
        method.output_type(),
        ".gmv.avai.model_management.v1.ExecutionEnvironmentSnapshot"
    );
    let runtime = descriptor_message(management, "EnvironmentRuntime");
    assert_eq!(descriptor_field_number(runtime, "tensor_limits"), Some(8));
    let snapshot = descriptor_message(management, "ExecutionEnvironmentSnapshot");
    assert_eq!(
        descriptor_field_number(snapshot, "package_limits"),
        Some(27)
    );
    let request = descriptor_message(management, "QueryExecutionEnvironmentRequest");
    assert_eq!(request.field.len(), 1);
    assert_eq!(
        descriptor_field_number(request, "contract_version"),
        Some(1)
    );
    let center = descriptor_file(&descriptor, "gmv.center_agent.v1");
    let envelope = descriptor_message(center, "GmvCenterAgentToCenterMessage");
    assert_eq!(
        descriptor_field_number(envelope, "execution_environment"),
        Some(20)
    );
    assert_eq!(
        descriptor_field_number(envelope, "model_actual_observation"),
        Some(17)
    );
}

fn descriptor() -> FileDescriptorSet {
    FileDescriptorSet::decode(gmv_protocol::FILE_DESCRIPTOR_SET).unwrap()
}

fn descriptor_file<'a>(
    descriptor: &'a FileDescriptorSet,
    package: &str,
) -> &'a prost_types::FileDescriptorProto {
    descriptor
        .file
        .iter()
        .find(|file| file.package.as_deref() == Some(package))
        .unwrap()
}

fn descriptor_message<'a>(
    file: &'a prost_types::FileDescriptorProto,
    name: &str,
) -> &'a prost_types::DescriptorProto {
    file.message_type
        .iter()
        .find(|message| message.name.as_deref() == Some(name))
        .unwrap()
}

fn descriptor_field_number(message: &prost_types::DescriptorProto, name: &str) -> Option<i32> {
    message
        .field
        .iter()
        .find(|field| field.name.as_deref() == Some(name))
        .and_then(|field| field.number)
}

fn descriptor_enum_value_number(
    file: &prost_types::FileDescriptorProto,
    enum_name: &str,
    value_name: &str,
) -> Option<i32> {
    file.enum_type
        .iter()
        .find(|item| item.name.as_deref() == Some(enum_name))?
        .value
        .iter()
        .find(|value| value.name.as_deref() == Some(value_name))?
        .number
}

#[test]
fn descriptor_contains_versioned_packages() {
    let descriptor = descriptor();
    let packages = descriptor
        .file
        .iter()
        .map(|file| file.package.as_deref().unwrap_or_default())
        .collect::<Vec<_>>();

    for package in [
        "gmv.common.v1",
        "gmv.guard.v1",
        "gmv.session.v1",
        "gmv.session.onvif.v1",
        "gmv.stream.v1",
        "gmv.avai.v1",
        "gmv.avai.external_provider.v1",
        "gmv.center_agent.v1",
        "gmv.component_management.v1",
    ] {
        assert!(packages.contains(&package), "missing package {package}");
    }
}

#[test]
fn onvif_subscription_cleanup_has_bound_wire_contracts() {
    let descriptor = descriptor();
    let live = descriptor
        .file
        .iter()
        .find(|file| file.name.as_deref() == Some("session/onvif/v1/live.proto"))
        .unwrap();
    let authority = live
        .service
        .iter()
        .find(|service| service.name.as_deref() == Some("PullAuthority"))
        .unwrap();
    let validate = authority
        .method
        .iter()
        .find(|method| method.name.as_deref() == Some("ValidatePull"))
        .unwrap();
    assert_eq!(
        validate.input_type.as_deref(),
        Some(".gmv.session.onvif.v1.PullConnection")
    );
    assert_eq!(
        validate.output_type.as_deref(),
        Some(".gmv.session.onvif.v1.PullAuthorization")
    );
    let listen = authority
        .method
        .iter()
        .find(|m| m.name.as_deref() == Some("BindListenTrack"))
        .unwrap();
    assert_eq!(
        listen.input_type.as_deref(),
        Some(".gmv.session.onvif.v1.BindListenTrackRequest")
    );
    assert_eq!(
        listen.output_type.as_deref(),
        Some(".gmv.session.onvif.v1.PullTarget")
    );
    let request = descriptor_message(live, "BindListenTrackRequest");
    for (name, index) in [("connection", 1), ("content_base", 2), ("audio_control", 3)] {
        assert_eq!(descriptor_field_number(request, name), Some(index));
    }
    let authorization = descriptor_message(live, "PullAuthorization");
    assert_eq!(
        descriptor_field_number(authorization, "expires_at_epoch_ms"),
        Some(1)
    );
    let release = descriptor_message(live, "PullSubscriptionRelease");
    assert_eq!(descriptor_field_number(release, "binding"), Some(1));
    assert_eq!(descriptor_field_number(release, "subscription_id"), Some(2));
    let pull = live
        .service
        .iter()
        .find(|service| service.name.as_deref() == Some("OnvifPull"))
        .unwrap();
    let method = pull
        .method
        .iter()
        .find(|method| method.name.as_deref() == Some("ReleasePullSubscription"))
        .unwrap();
    assert_eq!(
        method.input_type.as_deref(),
        Some(".gmv.session.onvif.v1.PullSubscriptionRelease")
    );
    let guard = descriptor
        .file
        .iter()
        .find(|file| file.name.as_deref() == Some("guard/v1/control.proto"))
        .unwrap();
    let tickets = descriptor_message(guard, "RevokeOnvifSubscriptionTicketsRequest");
    assert_eq!(descriptor_field_number(tickets, "allocation"), Some(1));
    assert_eq!(descriptor_field_number(tickets, "stream_id"), Some(2));
    assert_eq!(descriptor_field_number(tickets, "subscription_id"), Some(3));
    let stream = descriptor
        .file
        .iter()
        .find(|file| file.name.as_deref() == Some("stream/v1/control.proto"))
        .unwrap();
    let output = descriptor_message(stream, "CreateOutputRequest");
    assert_eq!(descriptor_field_number(output, "subscription_id"), Some(6));
    assert_eq!(
        descriptor_field_number(output, "subscription_expires_at_ms"),
        Some(7)
    );
}

#[test]
fn onvif_catalog_rpc_only_accepts_device_addresses_and_credential_references() {
    let descriptor = descriptor();
    let file = descriptor_file(&descriptor, "gmv.session.onvif.v1");
    let service = &file.service[0];
    assert_eq!(service.name.as_deref(), Some("OnvifCatalog"));
    assert_eq!(
        service
            .method
            .iter()
            .filter_map(|method| method.name.as_deref())
            .collect::<Vec<_>>(),
        [
            "Discover",
            "ListCredentialRefs",
            "Enroll",
            "ListDevices",
            "GetDevice",
            "Refresh"
        ],
    );
    let enroll = descriptor_message(file, "EnrollRequest");
    assert_eq!(enroll.field.len(), 2);
    assert_eq!(
        descriptor_field_number(enroll, "device_service_address"),
        Some(1)
    );
    assert_eq!(descriptor_field_number(enroll, "credential_ref"), Some(2));
    let refresh = descriptor_message(file, "RefreshRequest");
    assert_eq!(
        descriptor_field_number(refresh, "expected_revision"),
        Some(2)
    );
    assert_eq!(descriptor_field_number(refresh, "confirm_rebind"), Some(4));
    assert_eq!(descriptor_field_number(refresh, "confirm_rebinds"), Some(5));
    let changes = descriptor_message(file, "ProfileRebindSet");
    assert_eq!(descriptor_field_number(changes, "changes"), Some(1));
    let device = descriptor_message(file, "Device");
    assert!(
        device
            .field
            .iter()
            .all(|field| field.name.as_ref().is_some_and(|name| ![
                "credential_ref",
                "password",
                "device_service_address",
                "stream_uri"
            ]
            .contains(&name.as_str())))
    );
}

#[test]
fn avai_external_provider_v1_contract_is_exact_and_fenced() {
    let descriptor = descriptor();
    let file = descriptor_file(&descriptor, "gmv.avai.external_provider.v1");
    let service = file
        .service
        .iter()
        .find(|service| service.name.as_deref() == Some("AvaiExternalRuntimeProvider"))
        .unwrap();
    assert_eq!(
        service
            .method
            .iter()
            .filter_map(|method| method.name.as_deref())
            .collect::<Vec<_>>(),
        [
            "Describe",
            "LoadModel",
            "UnloadModel",
            "Infer",
            "Health",
            "Cancel",
        ]
    );

    let describe = descriptor_message(file, "DescribeRequest");
    for (name, number) in [
        ("protocol_major", 1),
        ("min_minor", 2),
        ("max_minor", 3),
        ("provider_id", 4),
        ("client_session_id", 5),
    ] {
        assert_eq!(descriptor_field_number(describe, name), Some(number));
    }
    let fence = descriptor_message(file, "Fence");
    for (name, number) in [
        ("provider_id", 1),
        ("provider_instance_id", 2),
        ("client_session_id", 3),
        ("call_id", 4),
        ("load_handle_id", 5),
    ] {
        assert_eq!(descriptor_field_number(fence, name), Some(number));
    }
    let load = descriptor_message(file, "LoadModelRequest");
    for (name, number) in [
        ("fence", 1),
        ("timeout_ms", 2),
        ("model", 3),
        ("runtime_id", 4),
        ("runtime_contract_version", 5),
        ("artifact_relative_path", 6),
        ("artifact_sha256", 7),
        ("artifact_size", 8),
        ("execution", 9),
        ("result", 10),
    ] {
        assert_eq!(descriptor_field_number(load, name), Some(number));
    }
    let infer_response = descriptor_message(file, "InferResponse");
    assert_eq!(
        descriptor_field_number(infer_response, "tensor_json"),
        Some(3)
    );
    assert_eq!(
        descriptor_field_number(infer_response, "actual_model"),
        None
    );

    for enum_name in [
        "LoadOutcome",
        "UnloadOutcome",
        "CallOutcome",
        "HealthOutcome",
        "CancelOutcome",
        "ProviderErrorKind",
    ] {
        let first = file
            .enum_type
            .iter()
            .find(|item| item.name.as_deref() == Some(enum_name))
            .and_then(|item| item.value.first())
            .unwrap();
        assert_eq!(first.number, Some(0));
        assert!(first.name.as_deref().unwrap().ends_with("_UNSPECIFIED"));
    }
}

#[derive(Clone, PartialEq, Message)]
struct LegacyComponentDrainResponse {
    #[prost(string, tag = "1")]
    operation_id: String,
    #[prost(string, tag = "2")]
    component_id: String,
    #[prost(int32, tag = "3")]
    owner_state: i32,
    #[prost(int32, tag = "4")]
    outcome: i32,
    #[prost(string, tag = "5")]
    stable_error_code: String,
}

#[test]
fn component_management_contract_is_minimal_additive_and_wire_compatible() {
    let descriptor = descriptor();
    let file = descriptor_file(&descriptor, "gmv.component_management.v1");
    let service = file
        .service
        .iter()
        .find(|value| value.name.as_deref() == Some("ComponentManagement"))
        .unwrap();
    assert_eq!(
        service
            .method
            .iter()
            .filter_map(|value| value.name.as_deref())
            .collect::<Vec<_>>(),
        ["PrepareForUpgrade", "Drain", "AbortUpgrade", "Probe"]
    );
    let probe_method = service
        .method
        .iter()
        .find(|value| value.name.as_deref() == Some("Probe"))
        .unwrap();
    assert_eq!(
        probe_method.input_type.as_deref(),
        Some(".gmv.component_management.v1.ComponentProbeRequest")
    );
    assert_eq!(
        probe_method.output_type.as_deref(),
        Some(".gmv.component_management.v1.ComponentProbeResponse")
    );
    let probe = descriptor_message(file, "ComponentProbeRequest");
    assert_eq!(probe.field.len(), 4);
    for (name, number) in [
        ("operation_id", 1),
        ("component_id", 2),
        ("readiness_contract_version", 3),
        ("deadline_epoch_ms", 4),
    ] {
        assert_eq!(descriptor_field_number(probe, name), Some(number));
    }
    let probe_response = descriptor_message(file, "ComponentProbeResponse");
    assert_eq!(probe_response.field.len(), 7);
    for (name, number) in [
        ("operation_id", 1),
        ("component_id", 2),
        ("readiness_contract_version", 3),
        ("readiness_state", 4),
        ("health_state", 5),
        ("stable_error_code", 6),
        ("observed_at_epoch_ms", 7),
    ] {
        assert_eq!(descriptor_field_number(probe_response, name), Some(number));
    }
    let abort_method = service
        .method
        .iter()
        .find(|value| value.name.as_deref() == Some("AbortUpgrade"))
        .unwrap();
    assert_eq!(
        abort_method.input_type.as_deref(),
        Some(".gmv.component_management.v1.AbortUpgradeRequest")
    );
    assert_eq!(
        abort_method.output_type.as_deref(),
        Some(".gmv.component_management.v1.ComponentAbortResponse")
    );
    for message_name in [
        "PrepareForUpgradeRequest",
        "DrainRequest",
        "AbortUpgradeRequest",
    ] {
        let message = descriptor_message(file, message_name);
        assert_eq!(message.field.len(), 3);
        assert_eq!(descriptor_field_number(message, "operation_id"), Some(1));
        assert_eq!(descriptor_field_number(message, "component_id"), Some(2));
        assert_eq!(
            descriptor_field_number(message, "deadline_epoch_ms"),
            Some(3)
        );
    }

    let current = gmv_protocol::component_management::v1::ComponentDrainResponse {
        operation_id: "op-1".into(),
        component_id: "stream".into(),
        owner_state: 2,
        outcome: 1,
        stable_error_code: String::new(),
        observed_at_epoch_ms: 123,
    };
    let legacy = LegacyComponentDrainResponse::decode(current.encode_to_vec().as_slice()).unwrap();
    assert_eq!(legacy.operation_id, "op-1");
    let decoded = gmv_protocol::component_management::v1::ComponentDrainResponse::decode(
        legacy.encode_to_vec().as_slice(),
    )
    .unwrap();
    assert_eq!(decoded.observed_at_epoch_ms, 0);

    let abort = descriptor_message(file, "ComponentAbortResponse");
    for (name, number) in [
        ("operation_id", 1),
        ("component_id", 2),
        ("owner_state", 3),
        ("outcome", 4),
        ("stable_error_code", 5),
        ("observed_at_epoch_ms", 6),
    ] {
        assert_eq!(descriptor_field_number(abort, name), Some(number));
    }
    let response = gmv_protocol::component_management::v1::ComponentAbortResponse {
        operation_id: "op-abort".into(),
        component_id: "stream".into(),
        owner_state: 1,
        outcome: 1,
        stable_error_code: String::new(),
        observed_at_epoch_ms: 456,
    };
    assert_eq!(
        gmv_protocol::component_management::v1::ComponentAbortResponse::decode(
            response.encode_to_vec().as_slice()
        )
        .unwrap(),
        response
    );
}

#[test]
fn component_management_fails_closed_for_future_enums_and_has_no_remote_authority() {
    use gmv_protocol::component_management::v1::{
        ComponentAbortOutcome, ComponentDrainOutcome, ComponentHealthState, ComponentOwnerState,
        ComponentReadinessState,
    };
    assert!(ComponentOwnerState::try_from(99).is_err());
    assert!(ComponentDrainOutcome::try_from(99).is_err());
    assert!(ComponentAbortOutcome::try_from(99).is_err());
    assert!(ComponentReadinessState::try_from(99).is_err());
    assert!(ComponentHealthState::try_from(99).is_err());

    let descriptor = descriptor();
    let file = descriptor_file(&descriptor, "gmv.component_management.v1");
    let forbidden = [
        "shell",
        "argv",
        "command",
        "executable",
        "path",
        "unit",
        "script",
        "hook",
        "socket",
        "endpoint",
        "pid",
        "resource",
        "revision",
    ];
    for message in &file.message_type {
        for field in &message.field {
            let name = field
                .name
                .as_deref()
                .unwrap_or_default()
                .to_ascii_lowercase();
            assert!(
                !forbidden.iter().any(|value| name.contains(value)),
                "forbidden authority field {name}"
            );
        }
    }
    let envelope = descriptor_file(&descriptor, "gmv.center_agent.v1");
    assert!(
        envelope
            .message_type
            .iter()
            .flat_map(|message| &message.field)
            .all(|field| {
                !field
                    .type_name
                    .as_deref()
                    .unwrap_or_default()
                    .contains("component_management")
            })
    );
}

#[test]
fn node_identity_contains_instance_id_fencing_token() {
    let descriptor = descriptor();
    let common = descriptor
        .file
        .iter()
        .find(|file| file.package.as_deref() == Some("gmv.common.v1"))
        .unwrap();
    let node_identity = common
        .message_type
        .iter()
        .find(|message| message.name.as_deref() == Some("NodeIdentity"))
        .unwrap();
    let instance_id = node_identity
        .field
        .iter()
        .find(|field| field.name.as_deref() == Some("instance_id"))
        .unwrap();

    assert_eq!(instance_id.number, Some(2));
}

#[test]
fn gmv_center_agent_contract_has_stable_identity_and_typed_commands() {
    let descriptor = descriptor();
    let guard = descriptor_file(&descriptor, "gmv.guard.v1");
    let status = descriptor_message(guard, "GmvCenterAgentStatusSnapshot");
    assert_eq!(descriptor_field_number(status, "host_id"), Some(9));
    assert_eq!(
        descriptor_field_number(status, "model_deliveries"),
        Some(10)
    );
    let model = descriptor_message(guard, "AgentModelDelivery");
    for (number, field) in [
        "component_id",
        "model_id",
        "desired_version",
        "desired_revision",
        "phase",
        "current_version",
        "current_revision",
        "actual_observed_at_epoch_ms",
    ]
    .into_iter()
    .enumerate()
    {
        assert_eq!(
            descriptor_field_number(model, field),
            Some(number as i32 + 1)
        );
    }
    let register = descriptor_message(guard, "RegisterNodeRequest");
    assert_eq!(
        descriptor_field_number(register, "installation_id"),
        Some(12)
    );
    assert_eq!(descriptor_field_number(register, "host_id"), Some(13));

    let gmv_center_agent = descriptor_file(&descriptor, "gmv.center_agent.v1");
    let center_message = descriptor_message(gmv_center_agent, "CenterToGmvCenterAgentMessage");
    assert_eq!(
        descriptor_field_number(center_message, "expected_gmv_center_agent_instance_id"),
        Some(5)
    );
    assert_eq!(descriptor_field_number(center_message, "host_id"), Some(7));
    assert_eq!(
        descriptor_field_number(center_message, "receipt_ack"),
        Some(12)
    );
    assert_eq!(
        descriptor_field_number(center_message, "upgrade_decision"),
        Some(13)
    );
    assert_eq!(
        descriptor_field_number(center_message, "model_actual_policy"),
        Some(14)
    );
    let gmv_center_agent_message =
        descriptor_message(gmv_center_agent, "GmvCenterAgentToCenterMessage");
    assert_eq!(
        descriptor_field_number(gmv_center_agent_message, "upgrade_request"),
        Some(15)
    );
    assert_eq!(
        descriptor_field_number(gmv_center_agent_message, "presence"),
        Some(16)
    );
    assert_eq!(
        descriptor_field_number(gmv_center_agent_message, "model_actual_observation"),
        Some(17)
    );
    assert_eq!(
        descriptor_field_number(gmv_center_agent_message, "host_id"),
        Some(7)
    );
    let receipt_ack = descriptor_message(gmv_center_agent, "ReceiptAck");
    assert_eq!(
        descriptor_field_number(receipt_ack, "receipt_message_id"),
        Some(1)
    );
    let heartbeat = descriptor_message(gmv_center_agent, "GmvCenterAgentHeartbeat");
    assert_eq!(
        descriptor_field_number(heartbeat, "model_actual_observation_contract_version"),
        Some(5)
    );
    for (name, number) in [
        ("observed_at_epoch_ms", 1),
        ("current_revision", 2),
        ("desired_revision", 3),
        ("staged_revision", 4),
    ] {
        assert_eq!(descriptor_field_number(heartbeat, name), Some(number));
    }
    let command = descriptor_message(gmv_center_agent, "TypedCommand");
    for (field, number) in [
        ("command_id", 1),
        ("command_type", 2),
        ("deadline_epoch_ms", 3),
        ("expected_manifest_revision", 4),
        ("operation_id", 5),
        ("installation_id", 6),
        ("host_id", 7),
        ("component_id", 8),
        ("inventory_refresh", 10),
        ("health_snapshot", 11),
        ("service_start", 12),
        ("service_stop", 13),
        ("service_restart", 14),
        ("log_query", 15),
        ("diagnostic_collect", 16),
    ] {
        assert_eq!(descriptor_field_number(command, field), Some(number));
    }
    assert!(descriptor_field_number(command, "shell").is_none());
    assert!(descriptor_field_number(command, "command_line").is_none());
    assert!(descriptor_field_number(command, "argv").is_none());

    let receipt = descriptor_message(gmv_center_agent, "CommandReceipt");
    assert!(descriptor_field_number(receipt, "result").is_none());
    assert!(receipt.reserved_name.iter().any(|name| name == "result"));
    assert!(
        receipt
            .reserved_range
            .iter()
            .any(|range| range.start() <= 4 && 4 < range.end())
    );
    for (field, number) in [
        ("command_id", 1),
        ("state", 2),
        ("stable_error_code", 3),
        ("completed_at_epoch_ms", 5),
        ("operation_id", 6),
        ("component_id", 7),
        ("started_at_epoch_ms", 8),
        ("steps", 9),
        ("result_summary", 10),
        ("result_artifact", 11),
        ("failure_reason", 12),
    ] {
        assert_eq!(descriptor_field_number(receipt, field), Some(number));
    }

    for (value, number) in [
        ("GMV_CENTER_AGENT_COMMAND_TYPE_UNSPECIFIED", 0),
        ("GMV_CENTER_AGENT_COMMAND_TYPE_INVENTORY_REFRESH", 1),
        ("GMV_CENTER_AGENT_COMMAND_TYPE_HEALTH_SNAPSHOT", 2),
        ("GMV_CENTER_AGENT_COMMAND_TYPE_SERVICE_START", 3),
        ("GMV_CENTER_AGENT_COMMAND_TYPE_SERVICE_STOP", 4),
        ("GMV_CENTER_AGENT_COMMAND_TYPE_SERVICE_RESTART", 5),
        ("GMV_CENTER_AGENT_COMMAND_TYPE_LOG_QUERY", 6),
        ("GMV_CENTER_AGENT_COMMAND_TYPE_DIAGNOSTIC_COLLECT", 7),
    ] {
        assert_eq!(
            descriptor_enum_value_number(gmv_center_agent, "GmvCenterAgentCommandType", value),
            Some(number)
        );
    }
    for (value, number) in [
        ("COMMAND_FAILURE_REASON_UNSPECIFIED", 0),
        ("COMMAND_FAILURE_REASON_DEADLINE_EXPIRED", 1),
        ("COMMAND_FAILURE_REASON_UNKNOWN_COMPONENT", 2),
        ("COMMAND_FAILURE_REASON_UNSUPPORTED_CAPABILITY", 3),
        ("COMMAND_FAILURE_REASON_MANIFEST_MISMATCH", 4),
        ("COMMAND_FAILURE_REASON_ALREADY_TERMINAL", 5),
        ("COMMAND_FAILURE_REASON_BUSY_CONFLICT", 6),
    ] {
        assert_eq!(
            descriptor_enum_value_number(gmv_center_agent, "CommandFailureReason", value),
            Some(number)
        );
    }

    for message_name in [
        "InventoryRefreshRequest",
        "HealthSnapshotRequest",
        "ServiceStartRequest",
        "ServiceStopRequest",
        "ServiceRestartRequest",
        "LogQueryRequest",
        "DiagnosticCollectRequest",
    ] {
        let request = descriptor_message(gmv_center_agent, message_name);
        for field in &request.field {
            assert!(
                !["shell", "command_line", "argv", "unit", "path", "url"]
                    .contains(&field.name.as_deref().unwrap_or_default()),
                "{message_name} exposes an unsafe execution field"
            );
        }
    }
}

#[test]
fn gmv_center_agent_feedback_contract_is_additive_and_metadata_only() {
    use prost_types::field_descriptor_proto::Type;

    let descriptor = descriptor();
    let file = descriptor_file(&descriptor, "gmv.center_agent.v1");
    let upstream = descriptor_message(file, "GmvCenterAgentToCenterMessage");
    let downstream = descriptor_message(file, "CenterToGmvCenterAgentMessage");
    for (message, fields) in [
        (
            upstream,
            &[
                ("hello", 10),
                ("heartbeat", 11),
                ("inventory", 12),
                ("delivery_receipt", 13),
                ("command_receipt", 14),
                ("upgrade_request", 15),
                ("presence", 16),
                ("model_actual_observation", 17),
                ("feedback_intake", 18),
                ("capability_request", 19),
                ("execution_environment", 20),
            ][..],
        ),
        (
            downstream,
            &[
                ("desired_state", 10),
                ("command", 11),
                ("receipt_ack", 12),
                ("upgrade_decision", 13),
                ("model_actual_policy", 14),
                ("feedback_intake_ack", 15),
                ("capability_decision", 16),
            ][..],
        ),
    ] {
        assert_eq!(message.oneof_decl[0].name.as_deref(), Some("payload"));
        for (name, number) in fields {
            let field = message
                .field
                .iter()
                .find(|field| field.name.as_deref() == Some(name))
                .unwrap();
            assert_eq!(field.number, Some(*number));
            assert_eq!(field.oneof_index, Some(0));
        }
        assert_eq!(
            message
                .field
                .iter()
                .filter(|field| field.oneof_index == Some(0))
                .count(),
            fields.len()
        );
    }

    let intake = descriptor_message(file, "FeedbackIntake");
    assert_eq!(descriptor_field_number(intake, "component_id"), Some(1));
    let package = intake
        .field
        .iter()
        .find(|field| field.name.as_deref() == Some("package"))
        .unwrap();
    assert_eq!(package.number, Some(2));
    assert_eq!(
        package.type_name.as_deref(),
        Some(".gmv.avai.feedback.v1.FeedbackPackage")
    );
    let avai_file = descriptor_file(&descriptor, "gmv.avai.feedback.v1");
    descriptor_message(avai_file, "FeedbackPackage");

    let status = file
        .enum_type
        .iter()
        .find(|item| item.name.as_deref() == Some("FeedbackIntakeStatus"))
        .unwrap();
    let status_values: Vec<_> = status
        .value
        .iter()
        .map(|value| (value.name.as_deref().unwrap(), value.number.unwrap()))
        .collect();
    assert_eq!(
        status_values,
        [
            ("FEEDBACK_INTAKE_STATUS_UNSPECIFIED", 0),
            ("FEEDBACK_INTAKE_STATUS_ACCEPTED", 1),
            ("FEEDBACK_INTAKE_STATUS_REPLAYED", 2),
            ("FEEDBACK_INTAKE_STATUS_UPLOAD_REQUIRED", 3),
            ("FEEDBACK_INTAKE_STATUS_REJECTED_POLICY", 4),
            ("FEEDBACK_INTAKE_STATUS_CONFLICT", 5),
        ]
    );

    let grant = descriptor_message(file, "FeedbackUploadGrant");
    for (name, number) in [
        ("upload_id", 1),
        ("upload_url", 2),
        ("upload_token", 3),
        ("expires_at_epoch_ms", 4),
        ("feedback_id", 5),
        ("content_hash", 6),
        ("evidence_sha256", 7),
        ("evidence_size_bytes", 8),
        ("evidence_media_type", 9),
        ("installation_id", 10),
        ("host_id", 11),
        ("component_id", 12),
        ("expected_gmv_center_agent_instance_id", 13),
    ] {
        assert_eq!(descriptor_field_number(grant, name), Some(number));
    }
    assert_eq!(grant.field.len(), 13);

    let ack = descriptor_message(file, "FeedbackIntakeAck");
    for (name, number) in [
        ("feedback_id", 1),
        ("content_hash", 2),
        ("status", 3),
        ("stable_error_code", 4),
        ("upload_grant", 5),
    ] {
        assert_eq!(descriptor_field_number(ack, name), Some(number));
    }
    assert_eq!(ack.field.len(), 5);
    assert_eq!(
        ack.field[2].type_name.as_deref(),
        Some(".gmv.center_agent.v1.FeedbackIntakeStatus")
    );
    assert_eq!(
        ack.field[4].type_name.as_deref(),
        Some(".gmv.center_agent.v1.FeedbackUploadGrant")
    );
    for message in [intake, ack, grant] {
        assert!(
            message
                .field
                .iter()
                .all(|field| field.r#type != Some(Type::Bytes as i32))
        );
    }
}

#[test]
fn artifact_compatibility_contract_is_additive_typed_and_safe() {
    let descriptor = descriptor();
    let file = descriptor_file(&descriptor, "gmv.center_agent.v1");
    let manifest = descriptor_message(file, "ArtifactManifest");
    for (field, number) in [
        ("artifact_id", 1),
        ("version", 2),
        ("revision", 3),
        ("kind", 4),
        ("platform", 5),
        ("architecture", 6),
        ("required_gmv_center_agent_version", 7),
        ("gmv_compatibility", 8),
        ("content_size", 9),
        ("package_layout_version", 13),
        ("download_url", 19),
        ("download_expires_at_epoch_ms", 20),
        ("target_platform", 21),
        ("target_architecture", 22),
        ("compatible_component_ids", 23),
        ("compatible_service_types", 24),
        ("unpacked_size", 25),
        ("min_gmv_center_agent_version", 26),
        ("max_gmv_center_agent_version", 27),
        ("min_component_version", 28),
        ("max_component_version", 29),
        ("package_layout", 30),
        ("readiness_contract_version", 31),
        ("config_compatibility", 32),
    ] {
        assert_eq!(descriptor_field_number(manifest, field), Some(number));
    }
    let desired = descriptor_message(file, "DesiredState");
    assert_eq!(
        descriptor_field_number(desired, "target_component_id"),
        Some(5)
    );
    let observation = descriptor_message(file, "ComponentObservation");
    for (field, number) in [
        ("actual_revision", 7),
        ("actual_revision_state", 8),
        ("actual_revision_reason", 9),
    ] {
        assert_eq!(descriptor_field_number(observation, field), Some(number));
    }
    let receipt = descriptor_message(file, "DeliveryReceipt");
    assert_eq!(descriptor_field_number(receipt, "actual_revision"), Some(8));
    for (value, number) in [
        ("COMPONENT_ACTUAL_REVISION_STATE_UNSPECIFIED", 0),
        ("COMPONENT_ACTUAL_REVISION_STATE_UNKNOWN", 1),
        ("COMPONENT_ACTUAL_REVISION_STATE_RUNNING_VERIFIED", 2),
        (
            "COMPONENT_ACTUAL_REVISION_STATE_STOPPED_POINTER_VERIFIED",
            3,
        ),
        ("COMPONENT_ACTUAL_REVISION_STATE_CONFLICT", 4),
    ] {
        assert_eq!(
            descriptor_enum_value_number(file, "ComponentActualRevisionState", value),
            Some(number)
        );
    }

    for (enum_name, values) in [
        (
            "ArtifactKind",
            &[
                ("ARTIFACT_KIND_UNSPECIFIED", 0),
                ("ARTIFACT_KIND_GMV_BUNDLE", 1),
                ("ARTIFACT_KIND_AI_MODEL", 2),
                ("ARTIFACT_KIND_COMPONENT_SOFTWARE", 3),
            ][..],
        ),
        (
            "ArtifactPlatform",
            &[
                ("ARTIFACT_PLATFORM_UNSPECIFIED", 0),
                ("ARTIFACT_PLATFORM_LINUX", 1),
                ("ARTIFACT_PLATFORM_WINDOWS", 2),
            ][..],
        ),
        (
            "ArtifactArchitecture",
            &[
                ("ARTIFACT_ARCHITECTURE_UNSPECIFIED", 0),
                ("ARTIFACT_ARCHITECTURE_X86_64", 1),
                ("ARTIFACT_ARCHITECTURE_AARCH64", 2),
                ("ARTIFACT_ARCHITECTURE_ARMV7", 3),
            ][..],
        ),
        (
            "ArtifactPackageLayout",
            &[
                ("ARTIFACT_PACKAGE_LAYOUT_UNSPECIFIED", 0),
                ("ARTIFACT_PACKAGE_LAYOUT_VERSION_1", 1),
            ][..],
        ),
        (
            "ArtifactConfigCompatibility",
            &[
                ("ARTIFACT_CONFIG_COMPATIBILITY_UNSPECIFIED", 0),
                ("ARTIFACT_CONFIG_COMPATIBILITY_UNCHANGED", 1),
                (
                    "ARTIFACT_CONFIG_COMPATIBILITY_DECLARATIVE_MIGRATION_REQUIRED",
                    2,
                ),
            ][..],
        ),
    ] {
        for (value, number) in values {
            assert_eq!(
                descriptor_enum_value_number(file, enum_name, value),
                Some(*number)
            );
        }
    }

    for field in &manifest.field {
        assert!(
            ![
                "shell",
                "script",
                "argv",
                "command",
                "command_line",
                "service",
                "unit",
                "systemd_unit",
                "install_path",
                "absolute_path",
                "local_path",
                "release_root",
                "executable",
                "destination",
                "pre_install_script",
                "post_install_script",
                "hook",
            ]
            .contains(&field.name.as_deref().unwrap_or_default()),
            "ArtifactManifest exposes an unsafe execution field"
        );
    }
}

#[test]
fn bundle_and_component_artifacts_roundtrip_with_unknown_enum_values_preserved() {
    use gmv_protocol::gmv_center_agent::v1::{
        ArtifactArchitecture, ArtifactConfigCompatibility, ArtifactKind, ArtifactManifest,
        ArtifactPackageLayout, ArtifactPlatform, DesiredState,
    };

    let bundle = DesiredState {
        assignment_id: "assignment-bundle".to_string(),
        channel: "stable".to_string(),
        artifact: Some(ArtifactManifest {
            artifact_id: "gmv".to_string(),
            version: "1.0.0".to_string(),
            revision: "revision-1".to_string(),
            kind: ArtifactKind::GmvBundle as i32,
            platform: "linux".to_string(),
            architecture: "x86_64".to_string(),
            content_size: 1024,
            package_layout_version: "v1".to_string(),
            ..Default::default()
        }),
        deadline_epoch_ms: 10_000,
        ..Default::default()
    };
    assert_eq!(
        DesiredState::decode(bundle.encode_to_vec().as_slice()).unwrap(),
        bundle
    );

    let current = DesiredState {
        assignment_id: "assignment-current".to_string(),
        channel: "stable".to_string(),
        artifact: Some(ArtifactManifest {
            artifact_id: "stream-linux-amd64".to_string(),
            version: "2.10.0".to_string(),
            revision: "sha256-immutable".to_string(),
            kind: ArtifactKind::ComponentSoftware as i32,
            target_platform: ArtifactPlatform::Linux as i32,
            target_architecture: ArtifactArchitecture::X8664 as i32,
            compatible_component_ids: vec!["stream".to_string()],
            compatible_service_types: vec!["stream".to_string()],
            unpacked_size: 2048,
            min_gmv_center_agent_version: "0.1.0".to_string(),
            max_gmv_center_agent_version: "0.2.0".to_string(),
            min_component_version: "2.9.0".to_string(),
            max_component_version: "3.0.0".to_string(),
            package_layout: ArtifactPackageLayout::Version1 as i32,
            readiness_contract_version: 1,
            config_compatibility: ArtifactConfigCompatibility::Unchanged as i32,
            ..ArtifactManifest::default()
        }),
        deadline_epoch_ms: 20_000,
        target_component_id: "stream".to_string(),
        ai_model: None,
    };
    assert_eq!(
        DesiredState::decode(current.encode_to_vec().as_slice()).unwrap(),
        current
    );

    let unknown = ArtifactManifest {
        kind: 99_999,
        target_platform: 99_998,
        target_architecture: 99_997,
        package_layout: 99_996,
        config_compatibility: 99_995,
        ..ArtifactManifest::default()
    };
    let decoded = ArtifactManifest::decode(unknown.encode_to_vec().as_slice()).unwrap();
    assert_eq!(decoded.kind, 99_999);
    assert_eq!(decoded.target_platform, 99_998);
    assert_eq!(decoded.target_architecture, 99_997);
    assert_eq!(decoded.package_layout, 99_996);
    assert_eq!(decoded.config_compatibility, 99_995);
}

#[test]
fn model_delivery_selector_and_correlation_roundtrip() {
    use gmv_protocol::{
        common::v1::{ModelDeliveryCorrelation, ModelVariantSelector},
        gmv_center_agent::v1::{AiModelDesired, DesiredState},
    };

    let descriptor = descriptor();
    let common = descriptor_file(&descriptor, "gmv.common.v1");
    let selector = descriptor_message(common, "ModelVariantSelector");
    assert_eq!(descriptor_field_number(selector, "runtime"), Some(1));
    assert_eq!(
        descriptor_field_number(selector, "runtime_contract_version"),
        Some(2)
    );
    assert_eq!(descriptor_field_number(selector, "architecture"), Some(3));
    assert_eq!(descriptor_field_number(selector, "accelerator"), Some(4));
    let correlation = descriptor_message(common, "ModelDeliveryCorrelation");
    for (name, number) in [
        ("deployment_id", 1),
        ("target_ordinal", 2),
        ("installation_id", 3),
        ("host_id", 4),
        ("component_id", 5),
        ("assignment_id", 6),
    ] {
        assert_eq!(descriptor_field_number(correlation, name), Some(number));
    }
    let center = descriptor_file(&descriptor, "gmv.center_agent.v1");
    assert_eq!(
        descriptor_field_number(descriptor_message(center, "DesiredState"), "ai_model"),
        Some(6)
    );
    assert_eq!(
        descriptor_field_number(
            descriptor_message(center, "ComponentObservation"),
            "avai_model_import_contract_version"
        ),
        Some(10)
    );
    assert_eq!(
        descriptor_field_number(
            descriptor_message(center, "ComponentObservation"),
            "ai_model_delivery_contract_version"
        ),
        Some(11)
    );

    use gmv_protocol::gmv_center_agent::v1::ComponentObservation;
    let observation = ComponentObservation {
        avai_model_import_contract_version: 1,
        ai_model_delivery_contract_version: 1,
        ..Default::default()
    };
    assert_eq!(
        ComponentObservation::decode(observation.encode_to_vec().as_slice()).unwrap(),
        observation
    );

    let current = DesiredState {
        assignment_id: "assignment-1".into(),
        channel: "model".into(),
        artifact: None,
        deadline_epoch_ms: 42,
        target_component_id: "avai-1".into(),
        ai_model: Some(AiModelDesired {
            correlation: Some(ModelDeliveryCorrelation {
                deployment_id: "deployment-1".into(),
                target_ordinal: 7,
                installation_id: "installation-1".into(),
                host_id: "host-1".into(),
                component_id: "avai-1".into(),
                assignment_id: "assignment-1".into(),
            }),
            selector: Some(ModelVariantSelector {
                runtime: "onnx-cpu".into(),
                runtime_contract_version: 1,
                architecture: "x86_64".into(),
                accelerator: String::new(),
            }),
        }),
    };
    let decoded = DesiredState::decode(current.encode_to_vec().as_slice()).unwrap();
    assert_eq!(decoded, current);
}

#[test]
fn gmv_center_agent_typed_command_payloads_roundtrip() {
    use gmv_protocol::gmv_center_agent::v1::{
        DiagnosticCollectRequest, GmvCenterAgentCommandType, HealthSnapshotRequest,
        InventoryRefreshRequest, LogQueryRequest, ServiceRestartRequest, ServiceStartRequest,
        ServiceStopRequest, TypedCommand, typed_command,
    };

    let requests = [
        (
            GmvCenterAgentCommandType::InventoryRefresh,
            typed_command::Request::InventoryRefresh(InventoryRefreshRequest {}),
        ),
        (
            GmvCenterAgentCommandType::HealthSnapshot,
            typed_command::Request::HealthSnapshot(HealthSnapshotRequest {}),
        ),
        (
            GmvCenterAgentCommandType::ServiceStart,
            typed_command::Request::ServiceStart(ServiceStartRequest {}),
        ),
        (
            GmvCenterAgentCommandType::ServiceStop,
            typed_command::Request::ServiceStop(ServiceStopRequest {}),
        ),
        (
            GmvCenterAgentCommandType::ServiceRestart,
            typed_command::Request::ServiceRestart(ServiceRestartRequest {}),
        ),
        (
            GmvCenterAgentCommandType::LogQuery,
            typed_command::Request::LogQuery(LogQueryRequest {
                since_epoch_ms: 1_000,
                until_epoch_ms: 2_000,
                tail_lines: 100,
                level: "WARN".to_string(),
                keyword: "action=restart".to_string(),
                max_lines: 500,
                max_bytes: 1_048_576,
            }),
        ),
        (
            GmvCenterAgentCommandType::DiagnosticCollect,
            typed_command::Request::DiagnosticCollect(DiagnosticCollectRequest {}),
        ),
    ];

    for (command_type, request) in requests {
        let command = TypedCommand {
            command_id: "command-1".to_string(),
            command_type: command_type as i32,
            deadline_epoch_ms: 2_000,
            expected_manifest_revision: "manifest-7".to_string(),
            operation_id: "operation-1".to_string(),
            installation_id: "installation-1".to_string(),
            host_id: "host-1".to_string(),
            component_id: "stream".to_string(),
            request: Some(request),
        };
        let encoded = command.encode_to_vec();
        assert_eq!(TypedCommand::decode(encoded.as_slice()).unwrap(), command);
    }
}

#[test]
fn gmv_center_agent_command_and_receipt_roundtrip() {
    use gmv_protocol::gmv_center_agent::v1::{
        CommandFailureReason, CommandReceipt, CommandResultArtifactRef, CommandState,
        CommandStepResult, CommandStepState, GmvCenterAgentCommandType, ServiceStopRequest,
        TypedCommand, typed_command,
    };

    let current_command = TypedCommand {
        command_id: "current-command".to_string(),
        command_type: GmvCenterAgentCommandType::ServiceStop as i32,
        deadline_epoch_ms: 2_000,
        expected_manifest_revision: "manifest-2".to_string(),
        operation_id: "operation-2".to_string(),
        installation_id: "installation-1".to_string(),
        host_id: "host-1".to_string(),
        component_id: "guard".to_string(),
        request: Some(typed_command::Request::ServiceStop(ServiceStopRequest {})),
    };
    assert_eq!(
        TypedCommand::decode(current_command.encode_to_vec().as_slice()).unwrap(),
        current_command
    );
    let current_receipt = CommandReceipt {
        command_id: "current-command".to_string(),
        state: CommandState::Rejected as i32,
        stable_error_code: "manifest_mismatch".to_string(),
        completed_at_epoch_ms: 2_100,
        operation_id: "operation-2".to_string(),
        component_id: "guard".to_string(),
        started_at_epoch_ms: 2_000,
        steps: vec![CommandStepResult {
            step_name: "validate_manifest".to_string(),
            state: CommandStepState::Failed as i32,
            started_at_epoch_ms: 2_000,
            completed_at_epoch_ms: 2_100,
            failure_reason: CommandFailureReason::ManifestMismatch as i32,
            stable_error_code: "manifest_mismatch".to_string(),
            result_summary: "manifest revision changed".to_string(),
        }],
        result_summary: "command rejected before execution".to_string(),
        result_artifact: Some(CommandResultArtifactRef {
            artifact_id: "diagnostic-operation-2".to_string(),
            media_type: "application/zstd".to_string(),
            content_size: 4_096,
            sha256: "0123456789abcdef".to_string(),
        }),
        failure_reason: CommandFailureReason::ManifestMismatch as i32,
    };
    assert_eq!(
        CommandReceipt::decode(current_receipt.encode_to_vec().as_slice()).unwrap(),
        current_receipt
    );
}

#[test]
fn gmv_center_agent_unknown_command_enum_value_is_preserved() {
    use gmv_protocol::gmv_center_agent::v1::TypedCommand;

    let command = TypedCommand {
        command_id: "future-command".to_string(),
        command_type: 99_999,
        deadline_epoch_ms: 1_000,
        expected_manifest_revision: String::new(),
        operation_id: String::new(),
        installation_id: String::new(),
        host_id: String::new(),
        component_id: String::new(),
        request: None,
    };
    let decoded = TypedCommand::decode(command.encode_to_vec().as_slice()).unwrap();
    assert_eq!(decoded.command_type, 99_999);
}

#[test]
fn enums_start_with_unspecified_zero_value() {
    let descriptor = descriptor();

    for file in descriptor.file {
        for item in file.enum_type {
            let enum_name = item.name.unwrap_or_default();
            let first = item
                .value
                .first()
                .unwrap_or_else(|| panic!("enum {enum_name} in {:?} has no values", file.name));
            assert_eq!(
                first.number,
                Some(0),
                "enum {enum_name} first value is not 0"
            );
            assert!(
                first
                    .name
                    .as_deref()
                    .unwrap_or_default()
                    .ends_with("UNSPECIFIED"),
                "enum {enum_name} first value must end with UNSPECIFIED"
            );
        }
    }
}

#[test]
fn guard_and_direct_service_rpc_boundaries_exist() {
    let descriptor = descriptor();
    let services = descriptor
        .file
        .iter()
        .flat_map(|file| {
            let package = file.package.clone().unwrap_or_default();
            file.service.iter().map(move |service| {
                format!("{package}.{}", service.name.as_deref().unwrap_or_default())
            })
        })
        .collect::<Vec<_>>();

    for service in [
        "gmv.guard.v1.GuardNodeControl",
        "gmv.guard.v1.GuardControl",
        "gmv.session.v1.SessionControl",
        "gmv.stream.v1.StreamControl",
        "gmv.avai.v1.AvaiControl",
    ] {
        assert!(
            services.contains(&service.to_string()),
            "missing service {service}"
        );
    }
    assert!(
        !services.contains(&"gmv.center_agent.v1.GmvCenterAgentGateway".to_string()),
        "GmvCenterAgent/GMVC transport is MQTT, not a protobuf RPC service"
    );
}

#[test]
fn session_resource_override_rpcs_are_stable() {
    let descriptor = descriptor();
    let session = descriptor
        .file
        .iter()
        .find(|file| file.package.as_deref() == Some("gmv.session.v1"))
        .unwrap();
    let service = session
        .service
        .iter()
        .find(|service| service.name.as_deref() == Some("SessionControl"))
        .unwrap();
    let methods = service
        .method
        .iter()
        .filter_map(|method| method.name.as_deref())
        .collect::<Vec<_>>();
    for method in [
        "ListGbResources",
        "SaveGbResourceConfirmation",
        "ResetGbResourceConfirmation",
        "RefreshPlaybackPresence",
    ] {
        assert!(methods.contains(&method), "missing SessionControl.{method}");
    }
    let set_state = session
        .message_type
        .iter()
        .find(|message| message.name.as_deref() == Some("SetPlaybackStateRequest"))
        .unwrap();
    assert_eq!(
        set_state
            .field
            .iter()
            .find(|field| field.name.as_deref() == Some("subscription_id"))
            .unwrap()
            .number,
        Some(6)
    );
}

#[test]
fn session_record_query_contract_is_stable() {
    let descriptor = descriptor();
    let session = descriptor
        .file
        .iter()
        .find(|file| file.package.as_deref() == Some("gmv.session.v1"))
        .unwrap();
    let service = session
        .service
        .iter()
        .find(|service| service.name.as_deref() == Some("SessionControl"))
        .unwrap();
    let methods = service
        .method
        .iter()
        .filter_map(|method| method.name.as_deref())
        .collect::<Vec<_>>();
    for method in ["GetGbChannelRecords", "QueryGbChannelRecords"] {
        assert!(methods.contains(&method), "missing SessionControl.{method}");
    }
    let request = session
        .message_type
        .iter()
        .find(|message| message.name.as_deref() == Some("GetGbChannelRecordsRequest"))
        .unwrap();
    for (field, number) in [
        ("device_id", 1),
        ("channel_id", 2),
        ("start_time_sec", 3),
        ("end_time_sec", 4),
        ("page", 5),
        ("page_size", 6),
    ] {
        assert_eq!(
            request
                .field
                .iter()
                .find(|item| item.name.as_deref() == Some(field))
                .unwrap()
                .number,
            Some(number)
        );
    }
    let response = session
        .message_type
        .iter()
        .find(|message| message.name.as_deref() == Some("GetGbChannelRecordsResponse"))
        .unwrap();
    for (field, number) in [
        ("current_batch", 1),
        ("attempt_batch", 2),
        ("segments", 3),
        ("next_query_at_ms", 4),
        ("server_time_ms", 5),
        ("total", 6),
        ("page", 7),
        ("page_size", 8),
    ] {
        assert_eq!(
            response
                .field
                .iter()
                .find(|item| item.name.as_deref() == Some(field))
                .unwrap()
                .number,
            Some(number)
        );
    }
}

#[test]
fn session_device_online_status_filter_is_optional_and_appended() {
    let descriptor = descriptor();
    let session = descriptor_file(&descriptor, "gmv.session.v1");
    let snapshot = descriptor_message(session, "SnapshotImageResponse");
    assert_eq!(descriptor_field_number(snapshot, "image_ids"), Some(3));
    let request = descriptor_message(session, "ListGbDevicesRequest");
    let field = request
        .field
        .iter()
        .find(|field| field.name.as_deref() == Some("monitor_status"))
        .unwrap();

    assert_eq!(field.number, Some(7));
    assert_eq!(field.proto3_optional, Some(true));
}

#[test]
fn session_image_access_contract_is_stable() {
    let descriptor = descriptor();
    let session = descriptor
        .file
        .iter()
        .find(|file| file.package.as_deref() == Some("gmv.session.v1"))
        .unwrap();
    let service = session
        .service
        .iter()
        .find(|service| service.name.as_deref() == Some("SessionControl"))
        .unwrap();
    assert!(
        service
            .method
            .iter()
            .any(|method| method.name.as_deref() == Some("IssueGbChannelImageAccess"))
    );
    assert!(
        service
            .method
            .iter()
            .any(|method| method.name.as_deref() == Some("SetGbChannelCover"))
    );

    let image = session
        .message_type
        .iter()
        .find(|message| message.name.as_deref() == Some("GbChannelImage"))
        .unwrap();
    for (field, number) in [
        ("file_name", 6),
        ("content_type", 7),
        ("file_size", 8),
        ("can_preview", 9),
        ("session_node_id", 10),
    ] {
        assert_eq!(
            image
                .field
                .iter()
                .find(|item| item.name.as_deref() == Some(field))
                .unwrap()
                .number,
            Some(number)
        );
    }

    let channel = session
        .message_type
        .iter()
        .find(|message| message.name.as_deref() == Some("GbChannel"))
        .unwrap();
    assert_eq!(
        channel
            .field
            .iter()
            .find(|item| item.name.as_deref() == Some("cover_image_id"))
            .unwrap()
            .number,
        Some(30)
    );

    let list_request = session
        .message_type
        .iter()
        .find(|message| message.name.as_deref() == Some("ListGbChannelImagesRequest"))
        .unwrap();
    for (field, number) in [
        ("start_time_ms", 3),
        ("end_time_ms", 4),
        ("page", 5),
        ("page_size", 6),
    ] {
        assert_eq!(
            list_request
                .field
                .iter()
                .find(|item| item.name.as_deref() == Some(field))
                .unwrap()
                .number,
            Some(number)
        );
    }
}

#[test]
fn session_stream_monitoring_contract_is_stable() {
    let descriptor = descriptor();
    let session = descriptor
        .file
        .iter()
        .find(|file| file.package.as_deref() == Some("gmv.session.v1"))
        .unwrap();
    let service = session
        .service
        .iter()
        .find(|service| service.name.as_deref() == Some("SessionControl"))
        .unwrap();
    let methods = service
        .method
        .iter()
        .filter_map(|method| method.name.as_deref())
        .collect::<Vec<_>>();
    for method in [
        "ListActiveStreams",
        "ListActiveStreamDialogs",
        "GetActiveStreamManagement",
        "ListStreamHistory",
    ] {
        assert!(methods.contains(&method), "missing SessionControl.{method}");
    }

    let field_number = |message_name: &str, field_name: &str| {
        session
            .message_type
            .iter()
            .find(|message| message.name.as_deref() == Some(message_name))
            .unwrap()
            .field
            .iter()
            .find(|field| field.name.as_deref() == Some(field_name))
            .unwrap()
            .number
    };
    assert_eq!(
        field_number("StopDeviceStreamRequest", "expected_session"),
        Some(6)
    );
    assert_eq!(
        field_number("StopDeviceStreamRequest", "stop_reason"),
        Some(7)
    );
    assert_eq!(
        field_number("ListActiveStreamsRequest", "expected_session"),
        Some(9)
    );
    assert_eq!(
        field_number("ListStreamHistoryRequest", "expected_session"),
        Some(9)
    );
    assert_eq!(
        field_number("ListActiveStreamDialogsRequest", "expected_session"),
        Some(9)
    );
    assert_eq!(
        field_number("GetActiveStreamManagementRequest", "expected_session"),
        Some(2)
    );
    assert_eq!(
        field_number("StreamHistoryItem", "terminal_reason"),
        Some(13)
    );
    assert_eq!(field_number("StreamHistoryItem", "error_code"), Some(14));
    assert_eq!(
        field_number("StreamHistoryItem", "terminal_reason_label"),
        Some(16)
    );
    assert_eq!(field_number("StreamHistoryItem", "stop_reason"), Some(17));
    assert_eq!(field_number("ActiveStreamItem", "viewer_count"), Some(17));
    assert_eq!(field_number("ActiveStreamItem", "viewer_formats"), Some(18));
    assert_eq!(
        field_number("ActiveStreamItem", "supported_formats"),
        Some(19)
    );
    assert_eq!(field_number("ActiveStreamItem", "output_format"), Some(20));
}

#[test]
fn live_stream_profile_contract_is_stable() {
    let descriptor = descriptor();
    let session = descriptor_file(&descriptor, "gmv.session.v1");
    let request = descriptor_message(session, "StartDeviceStreamRequest");
    assert_eq!(
        descriptor_field_number(request, "video_stream_profile"),
        Some(21)
    );

    let response = descriptor_message(session, "DeviceStreamResponse");
    assert_eq!(descriptor_field_number(response, "video_codec"), Some(5));
    assert_eq!(descriptor_field_number(response, "audio_codec"), Some(6));
    assert_eq!(
        descriptor_field_number(response, "requested_stream_profile"),
        Some(13)
    );
    assert_eq!(
        descriptor_field_number(response, "effective_stream_profile"),
        Some(14)
    );
    assert_eq!(
        descriptor_field_number(response, "stream_profile_verification"),
        Some(15)
    );

    let active = descriptor_message(session, "ActiveStreamItem");
    assert_eq!(
        descriptor_field_number(active, "requested_stream_profile"),
        Some(21)
    );
    assert_eq!(
        descriptor_field_number(active, "effective_stream_profile"),
        Some(22)
    );
    assert_eq!(
        descriptor_field_number(active, "stream_profile_verification"),
        Some(23)
    );

    let stream = descriptor_file(&descriptor, "gmv.stream.v1");
    let query = descriptor_message(stream, "QueryStreamResponse");
    assert_eq!(descriptor_field_number(query, "readiness_stage"), Some(18));
    assert_eq!(descriptor_field_number(query, "queue_drop_count"), Some(25));
    assert_eq!(descriptor_field_number(query, "audio_codec"), Some(26));
    assert_eq!(descriptor_field_number(query, "mime_codec"), Some(27));
    assert_eq!(descriptor_field_number(response, "mime_codec"), Some(16));
}

#[test]
fn node_heartbeat_contains_structured_host_metrics() {
    let descriptor = descriptor();
    let guard = descriptor
        .file
        .iter()
        .find(|file| file.package.as_deref() == Some("gmv.guard.v1"))
        .unwrap();
    let message = |name: &str| {
        guard
            .message_type
            .iter()
            .find(|message| message.name.as_deref() == Some(name))
            .unwrap()
    };
    let field_number = |message_name: &str, field_name: &str| {
        message(message_name)
            .field
            .iter()
            .find(|field| field.name.as_deref() == Some(field_name))
            .unwrap()
            .number
    };
    assert_eq!(field_number("NodeHeartbeat", "host_metrics"), Some(3));
    assert_eq!(field_number("NodeHeartbeat", "capabilities"), Some(4));
    assert_eq!(field_number("HostMetrics", "cpu_usage_percent"), Some(1));
    assert_eq!(field_number("HostMetrics", "process_threads"), Some(14));
}

#[test]
fn heartbeat_roundtrips_full_and_empty_capability_sets() {
    use gmv_protocol::guard::v1::NodeHeartbeat;
    for capabilities in [
        vec![],
        vec!["vehicle.detect".to_owned(), "license_plate.ocr".to_owned()],
    ] {
        let current = NodeHeartbeat {
            capabilities,
            ..Default::default()
        };
        assert_eq!(
            NodeHeartbeat::decode(current.encode_to_vec().as_slice()).unwrap(),
            current
        );
    }
}

#[test]
fn stream_output_lifecycle_contract_is_stable() {
    let descriptor = descriptor();
    let stream = descriptor
        .file
        .iter()
        .find(|file| file.package.as_deref() == Some("gmv.stream.v1"))
        .unwrap();
    let message = |name: &str| {
        stream
            .message_type
            .iter()
            .find(|message| message.name.as_deref() == Some(name))
            .unwrap()
    };
    let field_number = |message_name: &str, field_name: &str| {
        message(message_name)
            .field
            .iter()
            .find(|field| field.name.as_deref() == Some(field_name))
            .unwrap()
            .number
    };
    assert_eq!(field_number("CreateOutputRequest", "audio_codec"), Some(5));
    assert_eq!(
        field_number("CreateOutputRequest", "subscription_id"),
        Some(6)
    );
    assert_eq!(field_number("CreateOutputResponse", "output"), Some(4));
    assert_eq!(field_number("OutputInfo", "failure"), Some(10));
    assert_eq!(field_number("CloseOutputRequest", "stream_id"), Some(3));
    assert_eq!(field_number("StopReceiveRequest", "phase"), Some(4));
    assert_eq!(field_number("StopReceiveRequest", "expected_ssrc"), Some(5));
    assert_eq!(
        field_number("StopReceiveRequest", "expected_lifecycle_generation"),
        Some(6)
    );
    assert_eq!(
        field_number("StopReceiveRequest", "expected_packet_count"),
        Some(7)
    );
    assert_eq!(
        field_number("StopReceiveRequest", "expected_lease_id"),
        Some(8)
    );
    assert_eq!(
        field_number("StopReceiveRequest", "expected_route_id"),
        Some(9)
    );
    assert_eq!(
        field_number("StopReceiveResponse", "outputs_closed"),
        Some(3)
    );
    assert_eq!(
        field_number("StopReceiveResponse", "input_removed"),
        Some(4)
    );
    assert_eq!(
        field_number("StopReceiveResponse", "input_idle_timeout_ms"),
        Some(9)
    );
    assert_eq!(field_number("QueryStreamResponse", "viewer_count"), Some(9));
    assert_eq!(
        field_number("QueryStreamResponse", "viewer_formats"),
        Some(10)
    );
    assert_eq!(
        field_number("QueryStreamResponse", "primary_output_format"),
        Some(17)
    );
    assert_eq!(field_number("QueryStreamResponse", "ssrc"), Some(11));
    assert_eq!(
        field_number("QueryStreamResponse", "lifecycle_generation"),
        Some(12)
    );
    assert_eq!(
        field_number("QueryStreamResponse", "last_packet_at_ms"),
        Some(13)
    );
    assert_eq!(
        field_number("QueryStreamResponse", "packet_count"),
        Some(14)
    );
    assert_eq!(
        field_number("QueryStreamResponse", "input_idle_timeout_ms"),
        Some(15)
    );
    assert_eq!(
        field_number("QueryStreamResponse", "input_observed"),
        Some(16)
    );
    assert_eq!(
        field_number("GetPlaybackEndpointsResponse", "outputs"),
        Some(2)
    );
    assert_eq!(field_number("OutputInfo", "output_id"), Some(1));
    assert_eq!(field_number("OutputInfo", "state"), Some(5));
    assert_eq!(field_number("OutputInfo", "subscription_id"), Some(6));
    assert_eq!(field_number("OutputInfo", "video_codec"), Some(7));
    assert_eq!(field_number("OutputInfo", "audio_codec"), Some(8));
    assert_eq!(field_number("OutputInfo", "mime_codec"), Some(9));
    assert_eq!(field_number("OutputInfo", "source_audio_state"), Some(11));
    assert_eq!(field_number("OutputInfo", "output_audio_mode"), Some(12));
    assert_eq!(field_number("OutputInfo", "generation"), Some(17));
    assert_eq!(
        field_number("QueryStreamResponse", "source_audio_state"),
        Some(28)
    );
    assert_eq!(
        field_number("QueryStreamResponse", "output_audio_mode"),
        Some(29)
    );
    assert_eq!(
        field_number("QueryStreamResponse", "output_generation"),
        Some(34)
    );
    assert_eq!(
        field_number("StreamJsonRequest", "subscription_id"),
        Some(2)
    );
}

#[test]
fn avai_multisource_task_contract_is_additive_and_typed() {
    let descriptor = descriptor();
    let common = descriptor_file(&descriptor, "gmv.common.v1");
    let endpoint = descriptor_message(common, "DataEndpoint");
    assert_eq!(descriptor_field_number(endpoint, "uri"), Some(2));
    assert_eq!(descriptor_field_number(endpoint, "capabilities"), Some(3));
    let grant = descriptor_message(common, "AccessGrant");
    assert_eq!(descriptor_field_number(grant, "expected_consumer"), Some(2));
    assert_eq!(descriptor_field_number(grant, "endpoints"), Some(5));
    assert_eq!(descriptor_field_number(grant, "proof"), Some(6));

    let avai = descriptor_file(&descriptor, "gmv.avai.v1");
    let model_ref = descriptor_message(avai, "ModelRef");
    for (field, number) in [
        ("model_id", 1),
        ("version", 2),
        ("runtime", 3),
        ("revision", 4),
    ] {
        assert_eq!(descriptor_field_number(model_ref, field), Some(number));
    }
    let create = descriptor_message(avai, "CreateTaskRequest");
    for (field, number) in [
        ("capability", 7),
        ("requested_model", 8),
        ("source", 9),
        ("domain_config", 10),
        ("deadline_epoch_ms", 11),
    ] {
        assert_eq!(descriptor_field_number(create, field), Some(number));
    }
    let source = descriptor_message(avai, "SourceSpec");
    assert_eq!(source.oneof_decl.len(), 1);
    for (field, number) in [("owned_image", 1), ("image_url", 2), ("stream_frame", 3)] {
        let field = source
            .field
            .iter()
            .find(|item| item.name.as_deref() == Some(field))
            .unwrap();
        assert_eq!(field.number, Some(number));
        assert_eq!(field.oneof_index, Some(0));
    }
    let result = descriptor_message(avai, "AiTaskResult");
    for (field, number) in [
        ("output", 1),
        ("actual_model", 2),
        ("evidence", 3),
        ("completed_at_epoch_ms", 4),
        ("semantic_output", 5),
    ] {
        assert_eq!(descriptor_field_number(result, field), Some(number));
    }
    let query = descriptor_message(avai, "QueryTaskResponse");
    for (message, field, number) in [
        (create, "task_type", 3),
        (create, "payload", 6),
        (query, "result", 3),
    ] {
        assert!(descriptor_field_number(message, field).is_none());
        assert!(message.reserved_name.iter().any(|name| name == field));
        assert!(
            message
                .reserved_range
                .iter()
                .any(|range| range.start() <= number && number < range.end())
        );
    }
    assert_eq!(descriptor_field_number(query, "typed_result"), Some(5));
    let prepare_upload = descriptor_message(avai, "PrepareImageUploadRequest");
    assert_eq!(
        descriptor_field_number(prepare_upload, "expected_avai"),
        Some(2)
    );
    assert_eq!(
        descriptor_field_number(prepare_upload, "deadline_epoch_ms"),
        Some(6)
    );
    let upload_ticket = descriptor_message(avai, "ImageUploadTicket");
    assert_eq!(descriptor_field_number(upload_ticket, "endpoint"), Some(2));
    assert_eq!(descriptor_field_number(upload_ticket, "proof"), Some(3));
    let finalize_upload = descriptor_message(avai, "FinalizeImageUploadResponse");
    assert_eq!(descriptor_field_number(finalize_upload, "source"), Some(1));

    let session = descriptor_file(&descriptor, "gmv.session.v1");
    let service = session
        .service
        .iter()
        .find(|service| service.name.as_deref() == Some("SessionControl"))
        .unwrap();
    assert!(
        service
            .method
            .iter()
            .any(|method| method.name.as_deref() == Some("IssueGbChannelImageSourceAccess"))
    );
    let request = descriptor_message(session, "IssueGbChannelImageSourceAccessRequest");
    assert_eq!(
        descriptor_field_number(request, "expected_consumer"),
        Some(5)
    );
    assert_eq!(
        descriptor_field_number(request, "deadline_epoch_ms"),
        Some(7)
    );
    let response = descriptor_message(session, "IssueGbChannelImageSourceAccessResponse");
    assert_eq!(descriptor_field_number(response, "access"), Some(1));
    assert_eq!(descriptor_field_number(response, "error"), Some(6));
    let read_request = descriptor_message(session, "ReadGrantedImageRequest");
    assert_eq!(descriptor_field_number(read_request, "grant_id"), Some(1));
    assert_eq!(descriptor_field_number(read_request, "proof"), Some(2));
    assert_eq!(descriptor_field_number(read_request, "image_id"), Some(3));
    let read_response = descriptor_message(session, "ReadGrantedImageResponse");
    assert_eq!(descriptor_field_number(read_response, "image"), Some(1));
    assert_eq!(descriptor_field_number(read_response, "error"), Some(4));
}

#[test]
fn model_ref_roundtrips_exact_revision() {
    let current = gmv_protocol::avai::v1::ModelRef {
        model_id: "model-a".to_string(),
        version: "1".to_string(),
        runtime: "fake".to_string(),
        revision: "rev-a".to_string(),
    };
    assert_eq!(
        gmv_protocol::avai::v1::ModelRef::decode(current.encode_to_vec().as_slice()).unwrap(),
        current
    );
}

#[test]
fn stream_receive_allocation_contract_is_additive() {
    let descriptor = descriptor();
    let stream = descriptor
        .file
        .iter()
        .find(|file| file.package.as_deref() == Some("gmv.stream.v1"))
        .unwrap();
    let message = |name: &str| {
        stream
            .message_type
            .iter()
            .find(|message| message.name.as_deref() == Some(name))
            .unwrap()
    };
    let field = |message_name: &str, field_name: &str| {
        message(message_name)
            .field
            .iter()
            .find(|field| field.name.as_deref() == Some(field_name))
            .unwrap()
    };

    for (name, number) in [
        ("operation", 1),
        ("stream_id", 2),
        ("route_id", 3),
        ("lease_id", 4),
        ("expected_stream", 5),
        ("preferred_endpoints", 6),
        ("constraints", 7),
        ("reservation_ttl_ms", 8),
        ("media_transport", 9),
    ] {
        assert_eq!(field("StartReceiveRequest", name).number, Some(number));
    }
    assert_eq!(
        field("StartReceiveResponse", "receive_endpoints").number,
        Some(3)
    );
    assert_eq!(
        field("StartReceiveResponse", "receive_endpoints")
            .type_name
            .as_deref(),
        Some(".gmv.common.v1.Endpoint")
    );
}

#[test]
fn session_broadcast_parent_and_leg_contract_is_stable() {
    let descriptor = descriptor();
    let session = descriptor
        .file
        .iter()
        .find(|file| file.package.as_deref() == Some("gmv.session.v1"))
        .unwrap();
    let field_number = |message_name: &str, field_name: &str| {
        session
            .message_type
            .iter()
            .find(|message| message.name.as_deref() == Some(message_name))
            .unwrap()
            .field
            .iter()
            .find(|field| field.name.as_deref() == Some(field_name))
            .unwrap()
            .number
    };

    for (name, number) in [
        ("broadcast_id", 18),
        ("broadcast_leg_id", 19),
        ("expected_stream_node_id", 20),
    ] {
        assert_eq!(field_number("StartDeviceStreamRequest", name), Some(number));
    }
    assert_eq!(
        field_number("DeviceStreamResponse", "broadcast_profile"),
        Some(12)
    );
}

#[test]
fn node_capability_and_allocated_endpoint_use_distinct_contract_paths() {
    let descriptor = descriptor();
    let guard_messages = descriptor
        .file
        .iter()
        .filter(|file| file.package.as_deref() == Some("gmv.guard.v1"))
        .flat_map(|file| file.message_type.iter())
        .collect::<Vec<_>>();
    let register_endpoints = guard_messages
        .iter()
        .find(|message| message.name.as_deref() == Some("RegisterNodeRequest"))
        .unwrap()
        .field
        .iter()
        .find(|field| field.name.as_deref() == Some("endpoints"))
        .unwrap();
    let allocate_endpoints = guard_messages
        .iter()
        .find(|message| message.name.as_deref() == Some("AllocateStreamResponse"))
        .unwrap()
        .field
        .iter()
        .find(|field| field.name.as_deref() == Some("endpoints"))
        .unwrap();

    assert_eq!(register_endpoints.number, Some(4));
    assert_eq!(allocate_endpoints.number, Some(4));
    assert_eq!(
        register_endpoints.type_name.as_deref(),
        Some(".gmv.common.v1.Endpoint")
    );
    assert_eq!(
        allocate_endpoints.type_name.as_deref(),
        Some(".gmv.common.v1.Endpoint")
    );
}

#[test]
fn start_receive_request_is_wire_compatible_with_legacy_callers() {
    let legacy = LegacyStartReceiveRequest {
        operation: Some(gmv_protocol::common::v1::OperationRef {
            operation_id: "operation-1".to_string(),
            idempotency_key: "idempotency-1".to_string(),
        }),
        stream_id: "stream-1".to_string(),
        route_id: "route-1".to_string(),
        lease_id: "lease-1".to_string(),
        expected_stream: Some(gmv_protocol::common::v1::NodeIdentity {
            node_id: "stream-node-1".to_string(),
            instance_id: "instance-1".to_string(),
            kind: gmv_protocol::common::v1::NodeKind::Stream.into(),
        }),
        preferred_endpoints: Vec::new(),
    };

    let decoded =
        gmv_protocol::stream::v1::StartReceiveRequest::decode(legacy.encode_to_vec().as_slice())
            .unwrap();
    assert_eq!(decoded.stream_id, legacy.stream_id);
    assert_eq!(decoded.route_id, legacy.route_id);
    assert_eq!(decoded.lease_id, legacy.lease_id);
    assert!(decoded.constraints.is_empty());
    assert_eq!(decoded.reservation_ttl_ms, 0);

    let mut constraints = HashMap::new();
    constraints.insert("transport".to_string(), "tcp_passive".to_string());
    let current = gmv_protocol::stream::v1::StartReceiveRequest {
        operation: legacy.operation.clone(),
        stream_id: legacy.stream_id.clone(),
        route_id: legacy.route_id.clone(),
        lease_id: legacy.lease_id.clone(),
        expected_stream: legacy.expected_stream.clone(),
        preferred_endpoints: legacy.preferred_endpoints.clone(),
        constraints,
        reservation_ttl_ms: 30_000,
        media_transport: gmv_protocol::stream::v1::MediaTransport::TcpPassive as i32,
    };
    let decoded_legacy =
        LegacyStartReceiveRequest::decode(current.encode_to_vec().as_slice()).unwrap();
    assert_eq!(decoded_legacy.stream_id, current.stream_id);
    assert_eq!(decoded_legacy.route_id, current.route_id);
    assert_eq!(decoded_legacy.lease_id, current.lease_id);
}

#[test]
fn avai_local_model_management_is_typed_bounded_and_not_public_avai_control() {
    let descriptor = descriptor();
    let file = descriptor_file(&descriptor, "gmv.avai.model_management.v1");
    let service = file
        .service
        .iter()
        .find(|service| service.name.as_deref() == Some("AvaiModelManagement"))
        .unwrap();
    assert_eq!(
        service
            .method
            .iter()
            .filter_map(|method| method.name.as_deref())
            .collect::<Vec<_>>(),
        [
            "GetManagementCapabilities",
            "QueryExecutionEnvironment",
            "ListModels",
            "InspectModel",
            "ImportStagedModel",
            "PreloadModel",
            "ActivateModel",
            "RollbackModel",
            "UnloadModel",
        ]
    );

    for request_name in [
        "ImportStagedModelRequest",
        "PreloadModelRequest",
        "ActivateModelRequest",
        "RollbackModelRequest",
        "UnloadModelRequest",
    ] {
        let request = descriptor_message(file, request_name);
        assert_eq!(descriptor_field_number(request, "operation"), Some(1));
        assert_eq!(
            descriptor_field_number(request, "deadline_epoch_ms"),
            Some(2)
        );
    }
    let import = descriptor_message(file, "ImportStagedModelRequest");
    assert_eq!(descriptor_field_number(import, "stage_id"), Some(3));
    assert_eq!(
        descriptor_field_number(import, "expected_manifest_sha256"),
        Some(5)
    );
    assert_eq!(descriptor_field_number(import, "correlation"), Some(6));
    assert_eq!(
        descriptor_field_number(import, "expected_selector"),
        Some(7)
    );
    assert_eq!(
        descriptor_field_number(
            descriptor_message(file, "GetManagementCapabilitiesResponse"),
            "exact_model_import_contract_version"
        ),
        Some(1)
    );
    assert_eq!(
        descriptor_field_number(
            descriptor_message(file, "GetManagementCapabilitiesResponse"),
            "exact_model_observation_contract_version"
        ),
        Some(2)
    );
    let snapshot = descriptor_message(file, "ModelSnapshot");
    assert_eq!(
        descriptor_field_number(snapshot, "selected_variant"),
        Some(15)
    );
    assert_eq!(
        descriptor_field_number(snapshot, "active_bindings"),
        Some(16)
    );
    assert_eq!(
        descriptor_field_number(snapshot, "previous_bindings"),
        Some(17)
    );

    let current = gmv_protocol::avai::model_management::v1::ImportStagedModelRequest {
        operation: None,
        deadline_epoch_ms: 42,
        stage_id: "stage-1".into(),
        expected_identity: None,
        expected_manifest_sha256: "ab".repeat(32),
        correlation: Some(gmv_protocol::common::v1::ModelDeliveryCorrelation {
            deployment_id: "deployment-1".into(),
            target_ordinal: 1,
            installation_id: "installation-1".into(),
            host_id: "host-1".into(),
            component_id: "avai-1".into(),
            assignment_id: "assignment-1".into(),
        }),
        expected_selector: Some(gmv_protocol::common::v1::ModelVariantSelector {
            runtime: "onnx-cpu".into(),
            runtime_contract_version: 1,
            architecture: "x86_64".into(),
            accelerator: "cpu".into(),
        }),
    };
    assert_eq!(
        gmv_protocol::avai::model_management::v1::ImportStagedModelRequest::decode(
            current.encode_to_vec().as_slice()
        )
        .unwrap(),
        current
    );

    let forbidden = [
        "path",
        "url",
        "shell",
        "argv",
        "command",
        "executable",
        "unit",
        "script",
        "hook",
        "drain",
        "readiness",
        "probe",
    ];
    for message in &file.message_type {
        for field in &message.field {
            let name = field
                .name
                .as_deref()
                .unwrap_or_default()
                .to_ascii_lowercase();
            assert!(
                !forbidden.iter().any(|word| name.contains(word)),
                "forbidden local model-management authority field {name}"
            );
        }
    }

    let public_avai = descriptor_file(&descriptor, "gmv.avai.v1");
    let public_service = public_avai
        .service
        .iter()
        .find(|service| service.name.as_deref() == Some("AvaiControl"))
        .unwrap();
    let public_methods = public_service
        .method
        .iter()
        .filter_map(|method| method.name.as_deref())
        .collect::<Vec<_>>();
    for forbidden_method in [
        "ListModels",
        "InspectModel",
        "ImportStagedModel",
        "PreloadModel",
        "ActivateModel",
        "RollbackModel",
        "UnloadModel",
    ] {
        assert!(!public_methods.contains(&forbidden_method));
    }
}

#[test]
fn capability_preview_and_task_evidence_use_distinct_wire_fields() {
    let descriptor = descriptor();
    let center = descriptor_file(&descriptor, "gmv.center_agent.v1");
    let avai = descriptor_file(&descriptor, "gmv.avai.v1");
    for (file, message, field, tag) in [
        (center, "CapabilityRequest", "confirm_digest", 7),
        (center, "CapabilityDecision", "offer", 5),
        (center, "CapabilityOffer", "component_id", 15),
        (avai, "QueryCapabilitiesResponse", "image_inputs", 3),
        (avai, "QueryTaskResponse", "bound_model", 6),
        (avai, "QueryTaskResponse", "elapsed_ms", 7),
        (avai, "QueryTaskResponse", "route_id", 8),
    ] {
        assert_eq!(
            descriptor_field_number(descriptor_message(file, message), field),
            Some(tag)
        );
    }
}

#[test]
fn live_video_wire_keeps_single_frame_and_video_modes_separate() {
    use gmv_protocol::{
        avai::v1::{SourceSpec, StreamFrameRef, source_spec::Source},
        stream::v1::{FrameDemand, LiveStreamRef, VideoInputMode},
    };

    let descriptors = descriptor();
    let avai = descriptor_file(&descriptors, "gmv.avai.v1");
    let task_state = avai
        .enum_type
        .iter()
        .find(|node| node.name.as_deref() == Some("AiTaskState"))
        .unwrap();
    for (suffix, tag) in [("CANCELLED", 5), ("CANCELLING", 6), ("RELEASING", 7)] {
        let name = format!("AI_TASK_STATE_{suffix}");
        assert!(
            task_state
                .value
                .iter()
                .any(|value| value.name.as_deref() == Some(&name) && value.number == Some(tag))
        );
    }
    let service = avai
        .service
        .iter()
        .find(|service| service.name.as_deref() == Some("AvaiControl"))
        .unwrap();
    for name in ["FenceVideoTaskSubmission", "ConfirmVideoTaskRelease"] {
        assert!(service.method.iter().any(|method| {
            method.name.as_deref() == Some(name)
                && method.input_type.as_deref() == Some(".gmv.avai.v1.VideoTaskCoordinationRequest")
        }));
    }
    let source = descriptor_message(avai, "SourceSpec");
    assert_eq!(descriptor_field_number(source, "stream_frame"), Some(3));
    assert_eq!(descriptor_field_number(source, "live_stream"), Some(4));
    let stream = descriptors
        .file
        .iter()
        .find(|file| file.name.as_deref() == Some("stream/v1/analysis.proto"))
        .unwrap();
    let subscription = descriptor_message(stream, "FrameSubscription");
    assert_eq!(descriptor_field_number(subscription, "revoked"), Some(7));
    let rpc = stream
        .service
        .iter()
        .find(|service| service.name.as_deref() == Some("FrameConsumer"))
        .unwrap();
    assert!(rpc.method.iter().any(|method| {
        method.name.as_deref() == Some("RevokeFrameAuthorization")
            && method.input_type.as_deref() == Some(".gmv.stream.v1.AuthorizeFramesRequest")
    }));
    assert!(rpc.method.iter().any(|method| {
        method.name.as_deref() == Some("WatchFrames") && method.server_streaming == Some(true)
    }));

    let single = SourceSpec {
        source: Some(Source::StreamFrame(StreamFrameRef::default())),
    };
    assert_eq!(single.encode_to_vec(), [0x1a, 0]);
    for value in [1, 2, 71] {
        let live = SourceSpec {
            source: Some(Source::LiveStream(LiveStreamRef {
                version: 1,
                demand: Some(FrameDemand {
                    mode: value,
                    ..Default::default()
                }),
                ..Default::default()
            })),
        };
        assert_eq!(
            SourceSpec::decode(live.encode_to_vec().as_slice()).unwrap(),
            live
        );
    }
    assert_eq!(VideoInputMode::EncodedAccessUnits as i32, 1);
    assert_eq!(VideoInputMode::DecodedFrames as i32, 2);
    assert!(VideoInputMode::try_from(71).is_err());
}

#[test]
fn rtc_descriptions_stay_on_dedicated_exchange() {
    use gmv_protocol::stream::v1::{RtcAction, RtcRequest};
    let files = descriptor();
    let file = files
        .file
        .iter()
        .find(|f| f.name() == "stream/v1/control.proto")
        .unwrap();
    let rtc = file
        .service
        .iter()
        .find(|s| s.name() == "RtcPreview")
        .unwrap();
    assert_eq!(rtc.method.len(), 2);
    assert_eq!(rtc.method[0].name(), "Exchange");
    assert_eq!(rtc.method[1].name(), "Snapshot");
    let fields = descriptor_message(file, "RtcOutputSnapshot")
        .field
        .iter()
        .map(|f| f.name())
        .collect::<Vec<_>>();
    assert_eq!(
        fields,
        [
            "output_id",
            "input_generation",
            "negotiation",
            "connected",
            "video_packets",
            "audio_packets",
            "observed_at_ms",
            "expires_at_ms",
            "event_sequence"
        ]
    );
    assert_eq!(
        descriptor_message(file, "RtcTransportEvent")
            .field
            .iter()
            .map(|f| f.name())
            .collect::<Vec<_>>(),
        [
            "stream_id",
            "subscription_id",
            "peer_id",
            "output",
            "rtt_ms",
            "loss_per_mille",
            "media_bytes"
        ]
    );
    for (message, field, number) in [
        ("RtcRequest", "offer", 8),
        ("RtcRequest", "owner_digest", 5),
        ("RtcReply", "answer", 4),
        ("RtcReply", "audio_codec", 10),
        ("RtcReply", "audio_clock", 11),
    ] {
        assert_eq!(
            descriptor_field_number(descriptor_message(file, message), field),
            Some(number)
        );
    }
    let request = RtcRequest {
        action: 99,
        ..Default::default()
    };
    assert!(
        RtcAction::try_from(
            RtcRequest::decode(request.encode_to_vec().as_slice())
                .unwrap()
                .action
        )
        .is_err()
    );
    assert!(
        descriptor_message(file, "OutputInfo")
            .field
            .iter()
            .all(|f| !matches!(f.name(), "offer" | "answer" | "candidate"))
    );
}

#[test]
fn publish_control_is_separate_and_binds_only_logical_identities() {
    let d = descriptor();
    let file = d
        .file
        .iter()
        .find(|f| f.name() == "stream/v1/control.proto")
        .unwrap();
    let service = file
        .service
        .iter()
        .find(|s| s.name() == "PublishControl")
        .unwrap();
    for (name, request) in [
        ("ReservePublish", "PublishBinding"),
        ("QueryPublish", "PublishKey"),
        ("ClosePublish", "PublishBinding"),
        ("PublishOutput", "PublishOutputRequest"),
        ("RenewPublish", "PublishRenewal"),
    ] {
        let m = service.method.iter().find(|m| m.name() == name).unwrap();
        assert_eq!(m.input_type(), format!(".gmv.stream.v1.{request}"));
        assert_eq!(m.output_type(), ".gmv.stream.v1.PublishSnapshot");
        assert!(
            !file
                .service
                .iter()
                .filter(|s| s.name() == "StreamControl")
                .flat_map(|s| &s.method)
                .any(|m| m.name() == name)
        );
    }
    for (name, fields) in [
        (
            "PublishKey",
            &["publish_id", "target_id", "receiver", "owner_digest"][..],
        ),
        (
            "PublishBinding",
            &[
                "key",
                "publisher",
                "source_id",
                "media_profile",
                "source_generation",
                "expires_at_ms",
            ][..],
        ),
        ("PublishOffer", &["binding", "negotiation", "offer"][..]),
        (
            "PublishAnswer",
            &["publish_id", "negotiation", "answer"][..],
        ),
        (
            "PublishOutputRequest",
            &[
                "binding",
                "stream_id",
                "subscription_id",
                "negotiation",
                "action",
                "subscription_expires_at_ms",
                "renew_until_ms",
            ][..],
        ),
        (
            "PublishRenewal",
            &["binding", "negotiation", "renew_until_ms"][..],
        ),
        (
            "PublishSnapshot",
            &["binding", "state", "observed_at_ms", "media"][..],
        ),
    ] {
        let message = descriptor_message(file, name);
        assert_eq!(message.field.len(), fields.len());
        for (i, field) in fields.iter().enumerate() {
            assert_eq!(descriptor_field_number(message, field), Some(i as i32 + 1));
        }
    }
    let ingress = file
        .service
        .iter()
        .find(|svc| svc.name() == "PublishIngress")
        .unwrap();
    assert_eq!(ingress.method.len(), 2);
    assert_eq!(
        ingress.method[1].input_type(),
        ".gmv.stream.v1.PublishCheck"
    );
    assert_eq!(
        ingress.method[1].output_type(),
        ".gmv.stream.v1.PublishPermit"
    );
    assert_eq!(
        ingress.method[0].input_type(),
        ".gmv.stream.v1.PublishOffer"
    );
    assert_eq!(
        ingress.method[0].output_type(),
        ".gmv.stream.v1.PublishAnswer"
    );
    for (i, action) in ["UNSPECIFIED", "START", "STOP", "INSPECT", "RENEW"]
        .iter()
        .enumerate()
    {
        assert_eq!(
            descriptor_enum_value_number(
                file,
                "PublishOutputAction",
                &format!("PUBLISH_OUTPUT_ACTION_{action}")
            ),
            Some(i as i32)
        );
    }
    for (i, state) in ["UNSPECIFIED", "RESERVED", "CLOSED", "EXPIRED"]
        .iter()
        .enumerate()
    {
        assert_eq!(
            descriptor_enum_value_number(file, "PublishState", &format!("PUBLISH_STATE_{state}")),
            Some(i as i32)
        );
    }
}
