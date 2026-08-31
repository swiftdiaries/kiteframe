use std::collections::BTreeMap;

use kiteframe::{
    ApplicationCommand, ChannelRole, ClosedSchema, ConnectorConfiguration, ConnectorId,
    ConnectorLimits, ConnectorRole, EventDefinition, IdempotencyKey, PostgresStore, PrincipalId,
    ProtocolAdapter, RegisterConnectorConfiguration, StoreError, V1Adapter,
};
use serde_json::json;
use sqlx::Row;
use uuid::Uuid;

fn registration(idempotency_key: &str) -> RegisterConnectorConfiguration {
    let data_schema = ClosedSchema::object(
        "review.pull_request.changed.v1",
        BTreeMap::from([
            ("repository".to_owned(), ClosedSchema::string()),
            ("pullRequest".to_owned(), ClosedSchema::integer()),
        ]),
    );
    RegisterConnectorConfiguration {
        connector_id: ConnectorId::new(format!("review-ingress-{}", Uuid::now_v7().simple()))
            .unwrap(),
        idempotency_key: IdempotencyKey::new(idempotency_key).unwrap(),
        configuration: ConnectorConfiguration {
            schema_version: 1,
            limits: ConnectorLimits {
                max_normalized_event_bytes: 65_536,
                max_rejected_metadata_bytes: 4_096,
                max_context_request_bytes: 16_384,
                max_artifact_metadata_bytes: 16_384,
                max_context_bundle_bytes: 65_536,
            },
            roles: vec![ConnectorRole::Channel(ChannelRole {
                role_id: "review-channel".to_owned(),
                event_definitions: vec![EventDefinition {
                    event_type: "review.pull_request.changed.v1".to_owned(),
                    data_schema,
                    max_normalized_bytes: 16_384,
                }],
            })],
            bindings: vec![],
        },
    }
}

fn public_context_array_registration(idempotency_key: &str) -> RegisterConnectorConfiguration {
    let connector_id = format!("review-context-{}", Uuid::now_v7().simple());
    let ApplicationCommand::RegisterConnector(request) = V1Adapter
        .decode_extension(
            "_kiteframe/connector/register",
            json!({
                "connectorId": connector_id,
                "idempotencyKey": idempotency_key,
                "configuration": {
                    "schemaVersion": 1,
                    "limits": {
                        "maxNormalizedEventBytes": 65536,
                        "maxRejectedMetadataBytes": 4096,
                        "maxContextRequestBytes": 16384,
                        "maxArtifactMetadataBytes": 16384,
                        "maxContextBundleBytes": 65536
                    },
                    "roles": [{
                        "kind": "context",
                        "roleId": "review-context",
                        "contextDefinitions": [{
                            "evidenceType": "review.thread.v1",
                            "subjectSchema": {
                                "type": "object",
                                "additionalProperties": false,
                                "required": ["repository"],
                                "properties": {"repository": {"type": "string"}}
                            },
                            "artifactSchema": {
                                "type": "array",
                                "items": {"type": "string"}
                            }
                        }]
                    }],
                    "bindings": []
                }
            }),
        )
        .expect("public Context-role registration accepts the closed array schema")
    else {
        panic!("expected connector registration command");
    };
    request
}

#[test]
fn connector_registration_migration_defines_immutable_versioned_rows() {
    let migration =
        std::fs::read_to_string("migrations/0020_connector_configuration_registration.sql")
            .expect("connector registration migration exists");
    for required in [
        "CREATE TABLE connector_configurations",
        "CREATE TABLE connector_configuration_versions",
        "CREATE TABLE connector_role_versions",
        "CREATE TABLE channel_event_definitions",
        "CREATE TABLE context_definitions",
        "CREATE TABLE connector_event_bindings",
        "UNIQUE (connector_id, idempotency_key)",
        "task_start = 'disabled'",
        "reject_connector_configuration_mutation",
        "BEFORE UPDATE OR DELETE ON connector_event_bindings",
    ] {
        assert!(
            migration.contains(required),
            "missing migration guard: {required}"
        );
    }
}

#[tokio::test]
async fn connector_registration_replays_exact_content_and_rejects_drift() {
    let Some(database_url) = std::env::var("DATABASE_URL").ok() else {
        eprintln!("SKIP connector_registration: DATABASE_URL is not set");
        return;
    };
    let store = PostgresStore::connect(&database_url).await.unwrap();
    let principal = PrincipalId::new(format!("connector-owner-{}", Uuid::now_v7())).unwrap();
    let request = registration("register-v1");

    let first = store
        .register_connector_configuration(&principal, &request)
        .await
        .unwrap();
    assert_eq!(first.version, 1);
    let replay = store
        .register_connector_configuration(&principal, &request)
        .await
        .unwrap();
    assert_eq!(replay, first);

    let mut drift = request.clone();
    drift.configuration.limits.max_context_bundle_bytes = 65_535;
    assert!(matches!(
        store
            .register_connector_configuration(&principal, &drift)
            .await,
        Err(StoreError::IdempotencyConflict)
    ));

    let mut next_version = request.clone();
    next_version.idempotency_key = IdempotencyKey::new("register-v2").unwrap();
    let second = store
        .register_connector_configuration(&principal, &next_version)
        .await
        .unwrap();
    assert_eq!(second.version, 2);
    assert_eq!(second.configuration_digest, first.configuration_digest);

    let foreign = PrincipalId::new(format!("connector-foreign-{}", Uuid::now_v7())).unwrap();
    assert!(matches!(
        store
            .register_connector_configuration(&foreign, &next_version)
            .await,
        Err(StoreError::PrincipalMismatch)
    ));

    let row = sqlx::query(
        "SELECT connector_id, version FROM connector_configuration_versions \
         WHERE connector_id = $1 AND version = 1",
    )
    .bind(request.connector_id.as_str())
    .fetch_one(store.pool())
    .await
    .unwrap();
    let update = sqlx::query(
        "UPDATE connector_configuration_versions SET configuration_digest = 'sha256:tampered' \
         WHERE connector_id = $1 AND version = $2",
    )
    .bind(row.get::<String, _>("connector_id"))
    .bind(row.get::<i64, _>("version"))
    .execute(store.pool())
    .await
    .expect_err("immutable connector configuration version must reject mutation");
    assert_eq!(
        update.as_database_error().unwrap().code().as_deref(),
        Some("55000")
    );
}

#[tokio::test]
async fn public_context_array_registration_persists_the_normalized_schema_and_replays() {
    let Some(database_url) = std::env::var("DATABASE_URL").ok() else {
        eprintln!("SKIP connector_registration: DATABASE_URL is not set");
        return;
    };
    let store = PostgresStore::connect(&database_url).await.unwrap();
    let principal = PrincipalId::new(format!("connector-owner-{}", Uuid::now_v7())).unwrap();
    let request = public_context_array_registration("register-context-array-v1");

    let first = store
        .register_connector_configuration(&principal, &request)
        .await
        .unwrap();
    let replay = store
        .register_connector_configuration(&principal, &request)
        .await
        .unwrap();
    assert_eq!(replay, first);

    let row = sqlx::query(
        "SELECT artifact_schema FROM context_definitions \
         WHERE connector_id = $1 AND configuration_version = $2 \
           AND role_id = 'review-context' AND evidence_type = 'review.thread.v1'",
    )
    .bind(request.connector_id.as_str())
    .bind(1_i64)
    .fetch_one(store.pool())
    .await
    .unwrap();
    assert_eq!(
        row.get::<serde_json::Value, _>("artifact_schema"),
        json!({"type": "array", "items": {"type": "string"}})
    );
}
