#![cfg(feature = "test-support")]

#[path = "support/slice4_context_recovery_scenarios.rs"]
mod slice4_context_recovery_scenarios;
#[path = "support/slice4_event_recovery_scenarios.rs"]
mod slice4_event_recovery_scenarios;
#[path = "support/slice4_harness_event_scenarios.rs"]
mod slice4_harness_event_scenarios;
#[path = "support/slice4_proof.rs"]
#[allow(dead_code)]
mod slice4_proof;
#[path = "support/slice4_public_ingress_scenarios.rs"]
mod slice4_public_ingress_scenarios;

use slice4_proof::{
    AcceptedDeliveryKey, DownstreamFingerprintQueries, DownstreamFingerprintQuery,
    DownstreamStateFingerprint, ISOLATED_DATABASE_TOKEN_ENV, fingerprint_slice4_state,
    required_database_url_from, required_isolation_token_from,
    verify_isolated_database_pre_migration,
};
use sqlx::Row;
use sqlx::postgres::PgPoolOptions;
use std::sync::Arc;

/// Executable Slice 4 release boundary; it fails before migrations unless CI's
/// helper issued this exact empty marked PostgreSQL 16 database.
#[tokio::test]
#[ignore = "requires a helper-created, PG16-marked empty database"]
async fn slice4_cumulative_release_gate() {
    let database_url = required_database_url_from(std::env::var("DATABASE_URL").ok())
        .expect("slice4 gate requires helper-issued DATABASE_URL");
    let token = required_isolation_token_from(std::env::var(ISOLATED_DATABASE_TOKEN_ENV).ok())
        .expect("slice4 gate requires helper-issued KITEFRAME_ISOLATED_DATABASE_TOKEN");
    let pool = PgPoolOptions::new()
        .max_connections(1)
        .connect(&database_url)
        .await
        .expect("connect before migrations");
    verify_isolated_database_pre_migration(&pool, &token)
        .await
        .expect("slice4 gate requires empty marked PostgreSQL 16 before migrations");
    pool.close().await;
    let store = Arc::new(
        kiteframe::PostgresStore::connect(&database_url)
            .await
            .expect("migrations apply on helper-created database"),
    );
    let public_ingress =
        slice4_public_ingress_scenarios::run_public_ingress_scenarios(store.clone()).await;
    assert_public_ingress_fingerprints(&store, &public_ingress).await;
    slice4_harness_event_scenarios::run_slice4_release_context_harness_scenarios().await;
    let context_recovery =
        slice4_context_recovery_scenarios::run_slice4_release_context_recovery_scenarios(
            store.clone(),
            &database_url,
        )
        .await;
    assert_context_recovery_fingerprints(&store, &context_recovery).await;
    let stale_event =
        slice4_event_recovery_scenarios::run_slice4_release_event_recovery_scenarios().await;
    assert_stale_event_recovery_fingerprint(&store, &stale_event).await;
    store.pool().close().await;
}

async fn assert_context_recovery_fingerprints(
    store: &kiteframe::PostgresStore,
    facts: &slice4_context_recovery_scenarios::ContextRecoveryScenarioFacts,
) {
    for fact in [
        &facts.reservation_pin,
        &facts.drift_replay,
        &facts.post_claim_replay,
        &facts.fresh_store_recovery,
        &facts.cancelled_late_result,
    ] {
        let reservation = sqlx::query(
            "SELECT id, task_id, command_id, connector_id, configuration_version, context_role_id, \
                    evidence_type, expected_task_revision, expected_command_revision, \
                    request_context_digest, context_definition_digest, subject_schema_digest, \
                    artifact_schema_digest \
             FROM context_command_reservations WHERE id = $1",
        )
        .bind(fact.reservation_id)
        .fetch_one(store.pool())
        .await
        .expect("0024 immutable reservation is present");
        assert_eq!(reservation.get::<uuid::Uuid, _>("task_id"), fact.task_id);
        assert_eq!(
            reservation.get::<uuid::Uuid, _>("command_id"),
            fact.command_id
        );
        assert_eq!(
            reservation.get::<i64, _>("expected_task_revision"),
            fact.expected_task_revision
        );
        assert_eq!(
            reservation.get::<i64, _>("expected_command_revision"),
            fact.expected_command_revision
        );
        assert_eq!(reservation.get::<i64, _>("configuration_version"), 1);
        assert_eq!(
            reservation.get::<String, _>("context_role_id"),
            "review-context"
        );
        assert!(
            !reservation.get::<String, _>("connector_id").is_empty()
                && !reservation.get::<String, _>("evidence_type").is_empty()
                && !reservation
                    .get::<String, _>("request_context_digest")
                    .is_empty()
                && !reservation
                    .get::<String, _>("context_definition_digest")
                    .is_empty()
                && !reservation
                    .get::<String, _>("subject_schema_digest")
                    .is_empty()
                && !reservation
                    .get::<String, _>("artifact_schema_digest")
                    .is_empty(),
            "0024 fingerprint retains every pinned connector/role/schema identity"
        );
        let command = sqlx::query("SELECT revision FROM agent_commands WHERE id = $1")
            .bind(fact.command_id)
            .fetch_one(store.pool())
            .await
            .expect("reserved command remains addressable");
        assert_eq!(command.get::<i64, _>("revision"), fact.command_revision);
        let task = sqlx::query("SELECT revision FROM user_tasks WHERE id = $1")
            .bind(fact.task_id)
            .fetch_one(store.pool())
            .await
            .expect("reserved task remains addressable");
        assert_eq!(task.get::<i64, _>("revision"), fact.task_revision);

        if let (Some(artifact_id), Some(dispatch_id), Some(state)) = (
            fact.artifact_id,
            fact.result_dispatch_id,
            fact.dispatch_state.as_deref(),
        ) {
            let artifact = sqlx::query(
                "SELECT task_id, command_id, configuration_version, context_role_id, evidence_type, \
                        metadata, source_digest, derived_digest, complete_digest, storage_reference \
                 FROM context_artifacts WHERE id = $1",
            )
            .bind(artifact_id)
            .fetch_one(store.pool())
            .await
            .expect("0026 artifact metadata and result pins persist");
            assert_eq!(artifact.get::<uuid::Uuid, _>("task_id"), fact.task_id);
            assert_eq!(artifact.get::<uuid::Uuid, _>("command_id"), fact.command_id);
            assert_eq!(artifact.get::<i64, _>("configuration_version"), 1);
            assert_eq!(
                artifact.get::<String, _>("context_role_id"),
                "review-context"
            );
            assert_eq!(
                artifact.get::<serde_json::Value, _>("metadata"),
                serde_json::json!({"text": "review thread summary"})
            );
            assert_eq!(
                artifact.get::<String, _>("source_digest"),
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
            );
            assert_eq!(
                artifact.get::<String, _>("derived_digest"),
                "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
            );
            assert_eq!(
                artifact.get::<String, _>("complete_digest"),
                "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc"
            );
            assert_eq!(
                artifact.get::<String, _>("storage_reference"),
                "context/review-thread-142"
            );
            let dispatch = sqlx::query(
                "SELECT reservation_id, artifact_id, task_id, command_id, expected_task_revision, \
                        expected_command_revision, state \
                 FROM context_result_dispatches WHERE id = $1",
            )
            .bind(dispatch_id)
            .fetch_one(store.pool())
            .await
            .expect("0026 result dispatch identity is durable");
            assert_eq!(
                dispatch.get::<uuid::Uuid, _>("reservation_id"),
                fact.reservation_id
            );
            assert_eq!(dispatch.get::<uuid::Uuid, _>("artifact_id"), artifact_id);
            assert_eq!(dispatch.get::<uuid::Uuid, _>("task_id"), fact.task_id);
            assert_eq!(dispatch.get::<uuid::Uuid, _>("command_id"), fact.command_id);
            assert_eq!(
                dispatch.get::<i64, _>("expected_task_revision"),
                fact.expected_task_revision
            );
            assert_eq!(
                dispatch.get::<i64, _>("expected_command_revision"),
                fact.expected_command_revision
            );
            assert_eq!(dispatch.get::<String, _>("state"), state);
        }
    }
}

async fn assert_stale_event_recovery_fingerprint(
    store: &kiteframe::PostgresStore,
    facts: &slice4_event_recovery_scenarios::EventRecoveryScenarioFacts,
) {
    let fingerprint = fingerprint_slice4_state(
        store.pool(),
        facts.task_id,
        Some(AcceptedDeliveryKey {
            connector_id: &facts.connector_id,
            configuration_version: facts.configuration_version,
            binding_id: &facts.binding_id,
            provider_delivery_id: &facts.provider_delivery_id,
        }),
        DownstreamFingerprintQueries {
            event_dispatch: Some(DownstreamFingerprintQuery::new(
                "SELECT jsonb_build_object(\
                    'connectorId', dispatch.connector_id, \
                    'configurationVersion', dispatch.configuration_version, \
                    'bindingId', dispatch.binding_id, \
                    'providerDeliveryId', dispatch.provider_delivery_id, \
                    'eventCursor', dispatch.event_cursor, \
                    'state', dispatch.state, \
                    'matchedWaitId', dispatch.matched_wait_id, \
                    'reservedTaskRevision', dispatch.reserved_task_revision, \
                    'reservedCommandRevision', dispatch.reserved_command_revision, \
                    'reservedAt', (dispatch.reserved_at IS NOT NULL), \
                    'staleReason', dispatch.stale_reason, \
                    'staleAt', (dispatch.stale_at IS NOT NULL)\
                 ) AS fingerprint \
                 FROM semantic_event_dispatches AS dispatch \
                 JOIN durable_event_waits AS wait ON wait.id = dispatch.matched_wait_id \
                 WHERE wait.task_id = $1",
            )),
            ..DownstreamFingerprintQueries::default()
        },
    )
    .await
    .expect("stale recovery fingerprint reads all durable authority rows");
    assert_eq!(fingerprint.task.revision, 3);
    assert_eq!(fingerprint.task.state, "running");
    assert_eq!(fingerprint.task.operational_status, "waiting_for_event");
    assert_eq!(fingerprint.runtime_snapshot.task_revision, 3);
    assert_eq!(fingerprint.goal.phase, "active");
    assert_eq!(fingerprint.goal.revision, 2);
    assert_eq!(
        fingerprint.delivery.as_ref().map(|row| &row.connector_id),
        Some(&facts.connector_id)
    );
    assert_eq!(
        fingerprint
            .delivery
            .as_ref()
            .map(|row| row.configuration_version),
        Some(facts.configuration_version)
    );
    assert_eq!(
        fingerprint
            .delivery
            .as_ref()
            .map(|row| row.binding_id.as_str()),
        Some(facts.binding_id.as_str())
    );
    assert_eq!(
        fingerprint
            .delivery
            .as_ref()
            .map(|row| row.provider_delivery_id.as_str()),
        Some(facts.provider_delivery_id.as_str())
    );
    assert_eq!(
        fingerprint
            .delivery
            .as_ref()
            .and_then(|row| row.event_cursor),
        Some(2)
    );
    assert_eq!(
        fingerprint
            .delivery
            .as_ref()
            .map(|row| row.event_digest.as_str()),
        Some(facts.event_digest.as_str())
    );
    assert_eq!(
        fingerprint
            .binding_cursor
            .as_ref()
            .map(|row| row.last_cursor),
        Some(2)
    );
    assert_eq!(fingerprint.waits.len(), 1);
    assert_eq!(fingerprint.waits[0].state, "matched");
    assert_eq!(fingerprint.waits[0].after_cursor, 1);
    assert_eq!(fingerprint.waits[0].matched_event_cursor, Some(2));
    assert_eq!(fingerprint.waits[0].expected_task_revision, 1);
    assert_eq!(fingerprint.waits[0].expected_command_revision, 0);
    assert_eq!(fingerprint.transitions.len(), 1);
    assert_eq!(
        fingerprint
            .transitions
            .iter()
            .map(|row| (
                row.idempotency_key.as_str(),
                row.source_event_id.as_deref(),
                row.expected_task_revision,
                row.committed_task_revision,
            ))
            .collect::<Vec<_>>(),
        vec![("event-wait-start", None, 0, 1)],
        "the stale semantic event never adds a task transition"
    );
    assert_eq!(
        fingerprint.event_dispatch,
        DownstreamStateFingerprint::Rows(vec![serde_json::json!({
            "connectorId": facts.connector_id,
            "configurationVersion": facts.configuration_version,
            "bindingId": facts.binding_id,
            "providerDeliveryId": facts.provider_delivery_id,
            "eventCursor": 2,
            "state": "stale",
            "matchedWaitId": fingerprint.waits[0].id,
            "reservedTaskRevision": 1,
            "reservedCommandRevision": 0,
            "reservedAt": true,
            "staleReason": "task_revision_mismatch",
            "staleAt": true,
        })])
    );
}

/// Verifies the whole durable public-ingress tuple, rather than treating a
/// successful public call or a nonempty table as release evidence.
async fn assert_public_ingress_fingerprints(
    store: &kiteframe::PostgresStore,
    facts: &slice4_public_ingress_scenarios::PublicIngressScenarioFacts,
) {
    let context = sqlx::query(
        "SELECT connector_id, configuration_version, role_id, evidence_type, artifact_schema \
         FROM context_definitions \
         WHERE connector_id = $1 AND configuration_version = $2 AND role_id = 'review-context' \
           AND evidence_type = $3",
    )
    .bind(&facts.context.connector_id)
    .bind(i64::try_from(facts.context.configuration_version).expect("version fits i64"))
    .bind(&facts.context.evidence_type)
    .fetch_one(store.pool())
    .await
    .expect("public context registration has one pinned normalized definition");
    assert_eq!(
        context.get::<String, _>("connector_id"),
        facts.context.connector_id
    );
    assert_eq!(
        context.get::<i64, _>("configuration_version"),
        i64::try_from(facts.context.configuration_version).expect("version fits i64")
    );
    assert_eq!(context.get::<String, _>("role_id"), "review-context");
    assert_eq!(
        context.get::<String, _>("evidence_type"),
        facts.context.evidence_type
    );
    assert_eq!(
        context.get::<serde_json::Value, _>("artifact_schema"),
        facts.context.artifact_schema
    );

    assert_public_delivery_fingerprint(store, &facts.github, "accepted").await;
    assert_public_delivery_fingerprint(
        store,
        &facts.github_same_content_distinct_delivery,
        "accepted",
    )
    .await;
    assert_public_delivery_fingerprint(store, &facts.slo, "accepted").await;
    assert_eq!(facts.github.cursor, 1);
    assert_eq!(facts.github_same_content_distinct_delivery.cursor, 2);
    assert_eq!(
        facts.github.event_digest, facts.github_same_content_distinct_delivery.event_digest,
        "equal normalized GitHub content has one digest but separate provider identities"
    );
    assert_ne!(
        facts.github.semantic_event_id,
        facts
            .github_same_content_distinct_delivery
            .semantic_event_id,
        "semantic event identity is delivery scoped"
    );
}

async fn assert_public_delivery_fingerprint(
    store: &kiteframe::PostgresStore,
    fact: &slice4_public_ingress_scenarios::PublicDeliveryFact,
    expected_outcome: &str,
) {
    let delivery = sqlx::query(
        "SELECT connector_id, configuration_version, binding_id, provider_delivery_id, outcome, \
                event_cursor, event_digest \
         FROM semantic_event_deliveries \
         WHERE connector_id = $1 AND configuration_version = $2 AND binding_id = $3 \
           AND provider_delivery_id = $4",
    )
    .bind(&fact.connector_id)
    .bind(i64::try_from(fact.configuration_version).expect("version fits i64"))
    .bind(&fact.binding_id)
    .bind(&fact.provider_delivery_id)
    .fetch_one(store.pool())
    .await
    .expect("accepted public delivery persists its full immutable tuple");
    assert_eq!(delivery.get::<String, _>("connector_id"), fact.connector_id);
    assert_eq!(
        delivery.get::<i64, _>("configuration_version"),
        i64::try_from(fact.configuration_version).expect("version fits i64")
    );
    assert_eq!(delivery.get::<String, _>("binding_id"), fact.binding_id);
    assert_eq!(
        delivery.get::<String, _>("provider_delivery_id"),
        fact.provider_delivery_id
    );
    assert_eq!(delivery.get::<String, _>("outcome"), expected_outcome);
    assert_eq!(delivery.get::<i64, _>("event_cursor"), fact.cursor as i64);
    assert_eq!(delivery.get::<String, _>("event_digest"), fact.event_digest);

    let cursor = sqlx::query(
        "SELECT last_cursor FROM semantic_event_binding_cursors \
         WHERE connector_id = $1 AND configuration_version = $2 AND binding_id = $3",
    )
    .bind(&fact.connector_id)
    .bind(i64::try_from(fact.configuration_version).expect("version fits i64"))
    .bind(&fact.binding_id)
    .fetch_one(store.pool())
    .await
    .expect("accepted delivery advances its own binding cursor");
    assert!(
        cursor.get::<i64, _>("last_cursor") >= fact.cursor as i64,
        "binding cursor retains the accepted delivery cursor"
    );

    let dispatch = sqlx::query(
        "SELECT event_cursor, state, matched_wait_id, reserved_task_revision, \
                reserved_command_revision, stale_reason, stale_at \
         FROM semantic_event_dispatches \
         WHERE connector_id = $1 AND configuration_version = $2 AND binding_id = $3 \
           AND provider_delivery_id = $4",
    )
    .bind(&fact.connector_id)
    .bind(i64::try_from(fact.configuration_version).expect("version fits i64"))
    .bind(&fact.binding_id)
    .bind(&fact.provider_delivery_id)
    .fetch_one(store.pool())
    .await
    .expect("accepted delivery persists a recoverable dispatch row");
    assert_eq!(dispatch.get::<i64, _>("event_cursor"), fact.cursor as i64);
    assert_eq!(dispatch.get::<String, _>("state"), "unmatched");
    assert_eq!(
        dispatch.get::<Option<uuid::Uuid>, _>("matched_wait_id"),
        None
    );
    assert_eq!(
        dispatch.get::<Option<i64>, _>("reserved_task_revision"),
        None
    );
    assert_eq!(
        dispatch.get::<Option<i64>, _>("reserved_command_revision"),
        None
    );
    assert_eq!(dispatch.get::<Option<String>, _>("stale_reason"), None);
    assert_eq!(
        dispatch.get::<Option<time::OffsetDateTime>, _>("stale_at"),
        None
    );
}
