use std::borrow::Cow;
use std::sync::Arc;

use kiteframe::{
    AgentCommandId, CreateSession, PostgresStore, PrincipalId, SessionId, StoreError, UserTaskId,
    harness::{
        HarnessApprovalDecision, HarnessEventEnvelope, HarnessInvocationEvent, HarnessInvocationId,
        HarnessProfileId, HarnessTransport,
    },
    store::{
        HarnessInvocationEventRecord, HarnessInvocationState, HarnessInvocationView,
        HarnessPluginRegistration, PrepareHarnessInvocation,
    },
};
use serde_json::json;
use sqlx::{PgPool, postgres::PgPoolOptions};
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!();

type HarnessInvocationUpgradeRow = (
    String,
    bool,
    Option<String>,
    Option<serde_json::Value>,
    String,
    serde_json::Value,
);

struct IsolatedMigrationDatabase {
    admin_url: url::Url,
    database_name: String,
    database_url: String,
    pool: PgPool,
}

impl IsolatedMigrationDatabase {
    async fn new() -> Option<Self> {
        let database_url = std::env::var("DATABASE_URL").ok()?;
        let mut admin_url = url::Url::parse(&database_url).expect("database URL");
        admin_url.set_path("/postgres");
        let database_name = format!("kiteframe_harness_migration_{}", Uuid::now_v7().simple());
        let admin = PgPoolOptions::new()
            .max_connections(1)
            .connect(admin_url.as_str())
            .await
            .expect("connect database administrator");
        sqlx::query(&format!("CREATE DATABASE \"{database_name}\""))
            .execute(&admin)
            .await
            .expect("create isolated migration database");
        admin.close().await;

        let mut isolated_url = admin_url.clone();
        isolated_url.set_path(&format!("/{database_name}"));
        let database_url = isolated_url.to_string();
        let pool = PgPoolOptions::new()
            .max_connections(1)
            .connect(&database_url)
            .await
            .expect("connect isolated migration database");
        Some(Self {
            admin_url,
            database_name,
            database_url,
            pool,
        })
    }

    async fn drop(self) {
        self.pool.close().await;
        let admin = PgPoolOptions::new()
            .max_connections(1)
            .connect(self.admin_url.as_str())
            .await
            .expect("reconnect database administrator");
        sqlx::query(&format!(
            "DROP DATABASE \"{}\" WITH (FORCE)",
            self.database_name
        ))
        .execute(&admin)
        .await
        .expect("drop isolated migration database");
        admin.close().await;
    }
}

struct HarnessStoreFixture {
    store: Arc<PostgresStore>,
    pool: PgPool,
    session_id: SessionId,
    task_id: UserTaskId,
    command_id: AgentCommandId,
    transition_id: Uuid,
    profile_id: HarnessProfileId,
    profile_digest: String,
}

impl HarnessStoreFixture {
    async fn new() -> Option<Self> {
        let Some(database_url) = std::env::var("DATABASE_URL").ok() else {
            eprintln!("SKIP harness_store: DATABASE_URL is not set");
            return None;
        };
        let store = Arc::new(PostgresStore::connect(&database_url).await.unwrap());
        let principal = PrincipalId::new(format!("harness-store-{}", Uuid::now_v7())).unwrap();
        let task_principal = principal.as_str().to_owned();
        let session = store
            .create_session(CreateSession {
                principal,
                working_directory: "/harness-store".to_owned(),
                retention_until: OffsetDateTime::now_utc() + Duration::days(1),
            })
            .await
            .unwrap();
        let pool = store.pool().clone();
        let definition_id = Uuid::now_v7();
        let task_id = Uuid::now_v7();
        let transition_id = Uuid::now_v7();
        let command_id = AgentCommandId::new(Uuid::now_v7());
        sqlx::query(
            "INSERT INTO workflow_definitions \
             (id, name, version, definition_hash, source, compiled_definition, tool_bindings, definition_kind) \
             VALUES ($1, $2, 1, $3, 'agent example {}', '{}'::jsonb, '[]'::jsonb, 'agent')",
        )
        .bind(definition_id)
        .bind(format!("harness-store-{}", Uuid::now_v7()))
        .bind(format!("sha256:{}", Uuid::now_v7()))
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO user_tasks \
             (id, session_id, principal, definition_id, submission_idempotency_key, request_digest, target, preferences) \
             VALUES ($1, $2, $3, $4, $5, 'sha256:task', '{}'::jsonb, '{}'::jsonb)",
        )
        .bind(task_id)
        .bind(session.id.as_uuid())
        .bind(task_principal)
        .bind(definition_id)
        .bind(format!("submit-{}", Uuid::now_v7()))
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO agent_transitions \
             (id, task_id, idempotency_key, request_digest, expected_task_revision, expected_goal_revision, \
              committed_task_revision, committed_goal_revision, snapshot_digest, command_digests) \
             VALUES ($1, $2, $3, 'sha256:transition', 0, 0, 1, 0, 'sha256:snapshot', '[]'::jsonb)",
        )
        .bind(transition_id)
        .bind(task_id)
        .bind(format!("transition-{}", Uuid::now_v7()))
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO agent_commands \
             (id, task_id, transition_id, ordinal, schema_version, runtime_key, command_kind, payload, payload_digest) \
             VALUES ($1, $2, $3, 0, 1, 'harness:store', 'invoke_harness', $4, 'sha256:command')",
        )
        .bind(command_id.as_uuid())
        .bind(task_id)
        .bind(transition_id)
        .bind(json!({"type": "invoke_harness", "payload": {}}))
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "UPDATE agent_commands SET state = 'claimed', claimant = 'harness-store-test' WHERE id = $1",
        )
        .bind(command_id.as_uuid())
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "UPDATE user_tasks SET state = 'running', operational_status = 'runnable', revision = 1 \
             WHERE id = $1",
        )
        .bind(task_id)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("INSERT INTO goal_states (task_id, phase) VALUES ($1, 'active')")
            .bind(task_id)
            .execute(&pool)
            .await
            .unwrap();
        let profile_id = HarnessProfileId::new(format!("test-harness-{}", Uuid::now_v7())).unwrap();
        let profile_digest = "sha256:profile-a".to_owned();
        store
            .register_harness_plugin(HarnessPluginRegistration {
                profile_id: profile_id.clone(),
                profile_digest: profile_digest.clone(),
                source_repository: "https://example.test/harness".to_owned(),
                source_revision: "0123456789abcdef0123456789abcdef01234567".to_owned(),
                transport: HarnessTransport::AcpStdio,
                enabled: true,
            })
            .await
            .unwrap();
        Some(Self {
            store,
            pool,
            session_id: session.id,
            task_id: UserTaskId::new(task_id),
            command_id,
            transition_id,
            profile_id,
            profile_digest,
        })
    }

    async fn prepare_with(
        &self,
        invocation_id: &HarnessInvocationId,
        payload_digest: &str,
    ) -> Result<HarnessInvocationView, StoreError> {
        self.prepare_for(&self.command_id, invocation_id, payload_digest)
            .await
    }

    async fn prepare_for(
        &self,
        command_id: &AgentCommandId,
        invocation_id: &HarnessInvocationId,
        payload_digest: &str,
    ) -> Result<HarnessInvocationView, StoreError> {
        self.store
            .prepare_harness_invocation(PrepareHarnessInvocation {
                invocation_id,
                command_id,
                command_revision: 0,
                profile_id: &self.profile_id,
                profile_digest: &self.profile_digest,
                payload_digest,
            })
            .await
    }

    async fn prepare(&self, payload_digest: &str) -> Result<HarnessInvocationView, StoreError> {
        self.prepare_with(&HarnessInvocationId::new(Uuid::now_v7()), payload_digest)
            .await
    }

    async fn prepare_with_persisted_limit_for_test(
        &self,
        invocation_id: &HarnessInvocationId,
        payload_digest: &str,
        max_pre_accept_attempts: i64,
    ) -> HarnessInvocationView {
        sqlx::query(
            "INSERT INTO harness_invocations \
             (invocation_id, command_id, command_revision, profile_id, profile_digest, payload_digest, \
              state, attempt, prompt_accepted, max_pre_accept_attempts) \
             VALUES ($1, $2, 0, $3, $4, $5, 'prepared', 0, FALSE, $6)",
        )
        .bind(invocation_id.as_uuid())
        .bind(self.command_id.as_uuid())
        .bind(self.profile_id.as_str())
        .bind(&self.profile_digest)
        .bind(payload_digest)
        .bind(max_pre_accept_attempts)
        .execute(&self.pool)
        .await
        .unwrap();
        self.store
            .harness_invocation_for_command_revision(&self.command_id, 0)
            .await
            .unwrap()
            .unwrap()
    }

    async fn additional_command(&self) -> AgentCommandId {
        let command_id = AgentCommandId::new(Uuid::now_v7());
        let ordinal: i32 = sqlx::query_scalar(
            "SELECT COALESCE(MAX(ordinal), -1) + 1 FROM agent_commands WHERE transition_id = $1",
        )
        .bind(self.transition_id)
        .fetch_one(&self.pool)
        .await
        .unwrap();
        let runtime_key = format!("harness:store:{}", command_id.as_uuid());
        sqlx::query(
            "INSERT INTO agent_commands \
             (id, task_id, transition_id, ordinal, schema_version, runtime_key, command_kind, payload, payload_digest) \
             SELECT $1, task_id, $2, $3, 1, $4, 'invoke_harness', \
                    $5, 'sha256:command-second' \
             FROM agent_commands WHERE id = $6",
        )
        .bind(command_id.as_uuid())
        .bind(self.transition_id)
        .bind(ordinal)
        .bind(runtime_key)
        .bind(json!({"type": "invoke_harness", "payload": {}}))
        .bind(self.command_id.as_uuid())
        .execute(&self.pool)
        .await
        .unwrap();
        sqlx::query(
            "UPDATE agent_commands SET state = 'claimed', claimant = 'harness-store-test' WHERE id = $1",
        )
        .bind(command_id.as_uuid())
        .execute(&self.pool)
        .await
        .unwrap();
        command_id
    }

    fn event(
        &self,
        invocation_id: &HarnessInvocationId,
        sequence: u64,
        event: HarnessInvocationEvent,
    ) -> HarnessInvocationEventRecord {
        HarnessInvocationEventRecord::new(invocation_id.clone(), sequence, event).unwrap()
    }

    async fn append_approval_pair(
        &self,
        invocation_id: &HarnessInvocationId,
        request_id: &str,
        decision: HarnessApprovalDecision,
    ) -> Result<(), StoreError> {
        self.store
            .append_harness_invocation_event(&self.event(
                invocation_id,
                0,
                HarnessInvocationEvent::Started,
            ))
            .await?;
        self.store
            .append_harness_invocation_event(&self.event(
                invocation_id,
                1,
                HarnessInvocationEvent::ApprovalRequested {
                    request_id: request_id.to_owned(),
                    title: "Need permission".to_owned(),
                },
            ))
            .await?;
        self.store
            .append_harness_invocation_event(&self.event(
                invocation_id,
                2,
                HarnessInvocationEvent::ApprovalResolved {
                    request_id: request_id.to_owned(),
                    decision,
                },
            ))
            .await
    }

    async fn exclude_other_invocations(
        &self,
        keep: &[HarnessInvocationId],
    ) -> Vec<HarnessInvocationId> {
        let keep = keep
            .iter()
            .map(HarnessInvocationId::as_uuid)
            .collect::<Vec<_>>();
        sqlx::query_scalar::<_, Uuid>(
            "SELECT invocation_id FROM harness_invocations WHERE NOT (invocation_id = ANY($1))",
        )
        .bind(keep)
        .fetch_all(&self.pool)
        .await
        .unwrap()
        .into_iter()
        .map(HarnessInvocationId::new)
        .collect()
    }
}

async fn invocation_and_command_snapshot(
    fixture: &HarnessStoreFixture,
    invocation_id: &HarnessInvocationId,
) -> serde_json::Value {
    sqlx::query_scalar::<_, serde_json::Value>(
        "SELECT json_build_object(\
            'invocation', row_to_json(i), \
            'command', row_to_json(c)\
         ) \
         FROM harness_invocations i \
         JOIN agent_commands c ON c.id = i.command_id \
         WHERE i.invocation_id = $1",
    )
    .bind(invocation_id.as_uuid())
    .fetch_one(&fixture.pool)
    .await
    .unwrap()
}

#[test]
fn harness_migration_has_closed_state_and_identity_guards() {
    let sql = std::fs::read_to_string("migrations/0014_harness_plugins.sql")
        .expect("Task 2 harness migration exists");
    for required in [
        "CREATE TABLE harness_plugin_registrations",
        "CREATE TABLE harness_invocations",
        "CREATE TABLE harness_invocation_events",
        "outcome_unknown",
        "reject_harness_invocation_mutation",
        "reject_harness_invocation_event_mutation",
        "BEFORE UPDATE OR DELETE ON harness_invocations",
        "jsonb_typeof(event->'decision') = 'string'",
    ] {
        assert!(sql.contains(required), "missing schema guard: {required}");
    }
}

#[test]
fn terminal_replay_payload_is_immutable_journal_data() {
    let sql = std::fs::read_to_string("migrations/0015_harness_terminal_replay.sql")
        .expect("Task 4 terminal replay migration exists");
    for required in [
        "terminal_payload JSONB",
        "DISABLE TRIGGER harness_invocations_reject_invalid_update",
        "UPDATE harness_invocations",
        "harness-terminal:' || invocation_id::text",
        "terminal_payload IS NOT NULL",
        "terminal harness invocation is immutable",
    ] {
        assert!(
            sql.contains(required),
            "missing terminal replay guard: {required}"
        );
    }
    assert!(
        sql.find("UPDATE harness_invocations").unwrap()
            < sql
                .find("ADD CONSTRAINT harness_invocations_terminal_payload_check")
                .unwrap(),
        "terminal payloads must be backfilled before the constraint is enabled"
    );
}

#[test]
fn gate_a_migration_backfills_v1_event_identity_and_removes_zero_attestation() {
    let sql = std::fs::read_to_string("migrations/0016_harness_gate_a.sql")
        .expect("Gate A migration exists");
    for required in [
        "harness_event_envelope_digest_v1",
        "harness_event_is_closed_v1",
        "jsonb_typeof(event)",
        "event = '{\"type\":\"started\"}'::jsonb",
        "event = '{\"type\":\"cancelled\"}'::jsonb",
        "jsonb_typeof(event->'message') = 'string'",
        "event - 'type' - 'message'",
        "jsonb_typeof(event->'text') = 'string'",
        "event - 'type' - 'text'",
        "jsonb_typeof(event->'requestId') = 'string'",
        "event - 'type' - 'requestId' - 'title'",
        "jsonb_typeof(event->'decision') = 'string'",
        "event - 'type' - 'requestId' - 'decision'",
        "requestId",
        "allow_once",
        "reject_once",
        "harness event is not a closed v1 event",
        "DROP CONSTRAINT harness_invocation_events_event_check",
        "harness_invocation_events_v1_event_check",
        "protocolVersion",
        "invocationId",
        "sequence zero must be Started",
        "harness event sequence gap",
        "harness event replay differs from the durable event",
        "0000000000000000000000000000000000000000",
        "zero-revision builtin registration has durable invocations",
        "harness_plugin_registrations_nonzero_revision_check",
    ] {
        assert!(sql.contains(required), "missing Gate A guard: {required}");
    }
    let registrations_lock = sql
        .find("LOCK TABLE harness_plugin_registrations")
        .expect("registration table lock is explicit");
    let invocations_lock = sql
        .find("LOCK TABLE harness_invocations")
        .expect("invocation table lock is explicit");
    let events_lock = sql
        .find("LOCK TABLE harness_invocation_events")
        .expect("event table lock is explicit");
    assert!(
        registrations_lock < invocations_lock && invocations_lock < events_lock,
        "migration lock order must be registrations, invocations, then events"
    );
}

#[tokio::test]
async fn harness_receipt_closure_migrates_fresh_and_upgrades_through_0019() {
    let through_0019 = sqlx::migrate::Migrator {
        migrations: Cow::Owned(
            MIGRATOR
                .iter()
                .filter(|migration| migration.version <= 19)
                .cloned()
                .collect(),
        ),
        ..sqlx::migrate::Migrator::DEFAULT
    };
    let Some(fresh) = IsolatedMigrationDatabase::new().await else {
        eprintln!("SKIP harness receipt closure migration: DATABASE_URL is not set");
        return;
    };
    through_0019
        .run(&fresh.pool)
        .await
        .expect("fresh migrations through 0019 succeed");
    let fresh_versions: Vec<i64> =
        sqlx::query_scalar("SELECT version FROM _sqlx_migrations ORDER BY version")
            .fetch_all(&fresh.pool)
            .await
            .unwrap();
    assert_eq!(fresh_versions, (1..=19).collect::<Vec<_>>());
    fresh.drop().await;

    let Some(upgrade) = IsolatedMigrationDatabase::new().await else {
        unreachable!("DATABASE_URL was available for fresh migration");
    };
    let through_0017 = sqlx::migrate::Migrator {
        migrations: Cow::Owned(
            MIGRATOR
                .iter()
                .filter(|migration| migration.version <= 17)
                .cloned()
                .collect(),
        ),
        ..sqlx::migrate::Migrator::DEFAULT
    };
    through_0017
        .run(&upgrade.pool)
        .await
        .expect("historical migrations through 0017 succeed");
    let session_id = Uuid::now_v7();
    let definition_id = Uuid::now_v7();
    let task_id = Uuid::now_v7();
    let transition_id = Uuid::now_v7();
    let profile_id = format!("v17-exhaustion-{}", Uuid::now_v7());
    let profile_digest = "sha256:v17-profile";
    sqlx::query(
        "INSERT INTO sessions (id, principal, working_directory, retention_until) \
         VALUES ($1, 'v17-migration', '/v17-migration', CURRENT_TIMESTAMP + INTERVAL '1 day')",
    )
    .bind(session_id)
    .execute(&upgrade.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO workflow_definitions \
         (id, name, version, definition_hash, source, compiled_definition, tool_bindings, definition_kind) \
         VALUES ($1, 'v17-exhaustion', 1, 'sha256:v17-definition', 'agent {}', '{}'::jsonb, '[]'::jsonb, 'agent')",
    )
    .bind(definition_id)
    .execute(&upgrade.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO user_tasks \
         (id, session_id, principal, definition_id, submission_idempotency_key, request_digest, target, preferences) \
         VALUES ($1, $2, 'v17-migration', $3, 'v17-submit', 'sha256:v17-task', '{}'::jsonb, '{}'::jsonb)",
    )
    .bind(task_id)
    .bind(session_id)
    .bind(definition_id)
    .execute(&upgrade.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO agent_transitions \
         (id, task_id, idempotency_key, request_digest, expected_task_revision, expected_goal_revision, \
          committed_task_revision, committed_goal_revision, snapshot_digest, command_digests) \
         VALUES ($1, $2, 'v17-transition', 'sha256:v17-transition', 0, 0, 1, 0, 'sha256:v17-snapshot', '[]'::jsonb)",
    )
    .bind(transition_id)
    .bind(task_id)
    .execute(&upgrade.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO harness_plugin_registrations \
         (profile_id, protocol_version, profile_digest, source_repository, source_revision, transport, enabled) \
         VALUES ($1, 1, $2, 'https://example.test/v17', '0123456789abcdef0123456789abcdef01234567', 'acp_stdio', TRUE)",
    )
    .bind(&profile_id)
    .bind(profile_digest)
    .execute(&upgrade.pool)
    .await
    .unwrap();
    let canonical_payload = json!({
        "type": "failed",
        "code": "harness_failed",
        "detail": "harness pre-accept attempt budget exhausted"
    });
    let historical_rows = [
        (
            "started",
            false,
            None,
            None,
            "legacy-started-key",
            json!({"type":"failed","code":"legacy_started","detail":"old started receipt"}),
        ),
        (
            "failed",
            true,
            Some("legacy-failed-key"),
            Some(json!({"type":"failed","code":"legacy_failed","detail":"old failed receipt"})),
            "legacy-failed-key",
            json!({"type":"failed","code":"legacy_failed","detail":"old failed receipt"}),
        ),
        (
            "cancelled",
            true,
            None,
            Some(json!({"type":"cancelled"})),
            "legacy-cancelled-key",
            json!({"type":"failed","code":"legacy_cancelled","detail":"old cancelled receipt"}),
        ),
    ];
    let mut invocation_ids = Vec::new();
    for (
        ordinal,
        (state, terminal, terminal_key, terminal_payload, exhaustion_key, exhaustion_payload),
    ) in historical_rows.into_iter().enumerate()
    {
        let command_id = Uuid::now_v7();
        let invocation_id = Uuid::now_v7();
        let terminal_key = terminal_key
            .map(str::to_owned)
            .or_else(|| terminal.then(|| format!("harness-terminal:{invocation_id}")));
        sqlx::query(
            "INSERT INTO agent_commands \
             (id, task_id, transition_id, ordinal, schema_version, runtime_key, command_kind, payload, payload_digest, state, claimant) \
             VALUES ($1, $2, $3, $4, 1, $5, 'invoke_harness', '{\"type\":\"invoke_harness\",\"payload\":{}}'::jsonb, $6, 'claimed', 'v17-migration')",
        )
        .bind(command_id)
        .bind(task_id)
        .bind(transition_id)
        .bind(i32::try_from(ordinal).unwrap())
        .bind(format!("harness:v17:{ordinal}"))
        .bind(format!("sha256:v17-command-{ordinal}"))
        .execute(&upgrade.pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO harness_invocations \
             (invocation_id, command_id, command_revision, profile_id, profile_digest, payload_digest, \
              state, attempt, prompt_accepted, terminal, terminal_request_digest, terminal_payload, \
              pre_accept_exhausted, exhaustion_request_digest, exhaustion_payload) \
             VALUES ($1, $2, 0, $3, $4, $5, $6, 0, FALSE, $7, $8, $9, TRUE, $10, $11)",
        )
        .bind(invocation_id)
        .bind(command_id)
        .bind(&profile_id)
        .bind(profile_digest)
        .bind(format!("sha256:v17-payload-{ordinal}"))
        .bind(state)
        .bind(terminal)
        .bind(terminal_key)
        .bind(terminal_payload)
        .bind(exhaustion_key)
        .bind(exhaustion_payload)
        .execute(&upgrade.pool)
        .await
        .unwrap();
        invocation_ids.push(invocation_id);
    }
    let through_0018 = sqlx::migrate::Migrator {
        migrations: Cow::Owned(
            MIGRATOR
                .iter()
                .filter(|migration| migration.version <= 18)
                .cloned()
                .collect(),
        ),
        ..sqlx::migrate::Migrator::DEFAULT
    };
    through_0018
        .run(&upgrade.pool)
        .await
        .expect("upgrade from 0017 through 0018 succeeds");
    let through_0018_versions: Vec<i64> =
        sqlx::query_scalar("SELECT version FROM _sqlx_migrations ORDER BY version")
            .fetch_all(&upgrade.pool)
            .await
            .unwrap();
    assert_eq!(through_0018_versions, (1..=18).collect::<Vec<_>>());
    through_0019
        .run(&upgrade.pool)
        .await
        .expect("upgrade from populated 0018 through 0019 succeeds");
    let upgraded_versions: Vec<i64> =
        sqlx::query_scalar("SELECT version FROM _sqlx_migrations ORDER BY version")
            .fetch_all(&upgrade.pool)
            .await
            .unwrap();
    assert_eq!(upgraded_versions, (1..=19).collect::<Vec<_>>());
    let upgraded_rows: Vec<HarnessInvocationUpgradeRow> = sqlx::query_as(
        "SELECT state, terminal, terminal_request_digest, terminal_payload, exhaustion_request_digest, exhaustion_payload \
         FROM harness_invocations WHERE invocation_id = ANY($1) ORDER BY state",
    )
    .bind(invocation_ids.clone())
    .fetch_all(&upgrade.pool)
    .await
    .unwrap();
    assert_eq!(upgraded_rows.len(), 3);
    for (state, terminal, terminal_key, terminal_payload, exhaustion_key, exhaustion_payload) in
        upgraded_rows
    {
        let invocation_id = invocation_ids
            .iter()
            .copied()
            .find(|candidate| format!("harness-terminal:{candidate}") == exhaustion_key)
            .expect("backfilled exhaustion receipt belongs to a seeded invocation");
        let canonical_key = format!("harness-terminal:{invocation_id}");
        assert_eq!(exhaustion_key, canonical_key);
        assert_eq!(exhaustion_payload, canonical_payload);
        match state.as_str() {
            "started" => assert!(!terminal),
            "failed" => {
                assert!(terminal);
                assert_eq!(terminal_key.as_deref(), Some(canonical_key.as_str()));
                assert_eq!(terminal_payload, Some(canonical_payload.clone()));
            }
            "cancelled" => {
                assert!(terminal);
                assert_eq!(terminal_key.as_deref(), Some(canonical_key.as_str()));
                assert_eq!(terminal_payload, Some(json!({"type":"cancelled"})));
            }
            _ => panic!("unexpected migrated state: {state}"),
        }
    }
    MIGRATOR
        .run(&upgrade.pool)
        .await
        .expect("later migrations remain compatible with populated 0019 receipts");
    let current_versions: Vec<i64> = MIGRATOR.iter().map(|migration| migration.version).collect();
    let migrated_versions: Vec<i64> =
        sqlx::query_scalar("SELECT version FROM _sqlx_migrations ORDER BY version")
            .fetch_all(&upgrade.pool)
            .await
            .unwrap();
    assert_eq!(migrated_versions, current_versions);
    let store = PostgresStore::connect(&upgrade.database_url).await.unwrap();
    for invocation_id in invocation_ids {
        let stored_limit: i64 = sqlx::query_scalar(
            "SELECT max_pre_accept_attempts FROM harness_invocations WHERE invocation_id = $1",
        )
        .bind(invocation_id)
        .fetch_one(&upgrade.pool)
        .await
        .unwrap();
        assert_eq!(stored_limit, 3, "0019 backfills the compatibility limit");
        let result = store
            .mark_harness_prompt_accepted(&HarnessInvocationId::new(invocation_id), 0)
            .await;
        assert!(
            matches!(result, Err(StoreError::RevisionConflict)),
            "the store decoder must accept canonical migrated exhaustion receipts"
        );
    }
    assert!(
        upgrade
            .database_url
            .contains("kiteframe_harness_migration_")
    );
    upgrade.drop().await;
}

#[tokio::test]
async fn default_attempt_limit_has_exact_prepared_started_retry_sequence() {
    let Some(fixture) = HarnessStoreFixture::new().await else {
        return;
    };
    let invocation = fixture
        .prepare("sha256:default-limit-sequence")
        .await
        .unwrap();
    let terminal_key = format!("harness-terminal:{}", invocation.invocation_id.as_uuid());
    let retry_payload = json!({
        "type":"failed",
        "code":"harness_failed",
        "detail":"process exited before acceptance"
    });
    let mut sequence = vec![(invocation.state, invocation.attempt, false)];

    for attempt in 0..3 {
        let started = fixture
            .store
            .mark_harness_invocation_started(&invocation.invocation_id, attempt)
            .await
            .unwrap();
        sequence.push((started.state, started.attempt, false));
        let retry = fixture
            .store
            .record_harness_retryable_failure(
                &invocation.invocation_id,
                attempt,
                3,
                &terminal_key,
                &retry_payload,
            )
            .await
            .unwrap();
        let exhausted: bool = sqlx::query_scalar(
            "SELECT pre_accept_exhausted FROM harness_invocations WHERE invocation_id = $1",
        )
        .bind(invocation.invocation_id.as_uuid())
        .fetch_one(&fixture.pool)
        .await
        .unwrap();
        sequence.push((retry.state, retry.attempt, exhausted));
    }

    assert_eq!(
        sequence,
        vec![
            (HarnessInvocationState::Prepared, 0, false),
            (HarnessInvocationState::Started, 0, false),
            (HarnessInvocationState::Prepared, 1, false),
            (HarnessInvocationState::Started, 1, false),
            (HarnessInvocationState::Prepared, 2, false),
            (HarnessInvocationState::Started, 2, false),
            (HarnessInvocationState::Started, 2, true),
        ]
    );
}

#[tokio::test]
async fn atomic_harness_start_rejects_cross_task_and_revision_drift_without_mutation() {
    let Some(first) = HarnessStoreFixture::new().await else {
        return;
    };
    let Some(second) = HarnessStoreFixture::new().await else {
        return;
    };
    let own = first.prepare("sha256:atomic-own").await.unwrap();
    let foreign = second.prepare("sha256:atomic-foreign").await.unwrap();

    let own_before = invocation_and_command_snapshot(&first, &own.invocation_id).await;
    let foreign_before = invocation_and_command_snapshot(&second, &foreign.invocation_id).await;

    let revision_error = first
        .store
        .mark_agent_harness_invocation_started_for_test(
            &first.session_id,
            &first.task_id,
            &own.invocation_id,
            own.attempt,
            2,
            own.command_revision,
        )
        .await
        .unwrap_err();
    assert!(
        matches!(revision_error, StoreError::RevisionConflict),
        "unexpected revision-drift error: {revision_error:?}"
    );
    assert_eq!(
        invocation_and_command_snapshot(&first, &own.invocation_id).await,
        own_before
    );

    let command_revision_error = first
        .store
        .mark_agent_harness_invocation_started_for_test(
            &first.session_id,
            &first.task_id,
            &own.invocation_id,
            own.attempt,
            1,
            own.command_revision + 1,
        )
        .await
        .unwrap_err();
    assert!(
        matches!(command_revision_error, StoreError::RevisionConflict),
        "unexpected command-revision error: {command_revision_error:?}"
    );
    assert_eq!(
        invocation_and_command_snapshot(&first, &own.invocation_id).await,
        own_before
    );

    let cross_task_error = first
        .store
        .mark_agent_harness_invocation_started_for_test(
            &first.session_id,
            &first.task_id,
            &foreign.invocation_id,
            foreign.attempt,
            1,
            foreign.command_revision,
        )
        .await
        .unwrap_err();
    assert!(
        matches!(cross_task_error, StoreError::RevisionConflict),
        "unexpected cross-task error: {cross_task_error:?}"
    );
    assert_eq!(
        invocation_and_command_snapshot(&second, &foreign.invocation_id).await,
        foreign_before
    );
}

#[tokio::test]
async fn one_attempt_limit_has_exact_prepared_started_exhausted_sequence() {
    let Some(fixture) = HarnessStoreFixture::new().await else {
        return;
    };
    let invocation_id = HarnessInvocationId::new(Uuid::now_v7());
    let prepared = fixture
        .prepare_with_persisted_limit_for_test(&invocation_id, "sha256:one-attempt-sequence", 1)
        .await;
    let started = fixture
        .store
        .mark_harness_invocation_started(&invocation_id, 0)
        .await
        .unwrap();
    let terminal_key = format!("harness-terminal:{}", invocation_id.as_uuid());
    let exhausted = fixture
        .store
        .record_harness_retryable_failure(
            &invocation_id,
            0,
            1,
            &terminal_key,
            &json!({
                "type":"failed",
                "code":"process_exit",
                "detail":"driver-specific process failure"
            }),
        )
        .await
        .unwrap();
    let (is_exhausted, payload): (bool, serde_json::Value) = sqlx::query_as(
        "SELECT pre_accept_exhausted, exhaustion_payload \
         FROM harness_invocations WHERE invocation_id = $1",
    )
    .bind(invocation_id.as_uuid())
    .fetch_one(&fixture.pool)
    .await
    .unwrap();

    assert_eq!(
        [
            (prepared.state, prepared.attempt),
            (started.state, started.attempt),
            (exhausted.state, exhausted.attempt),
        ],
        [
            (HarnessInvocationState::Prepared, 0),
            (HarnessInvocationState::Started, 0),
            (HarnessInvocationState::Started, 0),
        ]
    );
    assert!(is_exhausted);
    assert_eq!(
        payload,
        json!({
            "type":"failed",
            "code":"harness_failed",
            "detail":"harness pre-accept attempt budget exhausted"
        })
    );
}

#[tokio::test]
async fn concurrent_attempt_reservation_has_exactly_one_launch_winner() {
    let Some(fixture) = HarnessStoreFixture::new().await else {
        return;
    };
    let invocation = fixture.prepare("sha256:reservation-race").await.unwrap();
    let first_store = fixture.store.clone();
    let second_store = fixture.store.clone();
    let first_id = invocation.invocation_id.clone();
    let second_id = invocation.invocation_id.clone();

    let (first, second) = tokio::join!(
        async move {
            first_store
                .mark_harness_invocation_started(&first_id, 0)
                .await
        },
        async move {
            second_store
                .mark_harness_invocation_started(&second_id, 0)
                .await
        }
    );
    let winners = [&first, &second]
        .into_iter()
        .filter(|result| {
            matches!(
                result,
                Ok(view) if view.state == HarnessInvocationState::Started && view.attempt == 0
            )
        })
        .count();
    let conflicts = [&first, &second]
        .into_iter()
        .filter(|result| matches!(result, Err(StoreError::RevisionConflict)))
        .count();
    assert_eq!(winners, 1, "only the Prepared-to-Started CAS owns launch");
    assert_eq!(conflicts, 1, "a Started replay has no launch authority");
}

#[tokio::test]
async fn cancellation_command_lock_wins_against_attempt_reservation() {
    let Some(fixture) = HarnessStoreFixture::new().await else {
        return;
    };
    let invocation = fixture
        .prepare("sha256:reservation-cancel-race")
        .await
        .unwrap();
    let mut cancellation = fixture.pool.begin().await.unwrap();
    sqlx::query("SELECT id FROM agent_commands WHERE id = $1 FOR UPDATE")
        .bind(fixture.command_id.as_uuid())
        .execute(&mut *cancellation)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE agent_commands SET state = 'cancelled', revision = revision + 1 WHERE id = $1",
    )
    .bind(fixture.command_id.as_uuid())
    .execute(&mut *cancellation)
    .await
    .unwrap();

    let store = fixture.store.clone();
    let invocation_id = invocation.invocation_id.clone();
    let reservation = tokio::spawn(async move {
        store
            .mark_harness_invocation_started(&invocation_id, 0)
            .await
    });
    tokio::task::yield_now().await;
    cancellation.commit().await.unwrap();
    let settled = tokio::time::timeout(std::time::Duration::from_secs(5), reservation)
        .await
        .expect("reservation and cancellation do not deadlock")
        .unwrap()
        .unwrap();
    assert_eq!(settled.state, HarnessInvocationState::Cancelled);
    assert_eq!(settled.attempt, 0);
    assert!(settled.terminal);
}

#[tokio::test]
async fn persisted_attempt_limit_is_positive_defaulted_and_immutable() {
    let Some(fixture) = HarnessStoreFixture::new().await else {
        return;
    };
    let invocation = fixture
        .prepare("sha256:immutable-attempt-limit")
        .await
        .unwrap();
    let stored: i64 = sqlx::query_scalar(
        "SELECT max_pre_accept_attempts FROM harness_invocations WHERE invocation_id = $1",
    )
    .bind(invocation.invocation_id.as_uuid())
    .fetch_one(&fixture.pool)
    .await
    .unwrap();
    assert_eq!(stored, 3);

    for candidate in [0_i64, 4] {
        let error = sqlx::query(
            "UPDATE harness_invocations SET max_pre_accept_attempts = $1 WHERE invocation_id = $2",
        )
        .bind(candidate)
        .bind(invocation.invocation_id.as_uuid())
        .execute(&fixture.pool)
        .await
        .expect_err("the invocation-owned attempt limit is frozen");
        assert_eq!(
            error.as_database_error().unwrap().code().as_deref(),
            Some("55000")
        );
    }

    fixture
        .store
        .mark_harness_invocation_started(&invocation.invocation_id, 0)
        .await
        .unwrap();
    let terminal_key = format!("harness-terminal:{}", invocation.invocation_id.as_uuid());
    let raised = fixture
        .store
        .record_harness_retryable_failure(
            &invocation.invocation_id,
            0,
            4,
            &terminal_key,
            &json!({"type":"failed","code":"harness_failed","detail":"retry"}),
        )
        .await
        .unwrap_err();
    assert!(matches!(raised, StoreError::IdempotencyConflict));
    let unchanged: (String, i64, i64) = sqlx::query_as(
        "SELECT state, attempt, max_pre_accept_attempts \
         FROM harness_invocations WHERE invocation_id = $1",
    )
    .bind(invocation.invocation_id.as_uuid())
    .fetch_one(&fixture.pool)
    .await
    .unwrap();
    assert_eq!(unchanged, ("started".to_owned(), 0, 3));
}

#[tokio::test]
async fn database_digest_rejects_every_malformed_v1_event_shape() {
    let Some(fixture) = HarnessStoreFixture::new().await else {
        return;
    };
    let invocation = fixture.prepare("sha256:payload-a").await.unwrap();
    let invalid_events = [
        json!({"type":"started", "extra":true}),
        json!({"type":"progress", "message":7}),
        json!({"type":"assistant_message", "text":null}),
        json!({"type":"unknown"}),
        json!({
            "type":"approval_resolved",
            "requestId":"permission-7",
            "decision":"allow_forever"
        }),
        json!({"type":"approval_requested", "title":"Need permission"}),
    ];

    for event in invalid_events {
        let error =
            sqlx::query_scalar::<_, String>("SELECT harness_event_envelope_digest_v1($1, $2, $3)")
                .bind(invocation.invocation_id.as_uuid())
                .bind(1_i64)
                .bind(event.clone())
                .fetch_one(&fixture.pool)
                .await
                .unwrap_err();
        assert_eq!(
            error.as_database_error().unwrap().code().as_deref(),
            Some("55000"),
            "malformed event must fail before digest acceptance: {event}"
        );
    }
}

#[tokio::test]
async fn prepare_is_idempotent_for_one_command_revision_and_rejects_drift() {
    let Some(fixture) = HarnessStoreFixture::new().await else {
        return;
    };
    let invocation_id = HarnessInvocationId::new(Uuid::now_v7());
    let prepared = fixture
        .prepare_with(&invocation_id, "sha256:payload-a")
        .await
        .unwrap();
    let replay = fixture
        .prepare_with(&invocation_id, "sha256:payload-a")
        .await
        .unwrap();
    assert_eq!(replay.invocation_id, prepared.invocation_id);
    assert_eq!(replay.state, HarnessInvocationState::Prepared);
    let error = fixture
        .prepare_with(&invocation_id, "sha256:payload-b")
        .await
        .unwrap_err();
    assert!(matches!(error, StoreError::IdempotencyConflict));
    let identity_drift = fixture
        .prepare_with(
            &HarnessInvocationId::new(Uuid::now_v7()),
            "sha256:payload-a",
        )
        .await
        .unwrap();
    assert_eq!(identity_drift.invocation_id, prepared.invocation_id);
    let second_command = fixture.additional_command().await;
    let command_drift = fixture
        .prepare_for(&second_command, &invocation_id, "sha256:payload-a")
        .await
        .unwrap_err();
    assert!(matches!(command_drift, StoreError::IdempotencyConflict));
}

#[tokio::test]
async fn terminal_prepare_replay_discards_a_fresh_candidate_and_returns_the_stored_invocation() {
    let Some(fixture) = HarnessStoreFixture::new().await else {
        return;
    };
    let invocation = fixture.prepare("sha256:payload-a").await.unwrap();
    let terminal_key = format!("harness-terminal:{}", invocation.invocation_id.as_uuid());
    sqlx::query(
        "UPDATE agent_commands SET state = 'cancelled', revision = revision + 1 WHERE id = $1",
    )
    .bind(fixture.command_id.as_uuid())
    .execute(&fixture.pool)
    .await
    .unwrap();
    fixture
        .store
        .settle_harness_invocation(
            &invocation.invocation_id,
            0,
            HarnessInvocationState::Cancelled,
            &terminal_key,
            &json!({"type":"cancelled"}),
        )
        .await
        .unwrap();

    let replay = fixture.prepare("sha256:payload-a").await.unwrap();
    assert_eq!(replay.invocation_id, invocation.invocation_id);
    assert_eq!(replay.state, HarnessInvocationState::Cancelled);
    assert!(replay.terminal);
}

#[tokio::test]
async fn accepted_process_death_is_classified_without_preempting_command_authority() {
    let Some(fixture) = HarnessStoreFixture::new().await else {
        return;
    };
    let invocation = fixture.prepare("sha256:payload-a").await.unwrap();
    fixture
        .store
        .mark_harness_invocation_started(&invocation.invocation_id, 0)
        .await
        .unwrap();
    fixture
        .store
        .mark_harness_prompt_accepted(&invocation.invocation_id, 0)
        .await
        .unwrap();
    let excluded = fixture
        .exclude_other_invocations(std::slice::from_ref(&invocation.invocation_id))
        .await;
    let recovered = fixture
        .store
        .recover_harness_invocations_excluding(16, &excluded)
        .await
        .unwrap();
    let recovered = recovered
        .into_iter()
        .find(|view| view.invocation_id == invocation.invocation_id)
        .expect("accepted invocation is recovered");
    assert_eq!(recovered.state, HarnessInvocationState::Accepted);
    assert!(!recovered.terminal);
    assert_eq!(recovered.terminal_request_digest, None);
    assert_eq!(recovered.terminal_payload, None);
}

#[tokio::test]
async fn recovery_limit_is_total_and_exclusion_makes_bounded_scans_progress() {
    let Some(fixture) = HarnessStoreFixture::new().await else {
        return;
    };
    let retryable_id = HarnessInvocationId::new(Uuid::now_v7());
    fixture
        .prepare_with(&retryable_id, "sha256:payload-retryable")
        .await
        .unwrap();
    let accepted_id = HarnessInvocationId::new(Uuid::now_v7());
    let second_command = fixture.additional_command().await;
    let accepted = fixture
        .prepare_for(&second_command, &accepted_id, "sha256:payload-accepted")
        .await
        .unwrap();
    fixture
        .store
        .mark_harness_invocation_started(&accepted.invocation_id, 0)
        .await
        .unwrap();
    fixture
        .store
        .mark_harness_prompt_accepted(&accepted.invocation_id, 0)
        .await
        .unwrap();

    let others = fixture
        .exclude_other_invocations(&[retryable_id.clone(), accepted_id.clone()])
        .await;
    let first = fixture
        .store
        .recover_harness_invocations_excluding(1, &others)
        .await
        .unwrap();
    assert_eq!(first.len(), 1, "limit is a total row bound");
    assert_eq!(first[0].invocation_id, accepted_id);
    assert_eq!(first[0].state, HarnessInvocationState::Accepted);

    let mut after_first = others.clone();
    after_first.push(accepted_id.clone());
    let second = fixture
        .store
        .recover_harness_invocations_excluding(1, &after_first)
        .await
        .unwrap();
    assert_eq!(second.len(), 1);
    assert_eq!(second[0].invocation_id, retryable_id);
    assert_eq!(second[0].state, HarnessInvocationState::Prepared);

    let mut after_second = after_first;
    after_second.push(retryable_id.clone());
    let drained = fixture
        .store
        .recover_harness_invocations_excluding(1, &after_second)
        .await
        .unwrap();
    assert!(drained.is_empty());
}

#[tokio::test]
async fn cancelled_command_atomically_settles_pre_accept_and_late_terminals_as_cancelled() {
    let Some(fixture) = HarnessStoreFixture::new().await else {
        return;
    };
    let prepared = fixture.prepare("sha256:payload-cancelled").await.unwrap();
    fixture
        .store
        .mark_harness_invocation_started(&prepared.invocation_id, 0)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE agent_commands SET state = 'cancelled', revision = revision + 1 WHERE id = $1",
    )
    .bind(fixture.command_id.as_uuid())
    .execute(&fixture.pool)
    .await
    .unwrap();

    let retry = fixture
        .store
        .record_harness_retryable_failure(
            &prepared.invocation_id,
            0,
            4,
            &format!("harness-terminal:{}", prepared.invocation_id.as_uuid()),
            &json!({"type":"failed","code":"harness_failed","detail":"late retry"}),
        )
        .await
        .unwrap();
    assert_eq!(retry.state, HarnessInvocationState::Cancelled);
    assert_eq!(retry.attempt, 0);
    assert_eq!(retry.terminal_payload, Some(json!({"type":"cancelled"})));

    let late = fixture
        .store
        .settle_harness_invocation(
            &prepared.invocation_id,
            0,
            HarnessInvocationState::Completed,
            "sha256:late-completion",
            &json!({"type":"completed","outcome":"ok","fields":{},"history":[]}),
        )
        .await
        .unwrap();
    assert_eq!(late.state, HarnessInvocationState::Cancelled);
    assert_eq!(late.terminal_payload, Some(json!({"type":"cancelled"})));
}

#[tokio::test]
async fn command_cancellation_lock_winner_forces_a_waiting_late_success_to_cancelled() {
    let Some(fixture) = HarnessStoreFixture::new().await else {
        return;
    };
    let invocation = fixture.prepare("sha256:payload-cancel-race").await.unwrap();
    fixture
        .store
        .mark_harness_invocation_started(&invocation.invocation_id, 0)
        .await
        .unwrap();

    let mut cancellation = fixture.pool.begin().await.unwrap();
    sqlx::query("SELECT id FROM agent_commands WHERE id = $1 FOR UPDATE")
        .bind(fixture.command_id.as_uuid())
        .execute(&mut *cancellation)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE agent_commands SET state = 'cancelled', revision = revision + 1 WHERE id = $1",
    )
    .bind(fixture.command_id.as_uuid())
    .execute(&mut *cancellation)
    .await
    .unwrap();

    let store = fixture.store.clone();
    let invocation_id = invocation.invocation_id.clone();
    let late_success = tokio::spawn(async move {
        store
            .settle_harness_invocation(
                &invocation_id,
                0,
                HarnessInvocationState::Completed,
                "sha256:late-success-race",
                &json!({"type":"completed","outcome":"ok","fields":{},"history":[]}),
            )
            .await
    });
    tokio::task::yield_now().await;
    assert!(
        !late_success.is_finished(),
        "terminal settlement waits for the authoritative command lock"
    );
    cancellation.commit().await.unwrap();

    let settled = late_success.await.unwrap().unwrap();
    assert_eq!(settled.state, HarnessInvocationState::Cancelled);
    assert_eq!(settled.attempt, 0);
    assert_eq!(settled.terminal_payload, Some(json!({"type":"cancelled"})));
}

#[tokio::test]
async fn completed_journal_requires_the_completed_command_cas_winner() {
    let Some(fixture) = HarnessStoreFixture::new().await else {
        return;
    };
    let invocation = fixture
        .prepare("sha256:payload-completion-order")
        .await
        .unwrap();
    fixture
        .store
        .mark_harness_invocation_started(&invocation.invocation_id, 0)
        .await
        .unwrap();
    fixture
        .store
        .mark_harness_prompt_accepted(&invocation.invocation_id, 0)
        .await
        .unwrap();

    let error = fixture
        .store
        .settle_harness_invocation(
            &invocation.invocation_id,
            0,
            HarnessInvocationState::Completed,
            "sha256:completion-before-command-cas",
            &json!({"type":"completed","outcome":"ok","fields":{},"history":[]}),
        )
        .await
        .unwrap_err();
    assert!(matches!(error, StoreError::RevisionConflict));
    let still_accepted = fixture
        .store
        .harness_invocation_for_command_revision(&fixture.command_id, 0)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(still_accepted.state, HarnessInvocationState::Accepted);

    sqlx::query(
        "UPDATE agent_commands SET state = 'cancelled', revision = revision + 1 WHERE id = $1",
    )
    .bind(fixture.command_id.as_uuid())
    .execute(&fixture.pool)
    .await
    .unwrap();
    let cancelled = fixture
        .store
        .settle_harness_invocation(
            &invocation.invocation_id,
            0,
            HarnessInvocationState::Completed,
            "sha256:late-completion",
            &json!({"type":"completed","outcome":"ok","fields":{},"history":[]}),
        )
        .await
        .unwrap();
    assert_eq!(cancelled.state, HarnessInvocationState::Cancelled);
}

#[tokio::test]
async fn recovery_settles_cancelled_command_rows_instead_of_reselecting_them_as_retryable() {
    let Some(fixture) = HarnessStoreFixture::new().await else {
        return;
    };
    let invocation = fixture
        .prepare("sha256:payload-cancelled-recovery")
        .await
        .unwrap();
    sqlx::query(
        "UPDATE agent_commands SET state = 'cancelled', revision = revision + 1 WHERE id = $1",
    )
    .bind(fixture.command_id.as_uuid())
    .execute(&fixture.pool)
    .await
    .unwrap();

    let excluded = fixture
        .exclude_other_invocations(std::slice::from_ref(&invocation.invocation_id))
        .await;
    let recovered = fixture
        .store
        .recover_harness_invocations_excluding(1, &excluded)
        .await
        .unwrap();
    assert_eq!(recovered.len(), 1);
    assert_eq!(recovered[0].invocation_id, invocation.invocation_id);
    assert_eq!(recovered[0].state, HarnessInvocationState::Cancelled);
    assert_eq!(
        recovered[0].terminal_payload,
        Some(json!({"type":"cancelled"}))
    );
}

#[tokio::test]
async fn two_command_recovery_uses_single_command_transactions_without_deadlock() {
    let Some(fixture) = HarnessStoreFixture::new().await else {
        return;
    };
    let first = fixture.prepare("sha256:first-lock-order").await.unwrap();
    let second_command = fixture.additional_command().await;
    let second = fixture
        .prepare_for(
            &second_command,
            &HarnessInvocationId::new(Uuid::now_v7()),
            "sha256:second-lock-order",
        )
        .await
        .unwrap();
    fixture
        .store
        .mark_harness_invocation_started(&second.invocation_id, 0)
        .await
        .unwrap();
    fixture
        .store
        .mark_harness_prompt_accepted(&second.invocation_id, 0)
        .await
        .unwrap();

    let store_a = fixture.store.clone();
    let store_b = fixture.store.clone();
    let first_id = first.invocation_id.clone();
    let second_id = second.invocation_id.clone();
    let others = fixture
        .exclude_other_invocations(&[first_id.clone(), second_id.clone()])
        .await;
    let (a, b) = tokio::time::timeout(std::time::Duration::from_secs(5), async move {
        let mut exclude_second = others.clone();
        exclude_second.push(second_id);
        let mut exclude_first = others;
        exclude_first.push(first_id);
        tokio::join!(
            store_a.recover_harness_invocations_excluding(1, &exclude_second),
            store_b.recover_harness_invocations_excluding(1, &exclude_first),
        )
    })
    .await
    .expect("two-command recovery must not deadlock");
    assert_eq!(a.unwrap().len(), 1);
    assert_eq!(b.unwrap().len(), 1);
}

#[tokio::test]
async fn stale_recovery_batch_refresh_converges_a_cancelled_sibling_before_counting() {
    let Some(fixture) = HarnessStoreFixture::new().await else {
        return;
    };
    let accepted = fixture.prepare("sha256:accepted-sibling").await.unwrap();
    fixture
        .store
        .mark_harness_invocation_started(&accepted.invocation_id, 0)
        .await
        .unwrap();
    fixture
        .store
        .mark_harness_prompt_accepted(&accepted.invocation_id, 0)
        .await
        .unwrap();
    let sibling_command = fixture.additional_command().await;
    let sibling = fixture
        .prepare_for(
            &sibling_command,
            &HarnessInvocationId::new(Uuid::now_v7()),
            "sha256:prepared-sibling",
        )
        .await
        .unwrap();
    let excluded = fixture
        .exclude_other_invocations(&[
            accepted.invocation_id.clone(),
            sibling.invocation_id.clone(),
        ])
        .await;
    let selected = fixture
        .store
        .recover_harness_invocations_excluding(2, &excluded)
        .await
        .unwrap();
    assert_eq!(selected.len(), 2);

    sqlx::query(
        "UPDATE agent_commands SET state = 'cancelled', revision = revision + 1 \
         WHERE id = $1 AND state = 'claimed'",
    )
    .bind(sibling_command.as_uuid())
    .execute(&fixture.pool)
    .await
    .unwrap();
    let refreshed = fixture
        .store
        .refresh_harness_recovery_invocation(&sibling.invocation_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(refreshed.state, HarnessInvocationState::Cancelled);
    assert!(refreshed.terminal);
}

#[tokio::test]
async fn event_sequence_replay_is_idempotent_and_digest_drift_conflicts() {
    let Some(fixture) = HarnessStoreFixture::new().await else {
        return;
    };
    let invocation = fixture.prepare("sha256:payload-a").await.unwrap();
    let event = fixture.event(
        &invocation.invocation_id,
        0,
        HarnessInvocationEvent::Started,
    );
    fixture
        .store
        .append_harness_invocation_event(&event)
        .await
        .unwrap();
    fixture
        .store
        .append_harness_invocation_event(&event)
        .await
        .unwrap();
    let progress = fixture.event(
        &invocation.invocation_id,
        1,
        HarnessInvocationEvent::Progress {
            message: "first bytes".to_owned(),
        },
    );
    fixture
        .store
        .append_harness_invocation_event(&progress)
        .await
        .unwrap();
    fixture
        .store
        .append_harness_invocation_event(&progress)
        .await
        .unwrap();
    let drift = fixture.event(
        &invocation.invocation_id,
        1,
        HarnessInvocationEvent::Progress {
            message: "different bytes".to_owned(),
        },
    );
    let error = fixture
        .store
        .append_harness_invocation_event(&drift)
        .await
        .unwrap_err();
    assert!(
        matches!(error, StoreError::IdempotencyConflict),
        "unexpected drift error: {error:?}"
    );
}

#[tokio::test]
async fn event_sequence_gap_after_started_is_rejected_while_exact_replay_succeeds() {
    let Some(fixture) = HarnessStoreFixture::new().await else {
        return;
    };
    let invocation = fixture.prepare("sha256:payload-a").await.unwrap();
    let started = fixture.event(
        &invocation.invocation_id,
        0,
        HarnessInvocationEvent::Started,
    );
    fixture
        .store
        .append_harness_invocation_event(&started)
        .await
        .unwrap();
    fixture
        .store
        .append_harness_invocation_event(&started)
        .await
        .expect("exact replay remains idempotent");
    let gap = fixture.event(
        &invocation.invocation_id,
        2,
        HarnessInvocationEvent::Progress {
            message: "skipped sequence one".to_owned(),
        },
    );
    assert!(matches!(
        fixture
            .store
            .append_harness_invocation_event(&gap)
            .await
            .unwrap_err(),
        StoreError::RevisionConflict
    ));
}

#[tokio::test]
async fn event_only_digest_is_rejected_by_the_exported_store_boundary() {
    let Some(fixture) = HarnessStoreFixture::new().await else {
        return;
    };
    let invocation = fixture.prepare("sha256:payload-a").await.unwrap();
    let mut record = fixture.event(
        &invocation.invocation_id,
        0,
        HarnessInvocationEvent::Started,
    );
    record.event_digest = kiteframe::canonical_sha256(&record.event).unwrap();

    assert!(matches!(
        fixture
            .store
            .append_harness_invocation_event(&record)
            .await
            .unwrap_err(),
        StoreError::InvalidData(_)
    ));
}

#[tokio::test]
async fn database_digest_matches_rust_v1_envelopes_for_every_event_shape() {
    let Some(fixture) = HarnessStoreFixture::new().await else {
        return;
    };
    let invocation = fixture.prepare("sha256:payload-a").await.unwrap();
    let events = [
        HarnessInvocationEvent::Started,
        HarnessInvocationEvent::Progress {
            message: "working".to_owned(),
        },
        HarnessInvocationEvent::ApprovalRequested {
            request_id: "permission-7".to_owned(),
            title: "Need permission".to_owned(),
        },
        HarnessInvocationEvent::ApprovalResolved {
            request_id: "permission-7".to_owned(),
            decision: HarnessApprovalDecision::AllowOnce,
        },
        HarnessInvocationEvent::ApprovalResolved {
            request_id: "permission-8".to_owned(),
            decision: HarnessApprovalDecision::RejectOnce,
        },
        HarnessInvocationEvent::AssistantMessage {
            text: "committed".to_owned(),
        },
        HarnessInvocationEvent::Cancelled,
    ];
    for (sequence, event) in events.into_iter().enumerate() {
        let envelope = HarnessEventEnvelope::new(
            invocation.invocation_id.clone(),
            sequence as u64,
            event.clone(),
        );
        let database_digest: String =
            sqlx::query_scalar("SELECT harness_event_envelope_digest_v1($1, $2, $3)")
                .bind(invocation.invocation_id.as_uuid())
                .bind(sequence as i64)
                .bind(serde_json::to_value(event).unwrap())
                .fetch_one(&fixture.pool)
                .await
                .unwrap();
        assert_eq!(database_digest, envelope.event_digest);
    }
}

#[tokio::test]
async fn database_rejects_sequence_zero_that_is_not_started() {
    let Some(fixture) = HarnessStoreFixture::new().await else {
        return;
    };
    let invocation = fixture.prepare("sha256:payload-a").await.unwrap();
    let invalid = HarnessEventEnvelope::new(
        invocation.invocation_id.clone(),
        0,
        HarnessInvocationEvent::ApprovalRequested {
            request_id: "permission-7".to_owned(),
            title: "Need permission".to_owned(),
        },
    );
    let error = sqlx::query(
        "INSERT INTO harness_invocation_events (invocation_id, sequence, event_digest, event) \
         VALUES ($1, $2, $3, $4)",
    )
    .bind(invocation.invocation_id.as_uuid())
    .bind(0_i64)
    .bind(&invalid.event_digest)
    .bind(serde_json::to_value(&invalid.event).unwrap())
    .execute(&fixture.pool)
    .await
    .unwrap_err();
    assert_eq!(
        error.as_database_error().unwrap().code().as_deref(),
        Some("55000")
    );
}

#[tokio::test]
async fn database_on_conflict_accepts_only_an_exact_event_replay() {
    let Some(fixture) = HarnessStoreFixture::new().await else {
        return;
    };
    let invocation = fixture.prepare("sha256:payload-a").await.unwrap();
    let started = fixture.event(
        &invocation.invocation_id,
        0,
        HarnessInvocationEvent::Started,
    );
    fixture
        .store
        .append_harness_invocation_event(&started)
        .await
        .unwrap();

    let insert = "INSERT INTO harness_invocation_events \
        (invocation_id, sequence, event_digest, event) VALUES ($1, $2, $3, $4) \
        ON CONFLICT (invocation_id, sequence) DO NOTHING";
    sqlx::query(insert)
        .bind(invocation.invocation_id.as_uuid())
        .bind(0_i64)
        .bind(&started.event_digest)
        .bind(serde_json::to_value(&started.event).unwrap())
        .execute(&fixture.pool)
        .await
        .expect("an exact event replay remains idempotent at the database boundary");

    let error = sqlx::query(insert)
        .bind(invocation.invocation_id.as_uuid())
        .bind(0_i64)
        .bind("ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff")
        .bind(serde_json::to_value(&started.event).unwrap())
        .execute(&fixture.pool)
        .await
        .unwrap_err();
    assert_eq!(
        error.as_database_error().unwrap().code().as_deref(),
        Some("55000")
    );
}

#[tokio::test]
async fn approval_request_and_one_shot_decision_are_durable_events() {
    let Some(fixture) = HarnessStoreFixture::new().await else {
        return;
    };
    let invocation = fixture.prepare("sha256:payload-a").await.unwrap();
    fixture
        .append_approval_pair(
            &invocation.invocation_id,
            "permission-7",
            HarnessApprovalDecision::RejectOnce,
        )
        .await
        .unwrap();
    let events = fixture
        .store
        .harness_invocation_events(&invocation.invocation_id)
        .await
        .unwrap();
    assert!(matches!(
        events[1].event,
        HarnessInvocationEvent::ApprovalRequested { .. }
    ));
    assert!(matches!(
        events[2].event,
        HarnessInvocationEvent::ApprovalResolved {
            decision: HarnessApprovalDecision::RejectOnce,
            ..
        }
    ));
}

#[tokio::test]
async fn exhausted_retry_waits_for_the_command_authority_before_terminal_journaling() {
    let Some(fixture) = HarnessStoreFixture::new().await else {
        return;
    };
    let invocation_id = HarnessInvocationId::new(Uuid::now_v7());
    let invocation = fixture
        .prepare_with_persisted_limit_for_test(&invocation_id, "sha256:payload-a", 1)
        .await;
    fixture
        .store
        .mark_harness_invocation_started(&invocation.invocation_id, 0)
        .await
        .unwrap();
    let retry = fixture
        .store
        .record_harness_retryable_failure(
            &invocation.invocation_id,
            0,
            1,
            &format!("harness-terminal:{}", invocation.invocation_id.as_uuid()),
            &json!({"type":"failed","code":"harness_failed","detail":"retry"}),
        )
        .await
        .unwrap();
    assert_eq!(retry.state, HarnessInvocationState::Started);
    assert_eq!(retry.attempt, 0);
    let exhausted = retry;
    assert_eq!(exhausted.state, HarnessInvocationState::Started);
    assert_eq!(exhausted.attempt, 0);
    assert!(!exhausted.terminal);
    assert_eq!(exhausted.terminal_request_digest, None);
    assert_eq!(exhausted.terminal_payload, None);
    let closure = sqlx::query(
        "SELECT pre_accept_exhausted, exhaustion_request_digest, exhaustion_payload \
         FROM harness_invocations WHERE invocation_id = $1",
    )
    .bind(invocation.invocation_id.as_uuid())
    .fetch_one(&fixture.pool)
    .await
    .unwrap();
    assert!(sqlx::Row::get::<bool, _>(&closure, "pre_accept_exhausted"));
    assert_eq!(
        sqlx::Row::get::<String, _>(&closure, "exhaustion_request_digest"),
        format!("harness-terminal:{}", invocation.invocation_id.as_uuid())
    );
    assert_eq!(
        sqlx::Row::get::<serde_json::Value, _>(&closure, "exhaustion_payload"),
        json!({
            "type":"failed",
            "code":"harness_failed",
            "detail":"harness pre-accept attempt budget exhausted"
        })
    );
    let replay = fixture
        .store
        .record_harness_retryable_failure(
            &invocation.invocation_id,
            0,
            1,
            &format!("harness-terminal:{}", invocation.invocation_id.as_uuid()),
            &json!({"type":"failed","code":"harness_failed","detail":"drift"}),
        )
        .await
        .unwrap();
    assert_eq!(replay, exhausted);
}

async fn cancelled_terminal_fixture() -> Option<(HarnessStoreFixture, HarnessInvocationView)> {
    let fixture = HarnessStoreFixture::new().await?;
    let invocation = fixture.prepare("sha256:terminal-freeze").await.unwrap();
    sqlx::query(
        "UPDATE agent_commands SET state = 'cancelled', revision = revision + 1 WHERE id = $1",
    )
    .bind(fixture.command_id.as_uuid())
    .execute(&fixture.pool)
    .await
    .unwrap();
    let terminal_key = format!("harness-terminal:{}", invocation.invocation_id.as_uuid());
    let terminal = fixture
        .store
        .settle_harness_invocation(
            &invocation.invocation_id,
            0,
            HarnessInvocationState::Cancelled,
            &terminal_key,
            &json!({"type":"cancelled"}),
        )
        .await
        .unwrap();
    Some((fixture, terminal))
}

#[tokio::test]
async fn terminal_attempt_is_immutable_in_the_database() {
    let Some((fixture, terminal)) = cancelled_terminal_fixture().await else {
        return;
    };
    let error = sqlx::query(
        "UPDATE harness_invocations SET attempt = attempt + 1 WHERE invocation_id = $1",
    )
    .bind(terminal.invocation_id.as_uuid())
    .execute(&fixture.pool)
    .await
    .unwrap_err();
    assert_eq!(
        error.as_database_error().unwrap().code().as_deref(),
        Some("55000")
    );
}

#[tokio::test]
async fn terminal_prompt_acceptance_is_immutable_in_the_database() {
    let Some((fixture, terminal)) = cancelled_terminal_fixture().await else {
        return;
    };
    let error = sqlx::query(
        "UPDATE harness_invocations SET prompt_accepted = TRUE WHERE invocation_id = $1",
    )
    .bind(terminal.invocation_id.as_uuid())
    .execute(&fixture.pool)
    .await
    .unwrap_err();
    assert_eq!(
        error.as_database_error().unwrap().code().as_deref(),
        Some("55000")
    );
}

#[tokio::test]
async fn every_terminal_column_including_updated_at_is_immutable_and_leaves_the_row_unchanged() {
    let Some((fixture, terminal)) = cancelled_terminal_fixture().await else {
        return;
    };
    let before: serde_json::Value = sqlx::query_scalar(
        "SELECT row_to_json(harness_invocations) FROM harness_invocations WHERE invocation_id = $1",
    )
    .bind(terminal.invocation_id.as_uuid())
    .fetch_one(&fixture.pool)
    .await
    .unwrap();

    for mutation in [
        "state = 'failed'",
        "attempt = attempt + 1",
        "prompt_accepted = TRUE",
        "terminal = FALSE",
        "terminal_request_digest = 'harness-terminal:wrong'",
        "terminal_payload = '{\"type\":\"failed\"}'::jsonb",
        "pre_accept_exhausted = TRUE, exhaustion_request_digest = 'harness-terminal:wrong', exhaustion_payload = '{\"type\":\"failed\",\"code\":\"harness_failed\",\"detail\":\"harness pre-accept attempt budget exhausted\"}'::jsonb",
        "updated_at = updated_at + INTERVAL '1 second'",
    ] {
        let error = sqlx::query(&format!(
            "UPDATE harness_invocations SET {mutation} WHERE invocation_id = $1"
        ))
        .bind(terminal.invocation_id.as_uuid())
        .execute(&fixture.pool)
        .await
        .unwrap_err();
        assert_eq!(
            error.as_database_error().unwrap().code().as_deref(),
            Some("55000"),
            "terminal mutation must be rejected: {mutation}"
        );
        let after: serde_json::Value = sqlx::query_scalar(
            "SELECT row_to_json(harness_invocations) FROM harness_invocations WHERE invocation_id = $1",
        )
        .bind(terminal.invocation_id.as_uuid())
        .fetch_one(&fixture.pool)
        .await
        .unwrap();
        assert_eq!(after, before, "terminal row changed after: {mutation}");
    }
}

#[tokio::test]
async fn exhaustion_receipt_rejects_noncanonical_shapes_in_the_database() {
    let Some(fixture) = HarnessStoreFixture::new().await else {
        return;
    };
    let canonical_payload = json!({
        "type": "failed",
        "code": "harness_failed",
        "detail": "harness pre-accept attempt budget exhausted"
    });
    for (
        suffix,
        state,
        terminal,
        terminal_digest,
        terminal_payload,
        exhaustion_digest,
        exhaustion_payload,
    ) in [
        (
            "key",
            "started",
            false,
            None,
            None,
            "harness-terminal:wrong".to_owned(),
            canonical_payload.clone(),
        ),
        (
            "code",
            "started",
            false,
            None,
            None,
            String::new(),
            json!({"type":"failed","code":"not_harness_failed","detail":"harness pre-accept attempt budget exhausted"}),
        ),
        (
            "detail",
            "started",
            false,
            None,
            None,
            String::new(),
            json!({"type":"failed","code":"harness_failed","detail":"retry budget exhausted"}),
        ),
        (
            "extra_field",
            "started",
            false,
            None,
            None,
            String::new(),
            json!({"type":"failed","code":"harness_failed","detail":"harness pre-accept attempt budget exhausted","retryable":true}),
        ),
        (
            "state",
            "completed",
            true,
            None,
            Some(json!({"type":"completed","outcome":"ok","fields":{},"history":[]})),
            String::new(),
            canonical_payload.clone(),
        ),
        (
            "cancel_shape",
            "cancelled",
            true,
            None,
            Some(json!({"type":"cancelled","detail":"not canonical"})),
            String::new(),
            canonical_payload.clone(),
        ),
    ] {
        let command_id = fixture.additional_command().await;
        let invocation_id = Uuid::now_v7();
        let canonical_key = format!("harness-terminal:{invocation_id}");
        let terminal_digest = terminal_digest.unwrap_or_else(|| canonical_key.clone());
        let exhaustion_digest = if exhaustion_digest.is_empty() {
            canonical_key
        } else {
            exhaustion_digest
        };
        let mut tx = fixture.pool.begin().await.unwrap();
        let result = sqlx::query(
            "INSERT INTO harness_invocations \
             (invocation_id, command_id, command_revision, profile_id, profile_digest, payload_digest, \
              state, attempt, prompt_accepted, terminal, terminal_request_digest, terminal_payload, \
              pre_accept_exhausted, exhaustion_request_digest, exhaustion_payload) \
             VALUES ($1, $2, 0, $3, $4, $5, $6, 0, FALSE, $7, $8, $9, TRUE, $10, $11)",
        )
        .bind(invocation_id)
        .bind(command_id.as_uuid())
        .bind(fixture.profile_id.as_str())
        .bind(&fixture.profile_digest)
        .bind(format!("sha256:exhaustion-{suffix}"))
        .bind(state)
        .bind(terminal)
        .bind(terminal_digest)
        .bind(terminal_payload)
        .bind(exhaustion_digest)
        .bind(exhaustion_payload)
        .execute(&mut *tx)
        .await;
        tx.rollback().await.unwrap();
        let error = result.expect_err("contradictory exhausted terminal row must be rejected");
        assert_eq!(
            error.as_database_error().unwrap().code().as_deref(),
            Some("23514"),
            "unexpected rejection for {suffix}"
        );
    }
}

#[tokio::test]
async fn exhausted_rows_reject_each_null_receipt_shape_without_persisting_a_row() {
    let Some(fixture) = HarnessStoreFixture::new().await else {
        return;
    };
    let canonical_payload = json!({
        "type": "failed",
        "code": "harness_failed",
        "detail": "harness pre-accept attempt budget exhausted"
    });

    for (state, terminal, terminal_payload) in [
        ("started", false, None),
        ("failed", true, Some(canonical_payload.clone())),
        ("cancelled", true, Some(json!({"type":"cancelled"}))),
    ] {
        for (suffix, exhaustion_key, exhaustion_payload) in [
            ("missing_key", None, Some(canonical_payload.clone())),
            (
                "missing_payload",
                Some("canonical"),
                Option::<serde_json::Value>::None,
            ),
            ("missing_both", None, None),
        ] {
            let command_id = fixture.additional_command().await;
            let invocation_id = Uuid::now_v7();
            let canonical_key = format!("harness-terminal:{invocation_id}");
            let exhaustion_key = exhaustion_key.map(|_| canonical_key.clone());
            let terminal_key = if terminal {
                Some(canonical_key.clone())
            } else {
                None
            };
            let error = sqlx::query(
                "INSERT INTO harness_invocations \
                 (invocation_id, command_id, command_revision, profile_id, profile_digest, payload_digest, \
                  state, attempt, prompt_accepted, terminal, terminal_request_digest, terminal_payload, \
                  pre_accept_exhausted, exhaustion_request_digest, exhaustion_payload) \
                 VALUES ($1, $2, 0, $3, $4, $5, $6, 0, FALSE, $7, $8, $9, TRUE, $10, $11)",
            )
            .bind(invocation_id)
            .bind(command_id.as_uuid())
            .bind(fixture.profile_id.as_str())
            .bind(&fixture.profile_digest)
            .bind(format!("sha256:null-exhaustion-{state}-{suffix}"))
            .bind(state)
            .bind(terminal)
            .bind(terminal_key)
            .bind(terminal_payload.clone())
            .bind(exhaustion_key)
            .bind(exhaustion_payload)
            .execute(&fixture.pool)
            .await
            .expect_err("null exhaustion receipt must be rejected");
            assert_eq!(
                error.as_database_error().unwrap().code().as_deref(),
                Some("23514"),
                "unexpected rejection for {state}/{suffix}"
            );
            let persisted: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM harness_invocations WHERE invocation_id = $1",
            )
            .bind(invocation_id)
            .fetch_one(&fixture.pool)
            .await
            .unwrap();
            assert_eq!(persisted, 0, "null row persisted for {state}/{suffix}");
        }
    }
}

#[tokio::test]
async fn exhausted_rows_reject_null_receipt_updates_for_every_settlement_shape() {
    let Some(fixture) = HarnessStoreFixture::new().await else {
        return;
    };
    let canonical_payload = json!({
        "type": "failed",
        "code": "harness_failed",
        "detail": "harness pre-accept attempt budget exhausted"
    });
    for (state, terminal, terminal_payload) in [
        ("started", false, None),
        ("failed", true, Some(canonical_payload.clone())),
        ("cancelled", true, Some(json!({"type":"cancelled"}))),
    ] {
        let command_id = fixture.additional_command().await;
        let invocation_id = Uuid::now_v7();
        let canonical_key = format!("harness-terminal:{invocation_id}");
        sqlx::query(
            "INSERT INTO harness_invocations \
             (invocation_id, command_id, command_revision, profile_id, profile_digest, payload_digest, \
              state, attempt, prompt_accepted, terminal, terminal_request_digest, terminal_payload, \
              pre_accept_exhausted, exhaustion_request_digest, exhaustion_payload) \
             VALUES ($1, $2, 0, $3, $4, $5, $6, 0, FALSE, $7, $8, $9, TRUE, $10, $11)",
        )
        .bind(invocation_id)
        .bind(command_id.as_uuid())
        .bind(fixture.profile_id.as_str())
        .bind(&fixture.profile_digest)
        .bind(format!("sha256:null-update-{state}"))
        .bind(state)
        .bind(terminal)
        .bind(terminal.then(|| canonical_key.clone()))
        .bind(terminal_payload)
        .bind(&canonical_key)
        .bind(&canonical_payload)
        .execute(&fixture.pool)
        .await
        .unwrap();
        let before: serde_json::Value = sqlx::query_scalar(
            "SELECT row_to_json(harness_invocations) FROM harness_invocations WHERE invocation_id = $1",
        )
        .bind(invocation_id)
        .fetch_one(&fixture.pool)
        .await
        .unwrap();
        for mutation in [
            "exhaustion_request_digest = NULL",
            "exhaustion_payload = NULL",
            "exhaustion_request_digest = NULL, exhaustion_payload = NULL",
        ] {
            let error = sqlx::query(&format!(
                "UPDATE harness_invocations SET {mutation} WHERE invocation_id = $1"
            ))
            .bind(invocation_id)
            .execute(&fixture.pool)
            .await
            .expect_err("null exhaustion receipt update must be rejected");
            assert_eq!(
                error.as_database_error().unwrap().code().as_deref(),
                Some("55000"),
                "unexpected update rejection for {state}/{mutation}"
            );
            let after: serde_json::Value = sqlx::query_scalar(
                "SELECT row_to_json(harness_invocations) FROM harness_invocations WHERE invocation_id = $1",
            )
            .bind(invocation_id)
            .fetch_one(&fixture.pool)
            .await
            .unwrap();
            assert_eq!(after, before, "null update changed {state} row: {mutation}");
        }
    }
}

#[tokio::test]
async fn registration_replay_and_terminal_replay_require_the_same_digests() {
    let Some(fixture) = HarnessStoreFixture::new().await else {
        return;
    };
    let registration = HarnessPluginRegistration {
        profile_id: fixture.profile_id.clone(),
        profile_digest: fixture.profile_digest.clone(),
        source_repository: "https://example.test/harness".to_owned(),
        source_revision: "0123456789abcdef0123456789abcdef01234567".to_owned(),
        transport: HarnessTransport::AcpStdio,
        enabled: true,
    };
    fixture
        .store
        .register_harness_plugin(registration.clone())
        .await
        .unwrap();
    let mut drift = registration;
    drift.profile_digest = "sha256:profile-b".to_owned();
    assert!(matches!(
        fixture
            .store
            .register_harness_plugin(drift)
            .await
            .unwrap_err(),
        StoreError::IdempotencyConflict,
    ));

    let invocation = fixture.prepare("sha256:payload-a").await.unwrap();
    let terminal_key = format!("harness-terminal:{}", invocation.invocation_id.as_uuid());
    assert!(matches!(
        fixture
            .store
            .settle_harness_invocation(
                &invocation.invocation_id,
                0,
                HarnessInvocationState::Cancelled,
                &terminal_key,
                &json!({"type":"cancelled"}),
            )
            .await
            .unwrap_err(),
        StoreError::RevisionConflict,
    ));
    sqlx::query(
        "UPDATE agent_commands SET state = 'cancelled', revision = revision + 1 WHERE id = $1",
    )
    .bind(fixture.command_id.as_uuid())
    .execute(&fixture.pool)
    .await
    .unwrap();
    fixture
        .store
        .settle_harness_invocation(
            &invocation.invocation_id,
            0,
            HarnessInvocationState::Cancelled,
            &terminal_key,
            &json!({"type":"cancelled"}),
        )
        .await
        .unwrap();
    fixture
        .store
        .settle_harness_invocation(
            &invocation.invocation_id,
            0,
            HarnessInvocationState::Cancelled,
            &terminal_key,
            &json!({"type":"cancelled"}),
        )
        .await
        .unwrap();
    assert!(matches!(
        fixture
            .store
            .settle_harness_invocation(
                &invocation.invocation_id,
                0,
                HarnessInvocationState::Cancelled,
                "sha256:terminal-b",
                &json!({"type":"cancelled"}),
            )
            .await
            .unwrap_err(),
        StoreError::IdempotencyConflict,
    ));
}

#[tokio::test]
async fn completed_command_receipt_must_match_the_exact_harness_terminal() {
    let Some(fixture) = HarnessStoreFixture::new().await else {
        return;
    };
    let invocation = fixture.prepare("sha256:receipt-identity").await.unwrap();
    fixture
        .store
        .mark_harness_invocation_started(&invocation.invocation_id, 0)
        .await
        .unwrap();
    fixture
        .store
        .mark_harness_prompt_accepted(&invocation.invocation_id, 0)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE agent_commands SET state = 'completed', revision = revision + 1, \
         completion_idempotency_key = 'harness-result:wrong', \
         completion_request_digest = 'sha256:wrong', \
         result = $1 WHERE id = $2",
    )
    .bind(json!({
        "type":"command_failed",
        "payload":{
            "event_id":"command-failed:wrong",
            "command_key":"harness:store",
            "code":"harness_failed"
        }
    }))
    .bind(fixture.command_id.as_uuid())
    .execute(&fixture.pool)
    .await
    .unwrap();

    assert!(matches!(
        fixture
            .store
            .settle_harness_invocation(
                &invocation.invocation_id,
                0,
                HarnessInvocationState::Completed,
                &format!("harness-terminal:{}", invocation.invocation_id.as_uuid()),
                &json!({"type":"completed","outcome":"ok","fields":{},"history":[]}),
            )
            .await
            .unwrap_err(),
        StoreError::IdempotencyConflict,
    ));
}

#[tokio::test]
async fn immutable_identity_and_invalid_state_edges_are_rejected_by_database() {
    let Some(fixture) = HarnessStoreFixture::new().await else {
        return;
    };
    let invocation = fixture.prepare("sha256:payload-a").await.unwrap();
    let identity_error = sqlx::query("UPDATE harness_invocations SET payload_digest = 'sha256:tampered' WHERE invocation_id = $1")
        .bind(invocation.invocation_id.as_uuid())
        .execute(&fixture.pool)
        .await
        .unwrap_err();
    assert_eq!(
        identity_error
            .as_database_error()
            .unwrap()
            .code()
            .as_deref(),
        Some("55000")
    );
    let edge_error =
        sqlx::query("UPDATE harness_invocations SET state = 'accepted' WHERE invocation_id = $1")
            .bind(invocation.invocation_id.as_uuid())
            .execute(&fixture.pool)
            .await
            .unwrap_err();
    assert_eq!(
        edge_error.as_database_error().unwrap().code().as_deref(),
        Some("55000")
    );
    let delete_error = sqlx::query("DELETE FROM harness_invocations WHERE invocation_id = $1")
        .bind(invocation.invocation_id.as_uuid())
        .execute(&fixture.pool)
        .await
        .unwrap_err();
    assert_eq!(
        delete_error.as_database_error().unwrap().code().as_deref(),
        Some("55000")
    );
}
