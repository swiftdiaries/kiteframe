use serde::Deserialize;
use serde_json::{Value, json};

use kiteframe::{
    AGENT_RUNTIME_UNAVAILABLE, ApplicationCommand, ApplicationResult, ApplicationSession,
    AuthenticatedConnection, ConnectorRole, ContextArtifactContent, ContextBundle,
    ContextBundleArtifact, ContextBundleError, ContextBundleLimits, ContextTruncation,
    IdempotencyKey, PermissionChoice, PermissionRequestId, PermissionResponseContext, PrincipalId,
    ProtocolAdapter, ProtocolConnection, ProtocolError, ProtocolNegotiation, RunId, SessionId,
    SessionView, TransportKind, V1Adapter, canonical_sha256,
};
use uuid::Uuid;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct V1Fixture {
    initialize: Value,
    session_new: Value,
    session_load: Value,
    session_new_response: Value,
    session_load_response: Value,
    published_response: Value,
    completed_run_response: Value,
    failed_run_response: Value,
    permission: Value,
    permission_response: Value,
    extensions: Vec<ExtensionFixture>,
}

#[derive(Deserialize)]
struct ExtensionFixture {
    jsonrpc: String,
    id: u64,
    method: String,
    params: Value,
    kind: String,
    command: Value,
}

fn v1_fixture() -> V1Fixture {
    serde_json::from_str(include_str!("fixtures/acp/v1.json")).expect("valid v1 fixture")
}

fn message_params(message: Value, expected_method: &str) -> Value {
    assert_eq!(message["jsonrpc"], "2.0");
    assert_eq!(message["method"], expected_method);
    assert!(message["id"].is_number());
    message["params"].clone()
}

#[test]
fn v1_golden_messages_use_sdk_types_and_only_v1_lifecycle() {
    let fixture = v1_fixture();
    let adapter = V1Adapter;

    let response = adapter
        .initialize(message_params(fixture.initialize, "initialize"))
        .expect("initialize v1");
    assert_eq!(response["protocolVersion"], 1);
    assert_eq!(response["agentCapabilities"]["loadSession"], true);
    assert_eq!(response["_meta"]["future.trace"]["id"], "trace-v1");

    assert!(matches!(
        adapter.decode_session(
            "session/new",
            message_params(fixture.session_new, "session/new")
        ),
        Ok(ApplicationCommand::NewSession(_))
    ));
    assert!(matches!(
        adapter.decode_session(
            "session/load",
            message_params(fixture.session_load, "session/load")
        ),
        Ok(ApplicationCommand::ResumeSession(_))
    ));
    assert!(matches!(
        adapter.decode_session("session/list", json!({})),
        Err(ProtocolError::UnsupportedMethod(_))
    ));
    assert!(matches!(
        adapter.decode_session("session/close", json!({})),
        Err(ProtocolError::UnsupportedMethod(_))
    ));

    let permission = adapter
        .decode_permission(message_params(
            fixture.permission,
            "session/request_permission",
        ))
        .expect("v1 tool-call permission");
    let permission = serde_json::to_value(permission).expect("serialize permission");
    assert_eq!(permission["toolCall"]["toolCallId"], "call-1");
    assert_eq!(permission["_meta"]["future.permission"][1], 1);
}

#[test]
fn v1_session_mcp_configuration_stays_connection_local() {
    let command = V1Adapter
        .decode_session(
            "session/new",
            json!({
                "cwd": "/tmp/kiteframe-mcp",
                "mcpServers": [{
                    "type": "http",
                    "name": "docs",
                    "url": "http://127.0.0.1:3010/mcp",
                    "headers": [{"name": "Authorization", "value": "Bearer ephemeral"}]
                }]
            }),
        )
        .expect("standard ACP MCP declaration is accepted");
    let ApplicationCommand::NewSession(session) = command else {
        panic!("expected session command");
    };
    assert_eq!(session.mcp_servers.len(), 1);
    assert!(matches!(
        &session.mcp_servers[0],
        kiteframe::McpServerConfig::StreamableHttp { alias, headers, .. }
            if alias == "docs" && headers.len() == 1
    ));
}

fn fixture_application_session(cwd: &str) -> ApplicationSession {
    ApplicationSession {
        view: SessionView {
            id: SessionId::new(Uuid::parse_str("019ff3d8-9d86-7de0-9070-0f0185d5f413").unwrap()),
            principal: PrincipalId::new("fixture-principal").unwrap(),
            policy_revision: kiteframe::PolicyRevision::new(0),
            current_catalog_epoch: None,
            mcp_attached: false,
        },
        working_directory: cwd.to_owned(),
    }
}

fn accepted_task_fixture() -> kiteframe::AcceptedUserTask {
    let request: kiteframe::SubmitUserTask =
        serde_json::from_str(include_str!("fixtures/task/babysit_pr.submit.json")).unwrap();
    kiteframe::AcceptedUserTask {
        id: kiteframe::UserTaskId::new(
            Uuid::parse_str("019ff3d8-9d86-7de0-9070-0f0185d5f417").unwrap(),
        ),
        session_id: request.session_id,
        principal: PrincipalId::new("user_456").unwrap(),
        definition: kiteframe::PublishedDefinition {
            id: Uuid::parse_str("019ff3d8-9d86-7de0-9070-0f0185d5f416").unwrap(),
            kind: kiteframe::dsl::DefinitionKind::Agent,
            name: request.agent.name,
            version: request.agent.version.unwrap(),
            definition_hash: "sha256:agent-fixture".to_owned(),
        },
        target: request.target,
        preferences: request.preferences,
        goal_digest: request.goal.digest().unwrap(),
        goal: request.goal,
        revision: 0,
        created_at: time::OffsetDateTime::parse(
            "2026-08-18T12:34:56Z",
            &time::format_description::well_known::Rfc3339,
        )
        .unwrap(),
    }
}

fn connector_registration_payload() -> Value {
    json!({
        "connectorId": "review-ingress",
        "idempotencyKey": "register-review-ingress-v1",
        "configuration": {
            "schemaVersion": 1,
            "limits": {
                "maxNormalizedEventBytes": 65536,
                "maxRejectedMetadataBytes": 4096,
                "maxContextRequestBytes": 16384,
                "maxArtifactMetadataBytes": 16384,
                "maxContextBundleBytes": 65536
            },
            "roles": [
                {
                    "kind": "channel",
                    "roleId": "review-change-channel",
                    "eventDefinitions": [{
                        "eventType": "review.pull_request.changed.v1",
                        "dataSchema": {
                            "type": "object",
                            "additionalProperties": false,
                            "required": ["repository", "pullRequest"],
                            "properties": {
                                "repository": {"type": "string"},
                                "pullRequest": {"type": "integer"}
                            }
                        },
                        "maxNormalizedBytes": 16384
                    }]
                },
                {
                    "kind": "context",
                    "roleId": "review-context",
                    "contextDefinitions": [{
                        "evidenceType": "review.thread.v1",
                        "subjectSchema": {
                            "type": "object",
                            "additionalProperties": false,
                            "required": ["repository", "pullRequest"],
                            "properties": {
                                "repository": {"type": "string"},
                                "pullRequest": {"type": "integer"}
                            }
                        },
                        "artifactSchema": {
                            "type": "object",
                            "additionalProperties": false,
                            "required": ["text"],
                            "properties": {"text": {"type": "string"}}
                        }
                    }]
                }
            ],
            "bindings": [{
                "bindingId": "review-change",
                "channelRoleId": "review-change-channel",
                "eventType": "review.pull_request.changed.v1",
                "correlationPaths": ["/repository", "/pullRequest"],
                "taskStart": "disabled"
            }]
        }
    })
}

#[test]
fn connector_registration_is_closed_principal_free_and_adapter_equivalent() {
    let payload = connector_registration_payload();
    let ApplicationCommand::RegisterConnector(v1) =
        V1Adapter::decode_extension("_kiteframe/connector/register", payload.clone())
            .expect("v1 decodes connector registration")
    else {
        panic!("expected connector registration command");
    };
    assert_eq!(v1.connector_id.as_str(), "review-ingress");
    assert_eq!(v1.configuration.roles.len(), 2);
    assert_eq!(v1.configuration.bindings.len(), 1);

    let mut wire_principal = payload.clone();
    wire_principal["principal"] = json!("spoofed-principal");
    assert!(matches!(
        V1Adapter::decode_extension("_kiteframe/connector/register", wire_principal),
        Err(ProtocolError::InvalidPayload(_))
    ));

    let mut open_schema = payload.clone();
    open_schema["configuration"]["roles"][0]["eventDefinitions"][0]["dataSchema"]["unknownKeyword"] =
        json!(true);
    assert!(matches!(
        V1Adapter::decode_extension("_kiteframe/connector/register", open_schema),
        Err(ProtocolError::InvalidPayload(_))
    ));

    let mut zero_version = payload.clone();
    zero_version["configuration"]["roles"][0]["eventDefinitions"][0]["eventType"] =
        json!("review.pull_request.changed.v0");
    zero_version["configuration"]["bindings"][0]["eventType"] =
        json!("review.pull_request.changed.v0");
    assert!(matches!(
        V1Adapter::decode_extension("_kiteframe/connector/register", zero_version),
        Err(ProtocolError::InvalidPayload(_))
    ));

    let mut action = payload.clone();
    action["configuration"]["roles"][0] = json!({
        "kind": "action",
        "roleId": "deferred-actions"
    });
    let action_error = V1Adapter::decode_extension("_kiteframe/connector/register", action)
        .expect_err("Action roles are deferred from Slice 4");
    assert!(matches!(
        action_error,
        ProtocolError::StableApplication {
            code: "connector_action_role_unavailable",
            ..
        }
    ));
    assert_eq!(
        V1Adapter::encode_error(&action_error).data,
        Some(json!({"kiteframe_code": "connector_action_role_unavailable"}))
    );
    assert_eq!(
        V1Adapter
            .encode_extension_result(
                "_kiteframe/connector/register",
                ApplicationResult::ConnectorRegistered(
                    kiteframe::RegisteredConnectorConfiguration {
                        connector_id: kiteframe::ConnectorId::new("review-ingress").unwrap(),
                        version: 3,
                        configuration_digest: "e3b0c44298fc1c149afbf4c8996fb924".to_owned(),
                    }
                ),
            )
            .unwrap(),
        json!({
            "connectorId": "review-ingress",
            "version": 3,
            "configurationDigest": "e3b0c44298fc1c149afbf4c8996fb924"
        })
    );

    #[cfg(feature = "acp-v2")]
    {
        use kiteframe::V2Adapter;

        let ApplicationCommand::RegisterConnector(v2) = V2Adapter::new(true)
            .decode_extension("_kiteframe/connector/register", payload.clone())
            .expect("v2 decodes connector registration")
        else {
            panic!("expected connector registration command");
        };
        assert_eq!(v2, v1);
        assert!(matches!(
            V2Adapter::new(false).decode_extension("_kiteframe/connector/register", payload),
            Err(ProtocolError::V2Disabled)
        ));
        let action_error = V2Adapter::new(true)
            .decode_extension(
                "_kiteframe/connector/register",
                json!({
                    "connectorId": "review-ingress",
                    "idempotencyKey": "register-action",
                    "configuration": {
                        "schemaVersion": 1,
                        "limits": {
                            "maxNormalizedEventBytes": 65536,
                            "maxRejectedMetadataBytes": 4096,
                            "maxContextRequestBytes": 16384,
                            "maxArtifactMetadataBytes": 16384,
                            "maxContextBundleBytes": 65536
                        },
                        "roles": [{"kind": "action", "roleId": "deferred-actions"}],
                        "bindings": []
                    }
                }),
            )
            .expect_err("Action roles are deferred from Slice 4");
        assert!(matches!(
            action_error,
            ProtocolError::StableApplication {
                code: "connector_action_role_unavailable",
                ..
            }
        ));
    }
}

#[test]
fn authenticated_context_registration_accepts_closed_array_artifacts_for_schema_projection() {
    let mut payload = connector_registration_payload();
    let artifact_schema = json!({
        "type": "array",
        "items": {
            "type": "array",
            "items": {
                "type": "object",
                "additionalProperties": false,
                "required": ["id", "text"],
                "properties": {
                    "id": {"type": "integer"},
                    "text": {"type": "string"}
                }
            }
        }
    });
    let mut normalized_schema = artifact_schema.clone();
    normalized_schema["items"]["items"]["name"] = json!("review.thread.v1 artifact[][]");
    payload["configuration"]["roles"][1]["contextDefinitions"][0]["artifactSchema"] =
        artifact_schema.clone();

    #[cfg(feature = "acp-v2")]
    let v2_payload = payload.clone();

    let ApplicationCommand::RegisterConnector(registration) =
        V1Adapter::decode_extension("_kiteframe/connector/register", payload)
            .expect("authenticated registration accepts a closed array artifact schema")
    else {
        panic!("expected connector registration command");
    };
    let ConnectorRole::Context(context) = &registration.configuration.roles[1] else {
        panic!("second role is the registered Context role");
    };
    let schema = context.context_definitions[0].artifact_schema.clone();
    assert_eq!(schema.normalized_json(), normalized_schema);

    #[cfg(feature = "acp-v2")]
    {
        use kiteframe::V2Adapter;

        let ApplicationCommand::RegisterConnector(v2_registration) = V2Adapter::new(true)
            .decode_extension("_kiteframe/connector/register", v2_payload)
            .expect("V2 accepts the equivalent nested closed array registration")
        else {
            panic!("expected connector registration command");
        };
        assert_eq!(v2_registration, registration);
    }

    let content = ContextArtifactContent::Json(json!([
        [
            {"id": 1, "text": "one"},
            {"id": 2, "text": "two"}
        ],
        [{"id": 3, "text": "three"}]
    ]));
    let artifact = ContextBundleArtifact {
        artifact_id: Uuid::nil(),
        evidence_type: "review.thread.v1".to_owned(),
        classification: "internal".to_owned(),
        schema: schema.clone(),
        complete_digest: canonical_sha256(&content).unwrap(),
        content,
    };
    assert!(matches!(
        ContextBundle::materialize(
            artifact.clone(),
            ContextBundleLimits {
                max_input_bytes: 16,
                max_output_bytes: 16_384,
            },
            ContextTruncation::SchemaProjection,
        ),
        Err(ContextBundleError::ContextTooLarge)
    ));
    let full = ContextBundle::materialize(
        artifact.clone(),
        ContextBundleLimits {
            max_input_bytes: 16_384,
            max_output_bytes: 16_384,
        },
        ContextTruncation::Forbidden,
    )
    .expect("registered schema accepts complete structured context");
    let projected = ContextBundle::materialize(
        artifact,
        ContextBundleLimits {
            max_input_bytes: 16_384,
            max_output_bytes: full.byte_len().unwrap() - 20,
        },
        ContextTruncation::SchemaProjection,
    )
    .expect("registered array schema reaches structured projection");
    let ContextArtifactContent::Json(value) = &projected.artifacts[0].content else {
        panic!("projection retains JSON content");
    };
    schema.validate(value).unwrap();
    assert!(value.as_array().unwrap().len() < 2);
}

#[test]
fn authenticated_context_registration_rejects_invalid_arrays_and_replays() {
    let array_schema = json!({"type": "array", "items": {"type": "string"}});
    let mut payload = connector_registration_payload();
    payload["configuration"]["roles"][1]["contextDefinitions"][0]["artifactSchema"] = array_schema;
    let ApplicationCommand::RegisterConnector(first) =
        V1Adapter::decode_extension("_kiteframe/connector/register", payload.clone())
            .expect("closed arrays have a stable public registration request")
    else {
        panic!("expected connector registration command");
    };
    let ApplicationCommand::RegisterConnector(replay) =
        V1Adapter::decode_extension("_kiteframe/connector/register", payload)
            .expect("exact public replay remains valid")
    else {
        panic!("expected connector registration command");
    };
    assert_eq!(
        first.request_digest().unwrap(),
        replay.request_digest().unwrap()
    );

    for invalid_schema in [
        json!({"type": "array"}),
        json!({
            "type": "array",
            "items": {
                "type": "object",
                "additionalProperties": true,
                "required": ["text"],
                "properties": {"text": {"type": "string"}}
            }
        }),
        json!({"type": "array", "items": {"type": "string"}, "maxItems": 1}),
        json!({
            "type": "array",
            "items": {"type": "array"}
        }),
        json!({
            "type": "array",
            "items": {
                "type": "array",
                "items": {"type": "string"},
                "maxItems": 1
            }
        }),
        json!({
            "type": "array",
            "items": {"type": "nullable", "inner": {"type": "string"}}
        }),
    ] {
        let mut invalid = connector_registration_payload();
        invalid["configuration"]["roles"][1]["contextDefinitions"][0]["artifactSchema"] =
            invalid_schema;
        assert!(matches!(
            V1Adapter::decode_extension("_kiteframe/connector/register", invalid),
            Err(ProtocolError::InvalidPayload(_))
        ));
    }
}

#[test]
fn context_resolution_is_closed_principal_free_and_adapter_equivalent() {
    let session_id = Uuid::now_v7();
    let task_id = Uuid::now_v7();
    let command_id = Uuid::now_v7();
    let payload = json!({
        "connectorId": "review-ingress",
        "configurationVersion": 1,
        "contextRoleId": "review-context",
        "sessionId": session_id,
        "taskId": task_id,
        "commandId": command_id,
        "expectedCommandRevision": 0,
        "idempotencyKey": "resolve-review-thread-142",
        "artifact": {
            "metadata": {"text": "review thread summary"},
            "classification": "internal",
            "storageReference": "context/review-thread-142",
            "expiresAt": "2099-01-01T00:00:00Z",
            "sourceDigest": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "derivedDigest": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            "completeDigest": "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc"
        }
    });

    let ApplicationCommand::ResolveContext(v1) =
        V1Adapter::decode_extension("_kiteframe/context/resolve", payload.clone())
            .expect("v1 decodes a context resolution")
    else {
        panic!("expected context resolution command");
    };
    assert_eq!(v1.connector_id.as_str(), "review-ingress");
    assert_eq!(v1.configuration_version, 1);
    assert_eq!(v1.context_role_id, "review-context");
    assert_eq!(v1.session_id.as_uuid(), &session_id);
    assert_eq!(v1.task_id.as_uuid(), &task_id);
    assert_eq!(v1.command_id.as_uuid(), &command_id);
    assert_eq!(
        v1.artifact.storage_reference.as_str(),
        "context/review-thread-142"
    );

    let mut wire_principal = payload.clone();
    wire_principal["principal"] = json!("spoofed-principal");
    assert!(matches!(
        V1Adapter::decode_extension("_kiteframe/context/resolve", wire_principal),
        Err(ProtocolError::InvalidPayload(_))
    ));

    let mut raw_artifact = payload.clone();
    raw_artifact["artifact"]["rawBytes"] = json!("forbidden");
    assert!(matches!(
        V1Adapter::decode_extension("_kiteframe/context/resolve", raw_artifact),
        Err(ProtocolError::InvalidPayload(_))
    ));

    let mut invalid_expiry = payload.clone();
    invalid_expiry["artifact"]["expiresAt"] = json!("2026-19-40T25:61:61Z");
    assert!(matches!(
        V1Adapter::decode_extension("_kiteframe/context/resolve", invalid_expiry),
        Err(ProtocolError::InvalidPayload(_))
    ));

    #[cfg(feature = "acp-v2")]
    {
        use kiteframe::V2Adapter;

        let ApplicationCommand::ResolveContext(v2) = V2Adapter::new(true)
            .decode_extension("_kiteframe/context/resolve", payload.clone())
            .expect("v2 decodes the equivalent context resolution")
        else {
            panic!("expected context resolution command");
        };
        assert_eq!(v2, v1);
        assert!(matches!(
            V2Adapter::new(false).decode_extension("_kiteframe/context/resolve", payload),
            Err(ProtocolError::V2Disabled)
        ));
    }
}

#[test]
fn context_plugin_unavailability_is_closed_bounded_and_adapter_equivalent() {
    let session_id = Uuid::now_v7();
    let task_id = Uuid::now_v7();
    let command_id = Uuid::now_v7();
    let payload = json!({
        "connectorId": "review-ingress",
        "configurationVersion": 1,
        "contextRoleId": "review-context",
        "sessionId": session_id,
        "taskId": task_id,
        "commandId": command_id,
        "expectedCommandRevision": 0,
        "idempotencyKey": "wait-for-review-context",
        "retryAfterSeconds": 30
    });

    let ApplicationCommand::ContextPluginUnavailable(v1) =
        V1Adapter::decode_extension("_kiteframe/context/plugin-unavailable", payload.clone())
            .expect("v1 decodes a bounded plugin wait")
    else {
        panic!("expected context plugin unavailable command");
    };
    assert_eq!(v1.connector_id.as_str(), "review-ingress");
    assert_eq!(v1.context_role_id, "review-context");
    assert_eq!(v1.retry_after_seconds, 30);

    let mut wire_principal = payload.clone();
    wire_principal["principal"] = json!("spoofed-principal");
    assert!(matches!(
        V1Adapter::decode_extension("_kiteframe/context/plugin-unavailable", wire_principal),
        Err(ProtocolError::InvalidPayload(_))
    ));

    let mut over_limit_retry = payload.clone();
    over_limit_retry["retryAfterSeconds"] = json!(301);
    assert!(matches!(
        V1Adapter::decode_extension("_kiteframe/context/plugin-unavailable", over_limit_retry),
        Err(ProtocolError::InvalidPayload(_))
    ));

    assert_eq!(
        V1Adapter
            .encode_extension_result(
                "_kiteframe/context/plugin-unavailable",
                ApplicationResult::ContextPluginWait(kiteframe::ContextPluginWait {
                    wait_id: Uuid::now_v7(),
                    connector_id: v1.connector_id.clone(),
                    configuration_version: v1.configuration_version,
                    context_role_id: v1.context_role_id.clone(),
                    task_id: v1.task_id.clone(),
                    command_id: v1.command_id.clone(),
                    request_digest: v1.request_digest().unwrap(),
                    attempt: 1,
                    retry_after_seconds: v1.retry_after_seconds,
                }),
            )
            .unwrap()["status"],
        "waiting_for_plugin"
    );

    #[cfg(feature = "acp-v2")]
    {
        use kiteframe::V2Adapter;

        let ApplicationCommand::ContextPluginUnavailable(v2) = V2Adapter::new(true)
            .decode_extension("_kiteframe/context/plugin-unavailable", payload.clone())
            .expect("v2 decodes the equivalent bounded plugin wait")
        else {
            panic!("expected context plugin unavailable command");
        };
        assert_eq!(v2, v1);
        assert!(matches!(
            V2Adapter::new(false)
                .decode_extension("_kiteframe/context/plugin-unavailable", payload),
            Err(ProtocolError::V2Disabled)
        ));
    }
}

fn permission_context() -> PermissionResponseContext {
    PermissionResponseContext::new(
        SessionId::new(Uuid::parse_str("019ff3d8-9d86-7de0-9070-0f0185d5f413").unwrap()),
        RunId::new(Uuid::parse_str("019ff3d8-9d86-7de0-9070-0f0185d5f414").unwrap()),
        PermissionRequestId::new(Uuid::parse_str("019ff3d8-9d86-7de0-9070-0f0185d5f415").unwrap()),
        IdempotencyKey::new("permission-response-1").unwrap(),
    )
    .with_option("allow-once", PermissionChoice::AllowOnce)
}

#[test]
fn v1_standard_responses_use_sdk_dtos_and_permission_reaches_core() {
    let fixture = v1_fixture();
    let adapter = V1Adapter;
    assert_eq!(
        adapter
            .encode_session_result(
                "session/new",
                ApplicationResult::Session(fixture_application_session("/tmp/kiteframe-v1")),
            )
            .unwrap(),
        fixture.session_new_response
    );
    assert_eq!(
        adapter
            .encode_session_result(
                "session/load",
                ApplicationResult::Session(fixture_application_session("/tmp/kiteframe-v1")),
            )
            .unwrap(),
        fixture.session_load_response
    );

    let command = adapter
        .decode_permission_response(fixture.permission_response, permission_context())
        .expect("translate standard ACP permission response");
    let ApplicationCommand::ResolvePermission(request) = command else {
        panic!("expected internal permission resolution command");
    };
    assert_eq!(request.session_id, permission_context().session_id);
    assert_eq!(request.run_id, permission_context().run_id);
    assert_eq!(
        request.permission_request_id,
        permission_context().permission_request_id
    );
    assert!(matches!(request.choice, PermissionChoice::AllowOnce));
    assert_eq!(request.idempotency_key.as_str(), "permission-response-1");

    assert_eq!(
        adapter
            .encode_result(ApplicationResult::Published(
                kiteframe::PublishedDefinition {
                    id: Uuid::parse_str("019ff3d8-9d86-7de0-9070-0f0185d5f416").unwrap(),
                    kind: kiteframe::dsl::DefinitionKind::Workflow,
                    name: "support".to_owned(),
                    version: 7,
                    definition_hash: "sha256:fixture".to_owned(),
                }
            ))
            .unwrap(),
        fixture.published_response
    );
    let run = |id: &str, state, revision, output, failure| kiteframe::RunView {
        id: RunId::new(Uuid::parse_str(id).unwrap()),
        session_id: SessionId::new(
            Uuid::parse_str("019ff3d8-9d86-7de0-9070-0f0185d5f413").unwrap(),
        ),
        definition: kiteframe::PublishedDefinition {
            id: Uuid::parse_str("019ff3d8-9d86-7de0-9070-0f0185d5f416").unwrap(),
            kind: kiteframe::dsl::DefinitionKind::Workflow,
            name: "support".to_owned(),
            version: 7,
            definition_hash: "sha256:fixture".to_owned(),
        },
        root_frame_id: kiteframe::FrameId::new(Uuid::now_v7()),
        state,
        revision,
        output,
        failure,
    };
    assert_eq!(
        adapter
            .encode_result(ApplicationResult::Run(run(
                "019ff3d8-9d86-7de0-9070-0f0185d5f415",
                kiteframe::RunState::Completed,
                3,
                Some(json!("The refund was issued.")),
                None,
            )))
            .unwrap(),
        fixture.completed_run_response
    );
    assert_eq!(
        adapter
            .encode_result(ApplicationResult::Run(run(
                "019ff3d8-9d86-7de0-9070-0f0185d5f417",
                kiteframe::RunState::Failed,
                1,
                None,
                Some(json!({"code": "model_turn_limit_exceeded"})),
            )))
            .unwrap(),
        fixture.failed_run_response
    );
    assert!(matches!(
        adapter.encode_result(ApplicationResult::Session(fixture_application_session(
            "/tmp/kiteframe-v1"
        ))),
        Err(ProtocolError::UnexpectedResult(_))
    ));
}

#[test]
fn protocol_negotiation_is_owned_by_the_connection() {
    let connection = ProtocolConnection::new(
        AuthenticatedConnection {
            principal: PrincipalId::new("fixture-principal").unwrap(),
            transport: TransportKind::Stdio,
        },
        false,
    );
    let fixture = v1_fixture();
    let response = connection
        .initialize(message_params(fixture.initialize, "initialize"))
        .expect("connection initialize");
    assert_eq!(response["protocolVersion"], 1);
    assert_eq!(
        connection.negotiated_protocol(),
        Some(kiteframe::NegotiatedProtocol::V1)
    );
    assert!(matches!(
        connection.initialize(json!({
            "protocolVersion": 1,
            "clientCapabilities": {},
            "clientInfo": { "name": "again", "version": "1" }
        })),
        Err(ProtocolError::AlreadyNegotiated)
    ));
}

#[test]
fn every_advertised_extension_maps_to_one_application_command() {
    let fixture = v1_fixture();
    let adapter = V1Adapter;

    for extension in fixture.extensions {
        assert_eq!(extension.jsonrpc, "2.0");
        assert!(extension.id >= 10);
        let command = adapter
            .decode_extension(&extension.method, extension.params)
            .unwrap_or_else(|error| panic!("{}: {error}", extension.method));
        let actual = command_kind(&command);
        assert_eq!(actual, extension.kind);
        assert_eq!(command_snapshot(&command), extension.command);
    }
}

#[test]
fn publication_methods_bind_their_expected_definition_kind() {
    let source = "agent babysit() -> string {}";
    let ApplicationCommand::Publish(legacy) =
        V1Adapter::decode_extension("_kiteframe/workflow/publish", json!({"source": source}))
            .unwrap()
    else {
        panic!("expected legacy publication command");
    };
    assert_eq!(
        legacy.expected_kind,
        Some(kiteframe::dsl::DefinitionKind::Workflow)
    );

    let ApplicationCommand::Publish(generic) =
        V1Adapter::decode_extension("_kiteframe/definition/publish", json!({"source": source}))
            .unwrap()
    else {
        panic!("expected generic publication command");
    };
    assert_eq!(generic.expected_kind, None);

    #[cfg(feature = "acp-v2")]
    {
        use kiteframe::V2Adapter;

        let ApplicationCommand::Publish(legacy) = V2Adapter::new(true)
            .decode_extension("_kiteframe/workflow/publish", json!({"source": source}))
            .unwrap()
        else {
            panic!("expected v2 legacy publication command");
        };
        assert_eq!(
            legacy.expected_kind,
            Some(kiteframe::dsl::DefinitionKind::Workflow)
        );
        let ApplicationCommand::Publish(generic) = V2Adapter::new(true)
            .decode_extension("_kiteframe/definition/publish", json!({"source": source}))
            .unwrap()
        else {
            panic!("expected v2 generic publication command");
        };
        assert_eq!(generic.expected_kind, None);
    }
}

#[test]
fn task_submission_decodes_without_a_wire_principal() {
    let payload: Value =
        serde_json::from_str(include_str!("fixtures/task/babysit_pr.submit.json")).unwrap();
    let ApplicationCommand::SubmitTask(v1_request) =
        V1Adapter::decode_extension("_kiteframe/task/submit", payload.clone()).unwrap()
    else {
        panic!("expected v1 SubmitTask");
    };
    assert_eq!(v1_request.agent.name, "babysit_pr");
    assert_eq!(v1_request.goal.version, 1);

    #[cfg(feature = "acp-v2")]
    {
        use kiteframe::V2Adapter;

        let ApplicationCommand::SubmitTask(v2_request) = V2Adapter::new(true)
            .decode_extension("_kiteframe/task/submit", payload.clone())
            .unwrap()
        else {
            panic!("expected v2 SubmitTask");
        };
        assert_eq!(v2_request, v1_request);
    }

    let mut invalid = payload;
    invalid
        .as_object_mut()
        .unwrap()
        .insert("principal".to_owned(), json!("spoofed-user"));
    assert!(matches!(
        V1Adapter::decode_extension("_kiteframe/task/submit", invalid),
        Err(ProtocolError::InvalidPayload(_))
    ));
}

#[test]
fn task_get_decodes_a_closed_session_scoped_payload() {
    let session_id = Uuid::now_v7();
    let task_id = Uuid::now_v7();
    let ApplicationCommand::GetTask(request) = V1Adapter::decode_extension(
        "_kiteframe/task/get",
        json!({"sessionId": session_id, "taskId": task_id, "_meta": {"trace": "ok"}}),
    )
    .unwrap() else {
        panic!("expected GetTask");
    };
    assert_eq!(request.session_id.as_uuid(), &session_id);
    assert_eq!(request.task_id.as_uuid(), &task_id);

    assert!(matches!(
        V1Adapter::decode_extension(
            "_kiteframe/task/get",
            json!({"sessionId": session_id, "taskId": task_id, "unknown": true}),
        ),
        Err(ProtocolError::InvalidPayload(_))
    ));
}

#[test]
fn publication_response_keeps_legacy_bytes_and_tags_generic_definitions() {
    let fixture = v1_fixture();
    let definition = kiteframe::PublishedDefinition {
        id: Uuid::parse_str("019ff3d8-9d86-7de0-9070-0f0185d5f416").unwrap(),
        kind: kiteframe::dsl::DefinitionKind::Workflow,
        name: "support".to_owned(),
        version: 7,
        definition_hash: "sha256:fixture".to_owned(),
    };
    assert_eq!(
        V1Adapter
            .encode_extension_result(
                "_kiteframe/workflow/publish",
                ApplicationResult::Published(definition.clone()),
            )
            .unwrap(),
        fixture.published_response
    );
    assert_eq!(
        V1Adapter
            .encode_extension_result(
                "_kiteframe/definition/publish",
                ApplicationResult::Published(definition),
            )
            .unwrap(),
        json!({
            "id": "019ff3d8-9d86-7de0-9070-0f0185d5f416",
            "kind": "workflow",
            "name": "support",
            "version": 7,
            "definitionHash": "sha256:fixture",
        })
    );
}

#[test]
fn accepted_task_encoding_is_shared_and_omits_retry_state() {
    let task = accepted_task_fixture();
    let v1 = V1Adapter
        .encode_result(ApplicationResult::Task(task.clone()))
        .unwrap();
    assert_eq!(v1["principal"], "user_456");
    assert_eq!(v1["agent"]["kind"], "agent");
    assert_eq!(v1["agent"]["name"], "babysit_pr");
    assert_eq!(v1["goal"]["version"], 1);
    assert_eq!(v1["goal"]["success"].as_array().unwrap().len(), 3);
    assert_eq!(v1["revision"], 0);
    assert!(v1.get("idempotencyKey").is_none());
    assert!(v1.get("state").is_none());

    #[cfg(feature = "acp-v2")]
    assert_eq!(
        kiteframe::V2Adapter::new(true)
            .encode_result(ApplicationResult::Task(task))
            .unwrap(),
        v1
    );
}

#[test]
fn agent_runtime_failure_has_the_same_public_shape_on_every_adapter() {
    let error = ProtocolError::StableApplication {
        code: AGENT_RUNTIME_UNAVAILABLE,
        message: "internal actionable detail".to_owned(),
    };
    let encoded = V1Adapter::encode_error(&error);
    assert_eq!(i32::from(encoded.code), -32000);
    assert_eq!(encoded.message, "application request failed");
    assert_eq!(
        encoded.data,
        Some(json!({"kiteframe_code": "agent_runtime_unavailable"}))
    );

    #[cfg(feature = "acp-v2")]
    {
        use kiteframe::V2Adapter;

        let encoded = V2Adapter::new(true).encode_error(&error);
        assert_eq!(i32::from(encoded.code), -32000);
        assert_eq!(encoded.message, "application request failed");
        assert_eq!(
            encoded.data,
            Some(json!({"kiteframe_code": "agent_runtime_unavailable"}))
        );
    }

    assert!(matches!(
        ProtocolError::from(kiteframe::StoreError::AgentRuntimeUnavailable),
        ProtocolError::StableApplication {
            code: AGENT_RUNTIME_UNAVAILABLE,
            ..
        }
    ));
}

#[test]
fn general_store_errors_do_not_gain_task_specific_codes() {
    for error in [
        kiteframe::StoreError::AgentDefinitionRequired,
        kiteframe::StoreError::DefinitionNotFound,
        kiteframe::StoreError::UserTaskNotFound,
        kiteframe::StoreError::IdempotencyConflict,
        kiteframe::StoreError::RevisionConflict,
    ] {
        let encoded = V1Adapter::encode_error(&ProtocolError::from(error));
        assert_eq!(i32::from(encoded.code), -32000);
        assert_eq!(encoded.message, "application request failed");
        assert!(encoded.data.is_none());
    }

    let encoded = V1Adapter::encode_error(&ProtocolError::from(
        kiteframe::StoreError::InvalidUserTask("private objective".to_owned()),
    ));
    assert_eq!(i32::from(encoded.code), -32602);
    assert_eq!(encoded.message, "Invalid params");
    assert!(encoded.data.is_none());
}

fn command_kind(command: &ApplicationCommand) -> &'static str {
    match command {
        ApplicationCommand::Publish(_) => "publish",
        ApplicationCommand::SubmitTask(_) => "task_submit",
        ApplicationCommand::GetTask(_) => "task_get",
        ApplicationCommand::Start(_) => "start",
        ApplicationCommand::Get(_) => "get",
        ApplicationCommand::Answer(_) => "answer",
        ApplicationCommand::ResolvePermission(_) => "permission",
        ApplicationCommand::Cancel(_) => "cancel",
        ApplicationCommand::RetryRecovery(_) => "recovery_retry",
        ApplicationCommand::UpdatePolicy(_) => "policy",
        ApplicationCommand::ReplayEvents(_) => "events",
        other => panic!("unexpected lifecycle command: {other:?}"),
    }
}

fn command_snapshot(command: &ApplicationCommand) -> Value {
    match command {
        ApplicationCommand::Publish(request) => json!({"source": request.source}),
        ApplicationCommand::SubmitTask(request) => serde_json::to_value(request).unwrap(),
        ApplicationCommand::GetTask(request) => json!({
            "sessionId": request.session_id.as_uuid(),
            "taskId": request.task_id.as_uuid(),
        }),
        ApplicationCommand::Start(request) => json!({
            "sessionId": request.session_id.as_uuid(),
            "workflowName": request.workflow_name,
            "version": request.version,
            "input": request.input,
            "idempotencyKey": request.idempotency_key.as_str(),
        }),
        ApplicationCommand::Get(request) => json!({"runId": request.run_id.as_uuid()}),
        ApplicationCommand::Answer(request) => json!({
            "sessionId": request.session_id.as_uuid(),
            "runId": request.run_id.as_uuid(),
            "questionId": request.question_id,
            "answer": request.answer,
            "idempotencyKey": request.idempotency_key.as_str(),
        }),
        ApplicationCommand::Cancel(request) => json!({
            "sessionId": request.session_id.as_uuid(),
            "runId": request.run_id.as_uuid(),
            "reason": request.reason,
            "idempotencyKey": request.idempotency_key.as_str(),
        }),
        ApplicationCommand::RetryRecovery(request) => json!({
            "sessionId": request.session_id.as_uuid(),
            "runId": request.run_id.as_uuid(),
            "toolCallId": request.tool_call_id,
        }),
        ApplicationCommand::UpdatePolicy(request) => json!({
            "expectedRevision": request.expected_revision.get(),
            "idempotencyKey": request.idempotency_key.as_str(),
            "policy": request.policy,
        }),
        ApplicationCommand::ReplayEvents(request) => json!({
            "runId": request.run_id.as_uuid(),
            "after": request.after,
            "limit": request.limit,
        }),
        other => panic!("unexpected command snapshot: {other:?}"),
    }
}

#[test]
fn recovery_retry_is_an_explicit_authenticated_extension_command() {
    let session_id = uuid::Uuid::now_v7();
    let run_id = uuid::Uuid::now_v7();
    let tool_call_id = uuid::Uuid::now_v7();
    let command = V1Adapter
        .decode_extension(
            "_kiteframe/run/recovery/retry",
            json!({
                "sessionId": session_id,
                "runId": run_id,
                "toolCallId": tool_call_id,
            }),
        )
        .expect("retry command");
    assert_eq!(command_kind(&command), "recovery_retry");
    assert_eq!(
        command_snapshot(&command),
        json!({"sessionId": session_id, "runId": run_id, "toolCallId": tool_call_id})
    );
}

#[test]
fn extensions_cannot_override_connection_identity_or_add_semantic_ingress() {
    let adapter = V1Adapter;
    let spoofed = json!({
        "runId": "019ff3d8-9d86-7de0-9070-0f0185d5f414",
        "connectionPrincipal": "mallory"
    });
    assert!(matches!(
        adapter.decode_extension("_kiteframe/run/get", spoofed),
        Err(ProtocolError::InvalidPayload(_))
    ));

    for method in [
        "_kiteframe/run/steer",
        "_kiteframe/run/resolve-permission",
        "session/prompt",
        "session/cancel",
    ] {
        assert!(matches!(
            adapter.decode_extension(method, json!({})),
            Err(ProtocolError::UnsupportedMethod(_))
        ));
    }
}

#[test]
fn one_connection_cannot_switch_protocol_versions() {
    let mut negotiation = ProtocolNegotiation::new(false);
    negotiation.select_v1().expect("select v1");
    assert!(matches!(
        negotiation.select_v1(),
        Err(ProtocolError::AlreadyNegotiated)
    ));
}

/// Waits until another backend is waiting on a lock held by one of
/// `holders`, and returns that backend's pid.
async fn wait_for_lock_waiter(pool: &sqlx::PgPool, holders: &[i32], what: &str) -> i32 {
    let find_waiter = || {
        sqlx::query_scalar::<_, i32>(
            "SELECT pid FROM pg_stat_activity \
             WHERE wait_event_type = 'Lock' AND NOT pid = ANY($1) \
               AND pg_blocking_pids(pid) && $1 \
             ORDER BY pid LIMIT 1",
        )
        .bind(holders)
        .fetch_optional(pool)
    };
    let waiter = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if let Some(pid) = find_waiter().await.expect("inspect lock waiters") {
                break pid;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await;
    waiter.unwrap_or_else(|_| panic!("{what}; no backend waited on a lock held by {holders:?}"))
}

#[tokio::test]
async fn dispatcher_owns_durable_session_lifecycle_and_principal_binding() {
    use std::sync::Arc;

    use async_trait::async_trait;
    use kiteframe::{
        Application, ApplicationContext, ApplicationResult, CloseSession, Engine, EngineConfig,
        InProcessToolRegistry, NewSession, PersistedAuthorizer, PostgresStore, PrincipalId,
        PublishDefinition, ResumeSession,
    };
    use kiteframe_ai::{ModelClient, ModelError, ModelRequest, ModelResponse};
    use sqlx::Row;

    struct UnusedModel;

    #[async_trait]
    impl ModelClient for UnusedModel {
        async fn respond(&self, _request: ModelRequest) -> Result<ModelResponse, ModelError> {
            Err(ModelError::Protocol(
                "model is not used by session lifecycle tests".to_owned(),
            ))
        }
    }

    let database_url = std::env::var("DATABASE_URL")
        .expect("DATABASE_URL is required for ACP dispatcher conformance");
    let store = Arc::new(PostgresStore::connect(&database_url).await.expect("store"));
    let engine = Arc::new(Engine {
        store: store.clone(),
        model: Arc::new(UnusedModel),
        tools: Arc::new(InProcessToolRegistry::new()),
        authorizer: Arc::new(PersistedAuthorizer::new(store.clone())),
        config: EngineConfig::default(),
    });
    let application = Application::new(store.clone(), engine.clone());
    let alice = PrincipalId::new(format!("acp-alice-{}", Uuid::now_v7())).expect("principal");
    let alice_context = ApplicationContext {
        connection_principal: alice.clone(),
        session_id: None,
    };

    let (mut client, server) = tokio::io::duplex(4096);
    let (server_reader, server_writer) = tokio::io::split(server);
    let transport_connection = AuthenticatedConnection {
        principal: alice.clone(),
        transport: TransportKind::Stdio,
    };
    let serve = kiteframe::serve_ndjson(
        tokio::io::BufReader::new(server_reader),
        server_writer,
        &application,
        &transport_connection,
    );
    let client_io = async {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let messages = [
            "{".to_owned(),
            json!({"jsonrpc":"1.0", "id":2, "method":"initialize", "params":{}}).to_string(),
            json!({"jsonrpc":"1.0", "method":"initialize", "params":{}}).to_string(),
            json!({"jsonrpc":"2.0", "params":{}}).to_string(),
            json!({
                "jsonrpc":"2.0", "id":{"invalid":true}, "method":"initialize", "params":{}
            })
            .to_string(),
            v1_fixture().initialize.to_string(),
            json!({"jsonrpc":"2.0", "method":"_kiteframe/unknown", "params":{}}).to_string(),
            json!({"jsonrpc":"2.0", "id":3, "method":"_kiteframe/run/get", "params":{}})
                .to_string(),
            json!({"jsonrpc":"2.0", "id":4, "method":"_kiteframe/unknown", "params":{}})
                .to_string(),
            json!({
                "jsonrpc":"2.0", "id":5, "method":"_kiteframe/run/get",
                "params":{"runId":"019ff3d8-9d86-7de0-9070-0f0185d5f414"}
            })
            .to_string(),
        ];
        client
            .write_all(format!("{}\n", messages.join("\n")).as_bytes())
            .await
            .expect("write JSON-RPC messages");
        client.shutdown().await.expect("close request stream");
        let mut response = String::new();
        client
            .read_to_string(&mut response)
            .await
            .expect("read initialize response");
        response
    };
    let (serve_result, response) = tokio::join!(serve, client_io);
    serve_result.expect("serve standard initialization");
    let responses = response
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).expect("JSON-RPC response"))
        .collect::<Vec<_>>();
    assert_eq!(
        responses.len(),
        9,
        "notifications must not receive responses"
    );
    assert_eq!(
        responses[0],
        json!({
            "jsonrpc":"2.0", "id":null,
            "error":{"code":-32700, "message":"Parse error"}
        })
    );
    assert_eq!(
        responses[1],
        json!({
            "jsonrpc":"2.0", "id":2,
            "error":{"code":-32600, "message":"Invalid Request"}
        })
    );
    for response in &responses[2..=4] {
        assert_eq!(
            response,
            &json!({
                "jsonrpc":"2.0", "id":null,
                "error":{"code":-32600, "message":"Invalid Request"}
            })
        );
    }
    assert_eq!(responses[5]["jsonrpc"], "2.0");
    assert_eq!(responses[5]["id"], 1);
    assert_eq!(responses[5]["result"]["protocolVersion"], 1);
    assert_eq!(responses[6]["id"], 3);
    assert_eq!(responses[6]["error"]["code"], -32602);
    assert_eq!(
        responses[7],
        json!({
            "jsonrpc":"2.0", "id":4,
            "error":{"code":-32601, "message":"Method not found"}
        })
    );
    assert_eq!(responses[8]["id"], 5);
    assert_eq!(responses[8]["error"]["code"], -32000);

    let ApplicationResult::Session(created) = application
        .dispatch(
            &alice_context,
            ApplicationCommand::NewSession(NewSession {
                working_directory: "/tmp/kiteframe-acp".to_owned(),
                mcp_servers: vec![],
            }),
        )
        .await
        .expect("create session")
    else {
        panic!("expected created session");
    };
    assert_eq!(created.view.principal, alice);
    assert_eq!(created.working_directory, "/tmp/kiteframe-acp");

    assert!(matches!(
        application
            .dispatch(
                &alice_context,
                ApplicationCommand::ResumeSession(ResumeSession {
                    session_id: created.view.id.clone(),
                    working_directory: "/tmp/not-the-session-cwd".to_owned(),
                    mcp_servers: vec![],
                }),
            )
            .await,
        Err(ProtocolError::WorkingDirectoryMismatch)
    ));

    let bob_context = ApplicationContext {
        connection_principal: PrincipalId::new(format!("acp-bob-{}", Uuid::now_v7()))
            .expect("principal"),
        session_id: None,
    };
    assert!(matches!(
        application
            .dispatch(
                &bob_context,
                ApplicationCommand::ResumeSession(ResumeSession {
                    session_id: created.view.id.clone(),
                    working_directory: "/tmp/kiteframe-acp".to_owned(),
                    mcp_servers: vec![],
                }),
            )
            .await,
        Err(ProtocolError::Application(_))
    ));

    let ApplicationResult::Sessions(sessions) = application
        .dispatch(&alice_context, ApplicationCommand::ListSessions)
        .await
        .expect("list sessions")
    else {
        panic!("expected session list");
    };
    assert!(
        sessions
            .iter()
            .any(|session| session.view.id == created.view.id)
    );

    let catalog = store
        .current_catalog(created.view.id.clone())
        .await
        .expect("new sessions have an empty principal-scoped catalog");
    assert!(catalog.tools().is_empty());
    let bound_context = ApplicationContext {
        connection_principal: alice.clone(),
        session_id: Some(created.view.id.clone()),
    };
    let policy = kiteframe::SessionPolicy {
        version: 1,
        rules: vec![],
    };
    let policy_key = IdempotencyKey::new(format!("policy-{}", Uuid::now_v7())).unwrap();
    for _ in 0..2 {
        let result = application
            .dispatch(
                &bound_context,
                ApplicationCommand::UpdatePolicy(kiteframe::UpdateSessionPolicy {
                    expected_revision: kiteframe::PolicyRevision::new(0),
                    idempotency_key: policy_key.clone(),
                    policy: policy.clone(),
                }),
            )
            .await
            .expect("policy update or identical replay");
        assert!(matches!(
            result,
            ApplicationResult::PolicyUpdated { revision } if revision.get() == 1
        ));
    }
    assert!(matches!(
        application
            .dispatch(
                &bound_context,
                ApplicationCommand::UpdatePolicy(kiteframe::UpdateSessionPolicy {
                    expected_revision: kiteframe::PolicyRevision::new(0),
                    idempotency_key: IdempotencyKey::new(format!(
                        "stale-policy-{}",
                        Uuid::now_v7()
                    ))
                    .unwrap(),
                    policy,
                }),
            )
            .await,
        Err(ProtocolError::Application(_))
    ));

    let workflow_name = format!("acp{}", Uuid::now_v7().simple());
    let source = format!(
        "workflow {workflow_name}() -> string {{ start t() }} task t() -> string {{ prompt \"\"\"x\"\"\" tools [] on ok(answer: string) {{ done answer }} }}"
    );
    let ApplicationResult::Published(definition) = application
        .dispatch(
            &bound_context,
            ApplicationCommand::Publish(PublishDefinition {
                expected_kind: Some(kiteframe::dsl::DefinitionKind::Workflow),
                source,
            }),
        )
        .await
        .expect("publish workflow after the initial policy")
    else {
        panic!("expected published workflow");
    };
    let start_key = IdempotencyKey::new(format!("start-{}", Uuid::now_v7())).unwrap();
    let start = kiteframe::StartRun {
        session_id: created.view.id.clone(),
        workflow_name: definition.name,
        version: Some(definition.version),
        input: json!({}),
        idempotency_key: start_key.clone(),
    };
    let ApplicationResult::Run(run) = application
        .dispatch(&bound_context, ApplicationCommand::Start(start.clone()))
        .await
        .expect("run")
    else {
        panic!("expected run");
    };
    let ApplicationResult::Run(replayed) = application
        .dispatch(&bound_context, ApplicationCommand::Start(start.clone()))
        .await
        .expect("identical start replay")
    else {
        panic!("expected replayed run");
    };
    assert_eq!(replayed, run);
    assert!(matches!(
        application
            .dispatch(
                &bound_context,
                ApplicationCommand::Start(kiteframe::StartRun {
                    input: json!({"different": true}),
                    ..start
                }),
            )
            .await,
        Err(ProtocolError::Application(_))
    ));
    let ApplicationResult::Events(events) = application
        .dispatch(
            &bound_context,
            ApplicationCommand::ReplayEvents(kiteframe::EventCursor {
                run_id: run.id.clone(),
                after: 0,
                limit: 8,
            }),
        )
        .await
        .expect("replay events")
    else {
        panic!("expected events");
    };
    assert_eq!(
        events
            .iter()
            .map(|event| event.sequence)
            .collect::<Vec<_>>(),
        vec![1]
    );

    let mut run_blocker = store.pool().begin().await.expect("run blocker transaction");
    let blocker_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *run_blocker)
        .await
        .expect("run blocker backend");
    sqlx::query("SELECT id FROM runs WHERE id = $1 FOR UPDATE")
        .bind(*run.id.as_uuid())
        .execute(&mut *run_blocker)
        .await
        .expect("block run lock");
    let cancel_key = format!("concurrent-cancel-{}", Uuid::now_v7());
    let cancel = store.cancel_run(
        run.id.clone(),
        run.revision,
        Some("operator request".to_owned()),
        cancel_key.clone(),
    );
    // Order the race on PostgreSQL's own lock queue: cancel waits on the held
    // run lock, then close waits behind it, and only then is the lock released.
    let close_after_cancel_waits = async {
        let cancel_pid = wait_for_lock_waiter(
            store.pool(),
            &[blocker_pid],
            "cancel must wait on the held run lock",
        )
        .await;
        let close = application.dispatch(
            &alice_context,
            ApplicationCommand::CloseSession(CloseSession {
                session_id: created.view.id.clone(),
            }),
        );
        let release_after_close_waits = async {
            wait_for_lock_waiter(
                store.pool(),
                &[blocker_pid, cancel_pid],
                "close must wait on the run lock behind cancel",
            )
            .await;
            run_blocker.commit().await.expect("release run lock");
        };
        let (close_result, ()) = tokio::join!(close, release_after_close_waits);
        close_result
    };
    let (cancel_result, close_result) =
        tokio::time::timeout(std::time::Duration::from_secs(15), async {
            tokio::join!(cancel, close_after_cancel_waits)
        })
        .await
        .expect("store cancel and session close must not deadlock");
    assert!(cancel_result.is_ok(), "cancel failed: {cancel_result:?}");
    assert!(
        matches!(close_result, Ok(ApplicationResult::Closed)),
        "close failed: {close_result:?}"
    );
    // Cancel was first in the lock queue, so its cancellation is the one
    // committed, and close cancels nothing twice.
    let cancellation = sqlx::query(
        "SELECT cancellation_idempotency_key, cancellation_reason, \
                (SELECT COUNT(*) FROM events e WHERE e.run_id = r.id AND e.kind = 'run.cancelled') \
                    AS cancelled_events \
         FROM runs r WHERE r.id = $1",
    )
    .bind(*run.id.as_uuid())
    .fetch_one(store.pool())
    .await
    .expect("run cancellation");
    assert_eq!(
        cancellation.get::<Option<String>, _>("cancellation_idempotency_key"),
        Some(cancel_key)
    );
    assert_eq!(
        cancellation.get::<Option<Value>, _>("cancellation_reason"),
        Some(json!("operator request"))
    );
    assert_eq!(cancellation.get::<i64, _>("cancelled_events"), 1);
    assert_eq!(
        store
            .get_run(created.view.id.clone(), run.id.clone())
            .await
            .expect("closed run")
            .state,
        kiteframe::RunState::Cancelled
    );
    assert!(
        store
            .runnable_frames_for_run(run.id, 8)
            .await
            .expect("runnable frames")
            .is_empty()
    );
    assert!(
        application
            .dispatch(
                &alice_context,
                ApplicationCommand::ResumeSession(ResumeSession {
                    session_id: created.view.id,
                    working_directory: "/tmp/kiteframe-acp".to_owned(),
                    mcp_servers: vec![],
                }),
            )
            .await
            .is_err()
    );

    let expired_application =
        Application::new(store, engine).with_session_retention(time::Duration::seconds(-1));
    let ApplicationResult::Session(expired) = expired_application
        .dispatch(
            &alice_context,
            ApplicationCommand::NewSession(NewSession {
                working_directory: "/tmp/kiteframe-expired".to_owned(),
                mcp_servers: vec![],
            }),
        )
        .await
        .expect("create expired session")
    else {
        panic!("expected expired session");
    };
    assert!(matches!(
        expired_application
            .dispatch(
                &alice_context,
                ApplicationCommand::ResumeSession(ResumeSession {
                    session_id: expired.view.id,
                    working_directory: expired.working_directory,
                    mcp_servers: vec![],
                }),
            )
            .await,
        Err(ProtocolError::SessionExpired)
    ));
}

#[cfg(feature = "acp-v2")]
mod v2 {
    use agent_client_protocol::schema::v2::RequestPermissionSubject;
    use kiteframe::V2Adapter;

    use super::*;

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct V2Fixture {
        initialize: Value,
        session_new: Value,
        session_list: Value,
        session_resume: Value,
        session_close: Value,
        permission: Value,
        session_new_response: Value,
        session_list_response: Value,
        session_resume_response: Value,
        session_close_response: Value,
        permission_response: Value,
    }

    fn fixture() -> V2Fixture {
        serde_json::from_str(include_str!("fixtures/acp/v2.json")).expect("valid v2 fixture")
    }

    #[test]
    fn disabled_v2_rejects_extensions_before_decoding_them() {
        for method in ["_kiteframe/task/submit", "_kiteframe/unknown"] {
            assert!(matches!(
                V2Adapter::new(false).decode_extension(method, json!({"malformed": true})),
                Err(ProtocolError::V2Disabled)
            ));
        }
    }

    #[test]
    fn v2_golden_messages_are_runtime_gated_and_use_v2_sdk_types() {
        let fixture = fixture();
        let initialize = message_params(fixture.initialize, "initialize");
        assert!(matches!(
            V2Adapter::new(false).initialize(initialize.clone()),
            Err(ProtocolError::V2Disabled)
        ));

        let adapter = V2Adapter::new(true);
        let response = adapter.initialize(initialize).expect("initialize v2");
        assert_eq!(response["protocolVersion"], 2);
        assert!(response["capabilities"]["session"].is_object());
        assert_eq!(response["_meta"]["future.trace"]["id"], "trace-v2");

        assert!(matches!(
            adapter.decode_session(
                "session/new",
                message_params(fixture.session_new, "session/new")
            ),
            Ok(ApplicationCommand::NewSession(_))
        ));
        assert!(matches!(
            adapter.decode_session(
                "session/list",
                message_params(fixture.session_list, "session/list")
            ),
            Ok(ApplicationCommand::ListSessions)
        ));
        assert!(matches!(
            adapter.decode_session(
                "session/resume",
                message_params(fixture.session_resume, "session/resume")
            ),
            Ok(ApplicationCommand::ResumeSession(_))
        ));
        assert!(matches!(
            adapter.decode_session(
                "session/close",
                message_params(fixture.session_close, "session/close")
            ),
            Ok(ApplicationCommand::CloseSession(_))
        ));

        let permission = adapter
            .decode_permission(message_params(
                fixture.permission,
                "session/request_permission",
            ))
            .expect("v2 generic permission");
        assert!(matches!(
            permission.subject,
            Some(RequestPermissionSubject::Other(_))
        ));
        let permission = serde_json::to_value(permission).expect("serialize permission");
        assert_eq!(permission["subject"]["futureField"]["preserve"], true);
        assert_eq!(permission["_meta"]["future.permission"][1], 2);
    }

    #[test]
    fn v2_standard_responses_use_v2_sdk_dtos_and_include_cwd() {
        let fixture = fixture();
        let adapter = V2Adapter::new(true);
        let session = fixture_application_session("/tmp/kiteframe-v2");
        assert_eq!(
            adapter
                .encode_session_result("session/new", ApplicationResult::Session(session.clone()))
                .unwrap(),
            fixture.session_new_response
        );
        assert_eq!(
            adapter
                .encode_session_result(
                    "session/list",
                    ApplicationResult::Sessions(vec![session.clone()]),
                )
                .unwrap(),
            fixture.session_list_response
        );
        assert_eq!(
            adapter
                .encode_session_result("session/resume", ApplicationResult::Session(session))
                .unwrap(),
            fixture.session_resume_response
        );
        assert_eq!(
            adapter
                .encode_session_result("session/close", ApplicationResult::Closed)
                .unwrap(),
            fixture.session_close_response
        );

        let ApplicationCommand::ResolvePermission(request) = adapter
            .decode_permission_response(fixture.permission_response, permission_context())
            .expect("translate v2 permission response")
        else {
            panic!("expected internal permission resolution command");
        };
        assert!(matches!(request.choice, PermissionChoice::AllowOnce));
    }

    #[test]
    fn negotiated_v1_connection_cannot_switch_to_v2() {
        let mut disabled = ProtocolNegotiation::new(false);
        assert!(matches!(
            disabled.select_v2(),
            Err(ProtocolError::V2Disabled)
        ));

        let mut negotiation = ProtocolNegotiation::new(true);
        negotiation.select_v1().expect("select v1");
        assert!(matches!(
            negotiation.select_v2(),
            Err(ProtocolError::AlreadyNegotiated)
        ));

        let fixture = fixture();
        let initialize = message_params(fixture.initialize, "initialize");
        let disabled_connection = ProtocolConnection::new(
            AuthenticatedConnection {
                principal: PrincipalId::new("v2-disabled").unwrap(),
                transport: TransportKind::Stdio,
            },
            false,
        );
        assert!(matches!(
            disabled_connection.initialize(initialize.clone()),
            Err(ProtocolError::V2Disabled)
        ));
        assert_eq!(disabled_connection.negotiated_protocol(), None);

        let enabled_connection = ProtocolConnection::new(
            AuthenticatedConnection {
                principal: PrincipalId::new("v2-enabled").unwrap(),
                transport: TransportKind::Stdio,
            },
            true,
        );
        assert_eq!(
            enabled_connection.initialize(initialize).unwrap()["protocolVersion"],
            2
        );
        assert_eq!(
            enabled_connection.negotiated_protocol(),
            Some(kiteframe::NegotiatedProtocol::V2)
        );
        assert!(matches!(
            enabled_connection.initialize(message_params(v1_fixture().initialize, "initialize")),
            Err(ProtocolError::AlreadyNegotiated)
        ));
    }

    #[test]
    fn v2_extensions_translate_to_the_same_application_commands() {
        let fixture = v1_fixture();
        let adapter = V2Adapter::new(true);
        for extension in fixture.extensions {
            assert_eq!(extension.jsonrpc, "2.0");
            assert!(extension.id >= 10);
            let command = adapter
                .decode_extension(&extension.method, extension.params)
                .unwrap_or_else(|error| panic!("{}: {error}", extension.method));
            assert_eq!(command_kind(&command), extension.kind);
            assert_eq!(command_snapshot(&command), extension.command);
        }

        let fixture = v1_fixture();
        assert_eq!(
            adapter
                .encode_result(ApplicationResult::Published(
                    kiteframe::PublishedDefinition {
                        id: Uuid::parse_str("019ff3d8-9d86-7de0-9070-0f0185d5f416").unwrap(),
                        kind: kiteframe::dsl::DefinitionKind::Workflow,
                        name: "support".to_owned(),
                        version: 7,
                        definition_hash: "sha256:fixture".to_owned(),
                    }
                ))
                .unwrap(),
            fixture.published_response
        );
    }
}
