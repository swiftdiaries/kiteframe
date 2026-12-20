use std::sync::Arc;

use async_trait::async_trait;
use kiteframe::{
    AcceptedSemanticEvent, Application, ApplicationCommand, ApplicationContext, ApplicationResult,
    ConnectorEventReceipt, Engine, EngineConfig, InProcessToolRegistry, PersistedAuthorizer,
    PostgresStore, PrincipalId, ProtocolError, V1Adapter,
};
#[cfg(feature = "acp-v2")]
use kiteframe::{ProtocolAdapter, V2Adapter};
use kiteframe_ai::{ModelClient, ModelError, ModelRequest, ModelResponse};
use serde_json::{Value, json};
use sqlx::Row;
use uuid::Uuid;

#[derive(Clone, Debug)]
pub(crate) struct PublicIngressScenarioFacts {
    pub context: PublicContextRegistrationFact,
    pub github: PublicDeliveryFact,
    pub github_same_content_distinct_delivery: PublicDeliveryFact,
    pub slo: PublicDeliveryFact,
}

#[derive(Clone, Debug)]
pub(crate) struct PublicContextRegistrationFact {
    pub connector_id: String,
    pub configuration_version: u64,
    pub evidence_type: String,
    pub artifact_schema: Value,
}

#[derive(Clone, Debug)]
pub(crate) struct PublicDeliveryFact {
    pub connector_id: String,
    pub configuration_version: u64,
    pub binding_id: String,
    pub provider_delivery_id: String,
    pub cursor: u64,
    pub event_digest: String,
    pub semantic_event_id: String,
}

struct UnusedModel;

#[async_trait]
impl ModelClient for UnusedModel {
    async fn respond(&self, _request: ModelRequest) -> Result<ModelResponse, ModelError> {
        Err(ModelError::Protocol(
            "public ingress scenarios do not invoke the model".to_owned(),
        ))
    }
}

/// Drives the public authenticated V1/V2 registration and event-ingress seams.
///
/// It returns only durable identifiers and digests so the cumulative gate can
/// fingerprint the authoritative rows without constructing transport envelopes.
pub(crate) async fn run_public_ingress_scenarios(
    store: Arc<PostgresStore>,
) -> PublicIngressScenarioFacts {
    let engine = Arc::new(Engine {
        store: store.clone(),
        model: Arc::new(UnusedModel),
        tools: Arc::new(InProcessToolRegistry::new()),
        authorizer: Arc::new(PersistedAuthorizer::new(store.clone())),
        config: EngineConfig::default(),
    });
    let application = Application::new(store.clone(), engine);
    let principal = PrincipalId::new(format!("slice4-public-ingress-{}", Uuid::now_v7()))
        .expect("generated principal is valid");
    let context = ApplicationContext {
        connection_principal: principal,
        session_id: None,
    };

    let context_connector_id = format!("slice4-context-{}", Uuid::now_v7().simple());
    let evidence_type = format!("review.thread.x{}.v1", Uuid::now_v7().simple());
    let context_payload = context_registration_payload(&context_connector_id, &evidence_type);
    let context_registration = decode_v1("_kiteframe/connector/register", context_payload.clone());
    let ApplicationCommand::RegisterConnector(context_request) = &context_registration else {
        panic!("context registration must decode to its public command");
    };
    let context_request_connector_id = context_request.connector_id.clone();
    #[cfg(feature = "acp-v2")]
    let context_request_configuration = context_request.configuration.clone();
    let context_registered = registered(
        application
            .dispatch(&context, context_registration)
            .await
            .expect("authenticated V1 context registration dispatches"),
    );
    assert_eq!(
        context_registered.connector_id,
        context_request_connector_id
    );

    #[cfg(feature = "acp-v2")]
    {
        let context_registration_v2 = V2Adapter::new(true)
            .decode_extension("_kiteframe/connector/register", context_payload)
            .expect("V2 decodes the equivalent public context registration");
        let ApplicationCommand::RegisterConnector(v2_context_request) = &context_registration_v2
        else {
            panic!("V2 context registration must decode to its public command");
        };
        assert_eq!(
            v2_context_request.connector_id,
            context_request_connector_id
        );
        assert_eq!(
            v2_context_request.configuration,
            context_request_configuration
        );
        assert_eq!(
            registered(
                application
                    .dispatch(&context, context_registration_v2)
                    .await
                    .expect("authenticated V2 context replay dispatches"),
            ),
            context_registered
        );
    }

    let artifact_schema: Value = sqlx::query(
        "SELECT artifact_schema FROM context_definitions \
         WHERE connector_id = $1 AND configuration_version = $2 AND role_id = 'review-context' \
           AND evidence_type = $3",
    )
    .bind(context_registered.connector_id.as_str())
    .bind(i64::try_from(context_registered.version).expect("configuration version fits i64"))
    .bind(&evidence_type)
    .fetch_one(store.pool())
    .await
    .expect("public context registration persisted its definition")
    .get("artifact_schema");
    let expected_schema = normalized_nested_array_schema(&evidence_type);
    assert_eq!(artifact_schema, expected_schema);

    let github_connector_id = format!("slice4-github-{}", Uuid::now_v7().simple());
    let github_event_type = "review.pull_request.changed.v1";
    let github_registration = decode_v1(
        "_kiteframe/connector/register",
        channel_registration_payload(&github_connector_id, "github-review", github_event_type),
    );
    let github_registered = registered(
        application
            .dispatch(&context, github_registration)
            .await
            .expect("authenticated GitHub-shaped connector registration dispatches"),
    );
    let github_data = json!({
        "subject": "acme/payments#42",
        "observedAt": "2099-01-01T00:00:00Z",
        "value": 1,
    });
    let github_first_payload = event_payload(
        github_registered.connector_id.as_str(),
        github_registered.version,
        "github-review",
        "github-delivery-42",
        github_event_type,
        github_data.clone(),
    );
    let github_first = decode_v1("_kiteframe/connector/event", github_first_payload.clone());
    let github = accepted(
        application
            .dispatch(&context, github_first)
            .await
            .expect("authenticated GitHub-shaped event dispatches"),
    );
    assert_eq!(github.cursor, 1);

    #[cfg(feature = "acp-v2")]
    {
        let github_replay = V2Adapter::new(true)
            .decode_extension("_kiteframe/connector/event", github_first_payload)
            .expect("V2 decodes the exact GitHub-shaped replay");
        assert_eq!(
            accepted(
                application
                    .dispatch(&context, github_replay)
                    .await
                    .expect("authenticated V2 exact replay dispatches"),
            ),
            github
        );
    }

    let github_conflict = decode_v1(
        "_kiteframe/connector/event",
        event_payload(
            github_registered.connector_id.as_str(),
            github_registered.version,
            "github-review",
            "github-delivery-42",
            github_event_type,
            json!({
                "subject": "acme/payments#42",
                "observedAt": "2099-01-01T00:00:00Z",
                "value": 2,
            }),
        ),
    );
    let github_before_conflict: Value = sqlx::query_scalar(
        "SELECT jsonb_build_object(\
            'outcome', outcome, \
            'cursor', event_cursor, \
            'digest', event_digest\
         ) FROM semantic_event_deliveries \
         WHERE connector_id = $1 AND configuration_version = $2 AND binding_id = $3 \
           AND provider_delivery_id = $4",
    )
    .bind(github.connector_id.as_str())
    .bind(i64::try_from(github.configuration_version).expect("version fits i64"))
    .bind(&github.binding_id)
    .bind(&github.provider_delivery_id)
    .fetch_one(store.pool())
    .await
    .expect("original GitHub delivery is durable before a conflicting replay");
    let github_cursor_before_conflict: i64 = sqlx::query_scalar(
        "SELECT last_cursor FROM semantic_event_binding_cursors \
         WHERE connector_id = $1 AND configuration_version = $2 AND binding_id = $3",
    )
    .bind(github.connector_id.as_str())
    .bind(i64::try_from(github.configuration_version).expect("version fits i64"))
    .bind(&github.binding_id)
    .fetch_one(store.pool())
    .await
    .expect("original GitHub binding cursor is durable before a conflicting replay");
    let conflict = application
        .dispatch(&context, github_conflict)
        .await
        .expect_err("a conflicting authenticated replay must fail closed");
    assert!(matches!(
        conflict,
        ProtocolError::StableApplication {
            code: "idempotency_conflict",
            ..
        }
    ));
    let github_after_conflict = sqlx::query_scalar::<_, Value>(
        "SELECT jsonb_build_object(\
            'outcome', outcome, \
            'cursor', event_cursor, \
            'digest', event_digest\
         ) FROM semantic_event_deliveries \
         WHERE connector_id = $1 AND configuration_version = $2 AND binding_id = $3 \
           AND provider_delivery_id = $4",
    );
    let github_after_conflict = github_after_conflict
        .bind(github.connector_id.as_str())
        .bind(i64::try_from(github.configuration_version).expect("version fits i64"))
        .bind(&github.binding_id)
        .bind(&github.provider_delivery_id)
        .fetch_one(store.pool())
        .await
        .expect("conflicting replay cannot replace the original accepted row");
    assert_eq!(github_after_conflict, github_before_conflict);
    let github_cursor_after_conflict: i64 = sqlx::query_scalar(
        "SELECT last_cursor FROM semantic_event_binding_cursors \
         WHERE connector_id = $1 AND configuration_version = $2 AND binding_id = $3",
    )
    .bind(github.connector_id.as_str())
    .bind(i64::try_from(github.configuration_version).expect("version fits i64"))
    .bind(&github.binding_id)
    .fetch_one(store.pool())
    .await
    .expect("conflicting replay cannot advance the original binding cursor");
    assert_eq!(github_cursor_after_conflict, github_cursor_before_conflict);
    let github_distinct = accepted(
        application
            .dispatch(
                &context,
                decode_v1(
                    "_kiteframe/connector/event",
                    event_payload(
                        github_registered.connector_id.as_str(),
                        github_registered.version,
                        "github-review",
                        "github-delivery-43",
                        github_event_type,
                        github_data,
                    ),
                ),
            )
            .await
            .expect("same content with a distinct provider delivery dispatches"),
    );
    assert_eq!(github_distinct.cursor, 2);
    assert_eq!(github_distinct.event_digest, github.event_digest);
    assert_ne!(
        github_distinct.semantic_event_id(),
        github.semantic_event_id(),
        "accepted identity is the provider delivery tuple, not content"
    );

    let slo_connector_id = format!("slice4-slo-{}", Uuid::now_v7().simple());
    let slo_event_type = "service.slo.burn_rate_exceeded.v1";
    let slo_registration = decode_v1(
        "_kiteframe/connector/register",
        channel_registration_payload(&slo_connector_id, "slo-burn-rate", slo_event_type),
    );
    let slo_registered = registered(
        application
            .dispatch(&context, slo_registration)
            .await
            .expect("authenticated SLO-shaped connector registration dispatches"),
    );
    let slo = accepted(
        application
            .dispatch(
                &context,
                decode_v1(
                    "_kiteframe/connector/event",
                    event_payload(
                        slo_registered.connector_id.as_str(),
                        slo_registered.version,
                        "slo-burn-rate",
                        "slo-delivery-17",
                        slo_event_type,
                        json!({
                            "subject": "payments-api",
                            "observedAt": "1970-01-01T00:00:00Z",
                            "value": 14,
                        }),
                    ),
                ),
            )
            .await
            .expect("authenticated SLO-shaped event dispatches"),
    );

    PublicIngressScenarioFacts {
        context: PublicContextRegistrationFact {
            connector_id: context_registered.connector_id.as_str().to_owned(),
            configuration_version: context_registered.version,
            evidence_type,
            artifact_schema,
        },
        github: delivery_fact(github),
        github_same_content_distinct_delivery: delivery_fact(github_distinct),
        slo: delivery_fact(slo),
    }
}

fn decode_v1(method: &str, payload: Value) -> ApplicationCommand {
    V1Adapter::decode_extension(method, payload).expect("public V1 extension decodes")
}

fn registered(result: ApplicationResult) -> kiteframe::RegisteredConnectorConfiguration {
    let ApplicationResult::ConnectorRegistered(registered) = result else {
        panic!("expected connector registration result");
    };
    registered
}

fn accepted(result: ApplicationResult) -> AcceptedSemanticEvent {
    let ApplicationResult::ConnectorEvent(ConnectorEventReceipt::Accepted(accepted)) = result
    else {
        panic!("expected accepted semantic event receipt");
    };
    accepted
}

fn delivery_fact(accepted: AcceptedSemanticEvent) -> PublicDeliveryFact {
    let semantic_event_id = accepted.semantic_event_id();
    PublicDeliveryFact {
        connector_id: accepted.connector_id.as_str().to_owned(),
        configuration_version: accepted.configuration_version,
        binding_id: accepted.binding_id,
        provider_delivery_id: accepted.provider_delivery_id,
        cursor: accepted.cursor,
        event_digest: accepted.event_digest,
        semantic_event_id,
    }
}

fn context_registration_payload(connector_id: &str, evidence_type: &str) -> Value {
    json!({
        "connectorId": connector_id,
        "idempotencyKey": format!("register-context-{}", Uuid::now_v7()),
        "configuration": {
            "schemaVersion": 1,
            "limits": connector_limits(),
            "roles": [{
                "kind": "context",
                "roleId": "review-context",
                "contextDefinitions": [{
                    "evidenceType": evidence_type,
                    "subjectSchema": {
                        "type": "object",
                        "additionalProperties": false,
                        "required": ["repository"],
                        "properties": {"repository": {"type": "string"}}
                    },
                    "artifactSchema": {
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
                    }
                }]
            }],
            "bindings": []
        }
    })
}

fn channel_registration_payload(connector_id: &str, binding_id: &str, event_type: &str) -> Value {
    json!({
        "connectorId": connector_id,
        "idempotencyKey": format!("register-channel-{}", Uuid::now_v7()),
        "configuration": {
            "schemaVersion": 1,
            "limits": connector_limits(),
            "roles": [{
                "kind": "channel",
                "roleId": "event-channel",
                "eventDefinitions": [{
                    "eventType": event_type,
                    "dataSchema": {
                        "type": "object",
                        "additionalProperties": false,
                        "required": ["subject", "observedAt", "value"],
                        "properties": {
                            "subject": {"type": "string"},
                            "observedAt": {"type": "string"},
                            "value": {"type": "integer"}
                        }
                    },
                    "maxNormalizedBytes": 16384
                }]
            }],
            "bindings": [{
                "bindingId": binding_id,
                "channelRoleId": "event-channel",
                "eventType": event_type,
                "correlationPaths": ["/subject"],
                "taskStart": "disabled"
            }]
        }
    })
}

fn connector_limits() -> Value {
    json!({
        "maxNormalizedEventBytes": 65536,
        "maxRejectedMetadataBytes": 4096,
        "maxContextRequestBytes": 16384,
        "maxArtifactMetadataBytes": 16384,
        "maxContextBundleBytes": 65536
    })
}

fn event_payload(
    connector_id: &str,
    configuration_version: u64,
    binding_id: &str,
    provider_delivery_id: &str,
    event_type: &str,
    data: Value,
) -> Value {
    json!({
        "connectorId": connector_id,
        "configurationVersion": configuration_version,
        "bindingId": binding_id,
        "providerDeliveryId": provider_delivery_id,
        "eventType": event_type,
        "data": data,
    })
}

fn normalized_nested_array_schema(evidence_type: &str) -> Value {
    json!({
        "type": "array",
        "items": {
            "type": "array",
            "items": {
                "type": "object",
                "name": format!("{evidence_type} artifact[][]"),
                "additionalProperties": false,
                "required": ["id", "text"],
                "properties": {
                    "id": {"type": "integer"},
                    "text": {"type": "string"}
                }
            }
        }
    })
}
