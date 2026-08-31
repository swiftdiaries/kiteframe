use serde_json::Value;
use sqlx::{PgPool, Row};
use uuid::Uuid;

pub const ISOLATED_DATABASE_TOKEN_ENV: &str = "KITEFRAME_ISOLATED_DATABASE_TOKEN";
const ISOLATION_MARKER_PREFIX: &str = "kiteframe-isolated-postgres16:";

#[derive(Debug, thiserror::Error)]
pub enum Slice4ProofError {
    #[error("DATABASE_URL must target a fresh PostgreSQL 16 database")]
    MissingDatabaseUrl,
    #[error("KITEFRAME_ISOLATED_DATABASE_TOKEN is required for the live proof")]
    MissingIsolationToken,
    #[error("PostgreSQL major version 16 is required")]
    PostgreSql16Required,
    #[error("isolated PostgreSQL database is not fresh")]
    DatabaseNotFresh,
    #[error("isolated database marker is invalid")]
    InvalidIsolationMarker,
    #[error("{0} is malformed")]
    MalformedRow(&'static str),
    #[error(transparent)]
    Database(#[from] sqlx::Error),
}

pub fn required_database_url_from(
    database_url: Option<String>,
) -> Result<String, Slice4ProofError> {
    database_url
        .filter(|value| !value.trim().is_empty())
        .ok_or(Slice4ProofError::MissingDatabaseUrl)
}

pub fn required_isolation_token_from(
    isolation_token: Option<String>,
) -> Result<String, Slice4ProofError> {
    isolation_token
        .filter(|value| !value.trim().is_empty())
        .ok_or(Slice4ProofError::MissingIsolationToken)
}

pub fn expected_isolation_marker(isolation_token: &str) -> String {
    format!("{ISOLATION_MARKER_PREFIX}{isolation_token}")
}

pub fn validate_isolated_database_properties(
    server_version_num: i64,
    user_table_count: i64,
    marker: &str,
    isolation_token: &str,
) -> Result<(), Slice4ProofError> {
    if server_version_num / 10_000 != 16 {
        return Err(Slice4ProofError::PostgreSql16Required);
    }
    if user_table_count != 0 {
        return Err(Slice4ProofError::DatabaseNotFresh);
    }
    if marker != expected_isolation_marker(isolation_token) {
        return Err(Slice4ProofError::InvalidIsolationMarker);
    }
    Ok(())
}

/// Validates helper-issued isolation before `PostgresStore::connect` can apply migrations.
pub async fn verify_isolated_database_pre_migration(
    pool: &PgPool,
    isolation_token: &str,
) -> Result<(), Slice4ProofError> {
    let server_version_num: String = sqlx::query("SHOW server_version_num")
        .fetch_one(pool)
        .await?
        .try_get(0)?;
    let server_version_num = server_version_num
        .parse::<i64>()
        .map_err(|_| Slice4ProofError::MalformedRow("PostgreSQL server version"))?;
    let user_table_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM pg_catalog.pg_tables \
         WHERE schemaname NOT IN ('pg_catalog', 'information_schema')",
    )
    .fetch_one(pool)
    .await?;
    let marker: String = sqlx::query_scalar(
        "SELECT COALESCE(shobj_description(oid, 'pg_database'), '') \
         FROM pg_catalog.pg_database WHERE datname = current_database()",
    )
    .fetch_one(pool)
    .await?;
    validate_isolated_database_properties(
        server_version_num,
        user_table_count,
        &marker,
        isolation_token,
    )
}

#[derive(Clone, Copy, Debug)]
pub struct AcceptedDeliveryKey<'a> {
    pub connector_id: &'a str,
    pub configuration_version: u64,
    pub binding_id: &'a str,
    pub provider_delivery_id: &'a str,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DeliveryFingerprint {
    pub connector_id: String,
    pub configuration_version: u64,
    pub binding_id: String,
    pub provider_delivery_id: String,
    pub outcome: String,
    pub event_cursor: Option<u64>,
    pub event_digest: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BindingCursorFingerprint {
    pub connector_id: String,
    pub configuration_version: u64,
    pub binding_id: String,
    pub last_cursor: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WaitFingerprint {
    pub id: Uuid,
    pub command_id: Uuid,
    pub connector_id: String,
    pub configuration_version: u64,
    pub binding_id: String,
    pub event_type: String,
    pub correlation_paths: Value,
    pub correlation_values: Value,
    pub state: String,
    pub after_cursor: u64,
    pub matched_event_cursor: Option<u64>,
    pub expected_task_revision: u64,
    pub expected_command_revision: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CommandFingerprint {
    pub id: Uuid,
    pub runtime_key: String,
    pub command_kind: String,
    pub state: String,
    pub revision: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TaskFingerprint {
    pub state: String,
    pub operational_status: String,
    pub revision: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GoalFingerprint {
    pub phase: String,
    pub revision: u64,
    pub current_blocker_id: Option<Uuid>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RuntimeSnapshotFingerprint {
    pub task_revision: u64,
    pub snapshot_digest: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TransitionFingerprint {
    pub id: Uuid,
    pub idempotency_key: String,
    pub source_event_id: Option<String>,
    pub expected_task_revision: u64,
    pub committed_task_revision: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DownstreamStateFingerprint {
    NotMigrated,
    Rows(Vec<Value>),
}

/// A downstream migration supplies a query returning one JSONB `fingerprint`
/// column per row. The support API orders each result by `fingerprint::text`,
/// so caller query order cannot make the proof nondeterministic. `None` keeps
/// today's pre-migration suites buildable without absent relation references.
#[derive(Clone, Copy, Debug)]
pub struct DownstreamFingerprintQuery<'a> {
    sql: &'a str,
}

impl<'a> DownstreamFingerprintQuery<'a> {
    pub const fn new(sql: &'a str) -> Self {
        Self { sql }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct DownstreamFingerprintQueries<'a> {
    pub event_dispatch: Option<DownstreamFingerprintQuery<'a>>,
    pub context_reservations: Option<DownstreamFingerprintQuery<'a>>,
    pub context_results: Option<DownstreamFingerprintQuery<'a>>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Slice4StateFingerprint {
    pub goal: GoalFingerprint,
    pub runtime_snapshot: RuntimeSnapshotFingerprint,
    pub binding_cursor: Option<BindingCursorFingerprint>,
    pub delivery: Option<DeliveryFingerprint>,
    pub waits: Vec<WaitFingerprint>,
    pub commands: Vec<CommandFingerprint>,
    pub task: TaskFingerprint,
    pub transitions: Vec<TransitionFingerprint>,
    pub event_dispatch: DownstreamStateFingerprint,
    pub context_reservations: DownstreamStateFingerprint,
    pub context_results: DownstreamStateFingerprint,
}

pub async fn fingerprint_slice4_state(
    pool: &PgPool,
    task_id: Uuid,
    delivery_key: Option<AcceptedDeliveryKey<'_>>,
    downstream_queries: DownstreamFingerprintQueries<'_>,
) -> Result<Slice4StateFingerprint, Slice4ProofError> {
    let delivery = if let Some(key) = delivery_key {
        let configuration_version = i64::try_from(key.configuration_version)
            .map_err(|_| Slice4ProofError::MalformedRow("delivery configuration version"))?;
        sqlx::query(
            "SELECT connector_id, configuration_version, binding_id, provider_delivery_id, \
                    outcome, event_cursor, event_digest \
             FROM semantic_event_deliveries \
             WHERE connector_id = $1 AND configuration_version = $2 AND binding_id = $3 \
               AND provider_delivery_id = $4",
        )
        .bind(key.connector_id)
        .bind(configuration_version)
        .bind(key.binding_id)
        .bind(key.provider_delivery_id)
        .fetch_optional(pool)
        .await?
        .map(delivery_fingerprint)
        .transpose()?
    } else {
        None
    };

    let binding_cursor = if let Some(key) = delivery_key {
        let configuration_version = i64::try_from(key.configuration_version)
            .map_err(|_| Slice4ProofError::MalformedRow("cursor configuration version"))?;
        sqlx::query(
            "SELECT connector_id, configuration_version, binding_id, last_cursor \
             FROM semantic_event_binding_cursors \
             WHERE connector_id = $1 AND configuration_version = $2 AND binding_id = $3",
        )
        .bind(key.connector_id)
        .bind(configuration_version)
        .bind(key.binding_id)
        .fetch_optional(pool)
        .await?
        .map(binding_cursor_fingerprint)
        .transpose()?
    } else {
        None
    };

    let wait_rows = sqlx::query(
        "SELECT id, command_id, connector_id, configuration_version, binding_id, event_type, \
                correlation_paths, correlation_values, state, after_cursor, matched_event_cursor, \
                expected_task_revision, expected_command_revision \
         FROM durable_event_waits WHERE task_id = $1 ORDER BY command_id, id",
    )
    .bind(task_id)
    .fetch_all(pool)
    .await?;
    let waits = wait_rows
        .iter()
        .map(wait_fingerprint)
        .collect::<Result<Vec<_>, _>>()?;

    let command_rows = sqlx::query(
        "SELECT id, runtime_key, command_kind, state, revision \
         FROM agent_commands WHERE task_id = $1 ORDER BY id",
    )
    .bind(task_id)
    .fetch_all(pool)
    .await?;
    let commands = command_rows
        .iter()
        .map(command_fingerprint)
        .collect::<Result<Vec<_>, _>>()?;

    let task_row =
        sqlx::query("SELECT state, operational_status, revision FROM user_tasks WHERE id = $1")
            .bind(task_id)
            .fetch_one(pool)
            .await?;
    let task = TaskFingerprint {
        state: task_row.get("state"),
        operational_status: task_row.get("operational_status"),
        revision: nonnegative(task_row.get("revision"), "task revision")?,
    };

    let goal_row = sqlx::query(
        "SELECT phase, revision, current_blocker_id FROM goal_states WHERE task_id = $1",
    )
    .bind(task_id)
    .fetch_one(pool)
    .await?;
    let goal = GoalFingerprint {
        phase: goal_row.get("phase"),
        revision: nonnegative(goal_row.get("revision"), "goal revision")?,
        current_blocker_id: goal_row.get("current_blocker_id"),
    };

    let runtime_snapshot_row = sqlx::query(
        "SELECT task_revision, snapshot_digest FROM agent_runtime_snapshots WHERE task_id = $1",
    )
    .bind(task_id)
    .fetch_one(pool)
    .await?;
    let runtime_snapshot = RuntimeSnapshotFingerprint {
        task_revision: positive(
            runtime_snapshot_row.get("task_revision"),
            "runtime snapshot task revision",
        )?,
        snapshot_digest: runtime_snapshot_row.get("snapshot_digest"),
    };

    let transition_rows = sqlx::query(
        "SELECT id, idempotency_key, source_event_id, expected_task_revision, \
                committed_task_revision \
         FROM agent_transitions WHERE task_id = $1 ORDER BY committed_task_revision, id",
    )
    .bind(task_id)
    .fetch_all(pool)
    .await?;
    let transitions = transition_rows
        .iter()
        .map(transition_fingerprint)
        .collect::<Result<Vec<_>, _>>()?;

    let event_dispatch =
        downstream_fingerprint(pool, task_id, downstream_queries.event_dispatch).await?;
    let context_reservations =
        downstream_fingerprint(pool, task_id, downstream_queries.context_reservations).await?;
    let context_results =
        downstream_fingerprint(pool, task_id, downstream_queries.context_results).await?;

    Ok(Slice4StateFingerprint {
        goal,
        runtime_snapshot,
        binding_cursor,
        delivery,
        waits,
        commands,
        task,
        transitions,
        event_dispatch,
        context_reservations,
        context_results,
    })
}

fn delivery_fingerprint(
    row: sqlx::postgres::PgRow,
) -> Result<DeliveryFingerprint, Slice4ProofError> {
    Ok(DeliveryFingerprint {
        connector_id: row.get("connector_id"),
        configuration_version: positive(
            row.get("configuration_version"),
            "delivery configuration version",
        )?,
        binding_id: row.get("binding_id"),
        provider_delivery_id: row.get("provider_delivery_id"),
        outcome: row.get("outcome"),
        event_cursor: optional_positive(row.get("event_cursor"), "delivery event cursor")?,
        event_digest: row.get("event_digest"),
    })
}

fn binding_cursor_fingerprint(
    row: sqlx::postgres::PgRow,
) -> Result<BindingCursorFingerprint, Slice4ProofError> {
    Ok(BindingCursorFingerprint {
        connector_id: row.get("connector_id"),
        configuration_version: positive(
            row.get("configuration_version"),
            "cursor configuration version",
        )?,
        binding_id: row.get("binding_id"),
        last_cursor: nonnegative(row.get("last_cursor"), "binding last cursor")?,
    })
}

async fn downstream_fingerprint(
    pool: &PgPool,
    task_id: Uuid,
    query: Option<DownstreamFingerprintQuery<'_>>,
) -> Result<DownstreamStateFingerprint, Slice4ProofError> {
    let Some(query) = query else {
        return Ok(DownstreamStateFingerprint::NotMigrated);
    };
    let deterministic_query = format!(
        "SELECT fingerprint FROM ({}) AS downstream_fingerprints ORDER BY fingerprint::text",
        query.sql
    );
    let rows = sqlx::query(&deterministic_query)
        .bind(task_id)
        .fetch_all(pool)
        .await?;
    let fingerprints = rows
        .iter()
        .map(|row| row.try_get("fingerprint"))
        .collect::<Result<Vec<Value>, _>>()?;
    Ok(DownstreamStateFingerprint::Rows(fingerprints))
}

fn wait_fingerprint(row: &sqlx::postgres::PgRow) -> Result<WaitFingerprint, Slice4ProofError> {
    Ok(WaitFingerprint {
        id: row.get("id"),
        command_id: row.get("command_id"),
        connector_id: row.get("connector_id"),
        configuration_version: positive(
            row.get("configuration_version"),
            "wait configuration version",
        )?,
        binding_id: row.get("binding_id"),
        event_type: row.get("event_type"),
        correlation_paths: row.get("correlation_paths"),
        correlation_values: row.get("correlation_values"),
        state: row.get("state"),
        after_cursor: nonnegative(row.get("after_cursor"), "wait after cursor")?,
        matched_event_cursor: optional_positive(
            row.get("matched_event_cursor"),
            "matched event cursor",
        )?,
        expected_task_revision: positive(
            row.get("expected_task_revision"),
            "wait expected task revision",
        )?,
        expected_command_revision: nonnegative(
            row.get("expected_command_revision"),
            "wait expected command revision",
        )?,
    })
}

fn command_fingerprint(
    row: &sqlx::postgres::PgRow,
) -> Result<CommandFingerprint, Slice4ProofError> {
    Ok(CommandFingerprint {
        id: row.get("id"),
        runtime_key: row.get("runtime_key"),
        command_kind: row.get("command_kind"),
        state: row.get("state"),
        revision: nonnegative(row.get("revision"), "command revision")?,
    })
}

fn transition_fingerprint(
    row: &sqlx::postgres::PgRow,
) -> Result<TransitionFingerprint, Slice4ProofError> {
    Ok(TransitionFingerprint {
        id: row.get("id"),
        idempotency_key: row.get("idempotency_key"),
        source_event_id: row.get("source_event_id"),
        expected_task_revision: nonnegative(
            row.get("expected_task_revision"),
            "transition expected task revision",
        )?,
        committed_task_revision: positive(
            row.get("committed_task_revision"),
            "transition committed task revision",
        )?,
    })
}

fn nonnegative(value: i64, name: &'static str) -> Result<u64, Slice4ProofError> {
    u64::try_from(value).map_err(|_| Slice4ProofError::MalformedRow(name))
}

fn positive(value: i64, name: &'static str) -> Result<u64, Slice4ProofError> {
    let value = nonnegative(value, name)?;
    if value == 0 {
        return Err(Slice4ProofError::MalformedRow(name));
    }
    Ok(value)
}

fn optional_positive(
    value: Option<i64>,
    name: &'static str,
) -> Result<Option<u64>, Slice4ProofError> {
    value.map(|value| positive(value, name)).transpose()
}
