use std::collections::BTreeMap;

use serde_json::{Value, json};

use kiteframe::{
    ApplicationCommand, ChannelRole, ClosedSchema, ConnectorBinding, ConnectorConfiguration,
    ConnectorEventReceipt, ConnectorId, ConnectorLimits, ConnectorRole, EventDefinition,
    IdempotencyKey, PostgresStore, PrincipalId, ProtocolError, ReceiveConnectorEvent,
    RegisterConnectorConfiguration, StoreError, TaskStart, V1Adapter,
};
use sqlx::Row;
use uuid::Uuid;

fn event_payload(event_type: &str, data: Value) -> Value {
    json!({
        "connectorId": "review-ingress",
        "configurationVersion": 1,
        "bindingId": "review-change",
        "providerDeliveryId": "delivery-42",
        "eventType": event_type,
        "data": data,
    })
}

#[test]
fn github_and_slo_semantic_events_decode_through_one_closed_acp_ingress() {
    let github = event_payload(
        "review.pull_request.changed.v1",
        json!({"repository": "acme/payments", "pullRequest": 42}),
    );
    let slo = event_payload(
        "service.slo.burn_rate_exceeded.v1",
        json!({"service": "payments", "burnRate": 14}),
    );

    for (event_type, payload) in [
        ("review.pull_request.changed.v1", github),
        ("service.slo.burn_rate_exceeded.v1", slo),
    ] {
        let ApplicationCommand::ReceiveConnectorEvent(event) =
            V1Adapter::decode_extension("_kiteframe/connector/event", payload.clone())
                .expect("semantic event decodes through the ACP ingress seam")
        else {
            panic!("expected semantic-event ingress command");
        };
        assert_eq!(event.event_type, event_type);
        assert_eq!(event.configuration_version, 1);
        assert_eq!(event.binding_id, "review-change");
        assert_eq!(event.provider_delivery_id, "delivery-42");

        let mut spoofed_principal = payload;
        spoofed_principal["principal"] = json!("spoofed-principal");
        assert!(matches!(
            V1Adapter::decode_extension("_kiteframe/connector/event", spoofed_principal),
            Err(ProtocolError::InvalidPayload(_))
        ));
    }

    #[cfg(feature = "acp-v2")]
    {
        use kiteframe::{ProtocolAdapter, V2Adapter};

        let payload = event_payload(
            "review.pull_request.changed.v1",
            json!({"repository": "acme/payments", "pullRequest": 42}),
        );
        let ApplicationCommand::ReceiveConnectorEvent(v1) =
            V1Adapter::decode_extension("_kiteframe/connector/event", payload.clone()).unwrap()
        else {
            panic!("expected v1 semantic-event ingress command");
        };
        let ApplicationCommand::ReceiveConnectorEvent(v2) = V2Adapter::new(true)
            .decode_extension("_kiteframe/connector/event", payload.clone())
            .expect("v2 decodes the same semantic-event ingress command")
        else {
            panic!("expected v2 semantic-event ingress command");
        };
        assert_eq!(v2, v1);
        assert!(matches!(
            V2Adapter::new(false).decode_extension("_kiteframe/connector/event", payload),
            Err(ProtocolError::V2Disabled)
        ));
    }
}

fn registration(
    connector_id: ConnectorId,
    binding_id: &str,
    event_type: &str,
    schema: ClosedSchema,
) -> RegisterConnectorConfiguration {
    RegisterConnectorConfiguration {
        connector_id,
        idempotency_key: IdempotencyKey::new("register-event-ingress-v1").unwrap(),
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
                role_id: "event-channel".to_owned(),
                event_definitions: vec![EventDefinition {
                    event_type: event_type.to_owned(),
                    data_schema: schema,
                    max_normalized_bytes: 16_384,
                }],
            })],
            bindings: vec![ConnectorBinding {
                binding_id: binding_id.to_owned(),
                channel_role_id: "event-channel".to_owned(),
                event_type: event_type.to_owned(),
                correlation_paths: vec!["/subject".to_owned()],
                task_start: TaskStart::Disabled,
            }],
        },
    }
}

fn event_schema(name: &str) -> ClosedSchema {
    ClosedSchema::object(
        name,
        BTreeMap::from([
            ("subject".to_owned(), ClosedSchema::string()),
            ("observedAt".to_owned(), ClosedSchema::string()),
            ("value".to_owned(), ClosedSchema::integer()),
        ]),
    )
}

fn received_event(
    connector_id: ConnectorId,
    version: u64,
    binding_id: &str,
    provider_delivery_id: &str,
    event_type: &str,
    data: Value,
) -> ReceiveConnectorEvent {
    ReceiveConnectorEvent {
        connector_id,
        configuration_version: version,
        binding_id: binding_id.to_owned(),
        provider_delivery_id: provider_delivery_id.to_owned(),
        event_type: event_type.to_owned(),
        data,
    }
}

#[test]
fn semantic_event_ingress_migration_persists_only_normalized_or_bounded_rejection_records() {
    let migration = std::fs::read_to_string("migrations/0021_semantic_event_ingress.sql")
        .expect("semantic event ingress migration exists");
    for required in [
        "CREATE TABLE semantic_event_binding_cursors",
        "CREATE TABLE semantic_event_deliveries",
        "provider_delivery_id",
        "request_digest",
        "event_cursor",
        "rejection_metadata_bytes",
        "semantic_event_deliveries_binding_cursor_unique",
        "reject_semantic_event_delivery_mutation",
    ] {
        assert!(
            migration.contains(required),
            "missing ingress guard: {required}"
        );
    }
}

#[tokio::test]
async fn authenticated_github_and_slo_events_share_durable_provider_neutral_admission() {
    let Some(database_url) = std::env::var("DATABASE_URL").ok() else {
        eprintln!("SKIP event_ingress: DATABASE_URL is not set");
        return;
    };
    let store = PostgresStore::connect(&database_url).await.unwrap();
    let owner = PrincipalId::new(format!("event-owner-{}", Uuid::now_v7())).unwrap();

    let github_connector =
        ConnectorId::new(format!("github-ingress-{}", Uuid::now_v7().simple())).unwrap();
    let github = registration(
        github_connector.clone(),
        "github-review",
        "review.pull_request.changed.v1",
        event_schema("github-review"),
    );
    let github_version = store
        .register_connector_configuration(&owner, &github)
        .await
        .unwrap()
        .version;
    let first = received_event(
        github_connector.clone(),
        github_version,
        "github-review",
        "github-delivery-42",
        "review.pull_request.changed.v1",
        json!({
            "subject": "acme/payments#42",
            "observedAt": "2099-01-01T00:00:00Z",
            "value": 1,
        }),
    );
    let accepted = store.receive_connector_event(&owner, &first).await.unwrap();
    let ConnectorEventReceipt::Accepted(accepted) = accepted else {
        panic!("valid GitHub-shaped event is accepted");
    };
    assert_eq!(accepted.cursor, 1);
    assert_eq!(
        store.receive_connector_event(&owner, &first).await.unwrap(),
        ConnectorEventReceipt::Accepted(accepted.clone())
    );

    let changed_delivery = received_event(
        github_connector.clone(),
        github_version,
        "github-review",
        "github-delivery-42",
        "review.pull_request.changed.v1",
        json!({
            "subject": "acme/payments#42",
            "observedAt": "2099-01-01T00:00:00Z",
            "value": 2,
        }),
    );
    assert!(matches!(
        store
            .receive_connector_event(&owner, &changed_delivery)
            .await,
        Err(StoreError::IdempotencyConflict)
    ));

    let later_kernel_receipt = received_event(
        github_connector.clone(),
        github_version,
        "github-review",
        "github-delivery-43",
        "review.pull_request.changed.v1",
        json!({
            "subject": "acme/payments#42",
            "observedAt": "1900-01-01T00:00:00Z",
            "value": 3,
        }),
    );
    let ConnectorEventReceipt::Accepted(later) = store
        .receive_connector_event(&owner, &later_kernel_receipt)
        .await
        .unwrap()
    else {
        panic!("second valid GitHub-shaped event is accepted");
    };
    assert_eq!(
        later.cursor, 2,
        "kernel receipt order ignores provider time"
    );

    let rejected = received_event(
        github_connector.clone(),
        github_version,
        "github-review",
        "github-delivery-rejected",
        "review.pull_request.changed.v1",
        json!({
            "subject": "acme/payments#42",
            "observedAt": "2099-01-01T00:00:00Z",
            "value": 4,
            "rawPayload": "never persist this rejected value",
        }),
    );
    assert!(matches!(
        store
            .receive_connector_event(&owner, &rejected)
            .await
            .unwrap(),
        ConnectorEventReceipt::Rejected(_)
    ));
    let rejected_row = sqlx::query(
        "SELECT normalized_event, rejection_metadata, rejection_metadata_bytes \
         FROM semantic_event_deliveries \
         WHERE connector_id = $1 AND configuration_version = $2 AND binding_id = $3 \
           AND provider_delivery_id = $4",
    )
    .bind(github_connector.as_str())
    .bind(i64::try_from(github_version).unwrap())
    .bind("github-review")
    .bind("github-delivery-rejected")
    .fetch_one(store.pool())
    .await
    .unwrap();
    assert_eq!(
        rejected_row.get::<Option<Value>, _>("normalized_event"),
        None
    );
    assert!(
        !rejected_row
            .get::<Option<Value>, _>("rejection_metadata")
            .unwrap_or_default()
            .to_string()
            .contains("never persist this rejected value")
    );
    assert!(rejected_row.get::<i64, _>("rejection_metadata_bytes") <= 4_096);

    let slo_connector =
        ConnectorId::new(format!("slo-ingress-{}", Uuid::now_v7().simple())).unwrap();
    let slo = registration(
        slo_connector.clone(),
        "slo-burn-rate",
        "service.slo.burn_rate_exceeded.v1",
        event_schema("slo-burn-rate"),
    );
    let slo_version = store
        .register_connector_configuration(&owner, &slo)
        .await
        .unwrap()
        .version;
    let slo_event = received_event(
        slo_connector,
        slo_version,
        "slo-burn-rate",
        "slo-delivery-17",
        "service.slo.burn_rate_exceeded.v1",
        json!({
            "subject": "payments-api",
            "observedAt": "1970-01-01T00:00:00Z",
            "value": 14,
        }),
    );
    assert!(matches!(
        store
            .receive_connector_event(&owner, &slo_event)
            .await
            .unwrap(),
        ConnectorEventReceipt::Accepted(_)
    ));

    let foreign = PrincipalId::new(format!("event-foreign-{}", Uuid::now_v7())).unwrap();
    assert!(matches!(
        store.receive_connector_event(&foreign, &first).await,
        Err(StoreError::PrincipalMismatch)
    ));
}
