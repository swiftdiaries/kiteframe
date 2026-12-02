use sqlx::{Postgres, Row, Transaction};

use crate::{
    AgentCommandId, IdempotencyKey, PrincipalId, RuntimeCommandKey, SessionId, UserTaskId,
};

use super::{PostgresStore, StoreError};

/// Immutable receipt-to-kernel handoff.  It contains only identities and
/// revisions; the context artifact remains connector-owned metadata.
#[derive(Clone, Debug)]
pub(crate) struct ContextResultDispatch {
    pub dispatch_id: uuid::Uuid,
    pub artifact_id: uuid::Uuid,
    pub session_id: SessionId,
    pub task_id: UserTaskId,
    pub command_id: AgentCommandId,
    pub expected_task_revision: u64,
    pub expected_command_revision: u64,
    pub task_owner: PrincipalId,
    /// False only for a handoff pinned before selection checked ownership.
    pub owns_connector: bool,
    pub command_key: RuntimeCommandKey,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct ContextResultCursor {
    created_at: time::OffsetDateTime,
    pub dispatch_id: uuid::Uuid,
}

pub(crate) struct ReservedContextResult {
    pub cursor: ContextResultCursor,
    pub dispatch: Result<ContextResultDispatch, StoreError>,
}

pub(super) async fn reserve_context_result_dispatch(
    tx: &mut Transaction<'_, Postgres>,
    reservation_id: uuid::Uuid,
    artifact_id: uuid::Uuid,
    task_id: UserTaskId,
    command_id: AgentCommandId,
    expected_task_revision: u64,
    expected_command_revision: u64,
) -> Result<(), StoreError> {
    sqlx::query(
        "INSERT INTO context_result_dispatches \
         (id, reservation_id, artifact_id, task_id, command_id, expected_task_revision, \
          expected_command_revision) \
         VALUES ($1, $2, $3, $4, $5, $6, $7)",
    )
    .bind(uuid::Uuid::now_v7())
    .bind(reservation_id)
    .bind(artifact_id)
    .bind(task_id.as_uuid())
    .bind(command_id.as_uuid())
    .bind(i64::try_from(expected_task_revision).map_err(|_| {
        StoreError::InvalidData("context-result task revision is malformed".to_owned())
    })?)
    .bind(i64::try_from(expected_command_revision).map_err(|_| {
        StoreError::InvalidData("context-result command revision is malformed".to_owned())
    })?)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

impl PostgresStore {
    pub(crate) async fn context_result_dispatch_for_artifact(
        &self,
        artifact_id: uuid::Uuid,
    ) -> Result<ContextResultDispatch, StoreError> {
        load_dispatch(self.pool(), artifact_id).await
    }

    /// Pages reserved handoffs oldest first. The cursor moves past every row
    /// that was read, so a row that stays reserved is never read twice by one
    /// recovery pass.
    pub(crate) async fn reserved_context_result_dispatches(
        &self,
        task_id: Option<&UserTaskId>,
        after: Option<ContextResultCursor>,
        limit: i64,
    ) -> Result<Vec<ReservedContextResult>, StoreError> {
        let rows = sqlx::query(
            "SELECT d.id AS dispatch_id, d.created_at, d.artifact_id, t.session_id, d.task_id, \
                    d.command_id, d.expected_task_revision, d.expected_command_revision, \
                    t.principal, c.runtime_key, cc.owner_principal = t.principal AS owns_connector \
             FROM context_result_dispatches d \
             JOIN user_tasks t ON t.id = d.task_id \
             JOIN context_artifacts a ON a.id = d.artifact_id \
             JOIN connector_configurations cc ON cc.connector_id = a.connector_id \
             JOIN agent_commands c ON c.task_id = d.task_id AND c.id = d.command_id \
             WHERE d.state = 'reserved' AND ($2::uuid IS NULL OR d.task_id = $2) \
               AND ($3::timestamptz IS NULL OR (d.created_at, d.id) > ($3, $4::uuid)) \
             ORDER BY d.created_at, d.id LIMIT $1",
        )
        .bind(limit)
        .bind(task_id.map(|task_id| *task_id.as_uuid()))
        .bind(after.map(|cursor| cursor.created_at))
        .bind(after.map(|cursor| cursor.dispatch_id))
        .fetch_all(self.pool())
        .await?;
        Ok(rows
            .iter()
            .map(|row| ReservedContextResult {
                cursor: ContextResultCursor {
                    created_at: row.get("created_at"),
                    dispatch_id: row.get("dispatch_id"),
                },
                dispatch: dispatch_from_row(row),
            })
            .collect())
    }

    /// The state of the dispatched command once this artifact's completion or
    /// late audit is already recorded on it, and `None` before that.
    pub(crate) async fn recorded_context_result_state(
        &self,
        dispatch: &ContextResultDispatch,
        completion_key: &IdempotencyKey,
    ) -> Result<Option<String>, StoreError> {
        Ok(sqlx::query_scalar(
            "SELECT state FROM agent_commands \
             WHERE task_id = $1 AND id = $2 AND completion_idempotency_key = $3",
        )
        .bind(dispatch.task_id.as_uuid())
        .bind(dispatch.command_id.as_uuid())
        .bind(completion_key.as_str())
        .fetch_optional(self.pool())
        .await?)
    }

    pub(crate) async fn complete_context_result_dispatch(
        &self,
        dispatch_id: uuid::Uuid,
    ) -> Result<(), StoreError> {
        update_dispatch_state(self, dispatch_id, "completed").await
    }

    pub(crate) async fn late_context_result_dispatch(
        &self,
        dispatch_id: uuid::Uuid,
    ) -> Result<(), StoreError> {
        update_dispatch_state(self, dispatch_id, "late").await
    }
}

async fn load_dispatch(
    pool: &sqlx::PgPool,
    artifact_id: uuid::Uuid,
) -> Result<ContextResultDispatch, StoreError> {
    let row = sqlx::query(
        "SELECT d.id AS dispatch_id, d.artifact_id, t.session_id, d.task_id, d.command_id, \
                d.expected_task_revision, d.expected_command_revision, t.principal, \
                c.runtime_key, cc.owner_principal = t.principal AS owns_connector \
         FROM context_result_dispatches d \
         JOIN user_tasks t ON t.id = d.task_id \
         JOIN context_artifacts a ON a.id = d.artifact_id \
         JOIN connector_configurations cc ON cc.connector_id = a.connector_id \
         JOIN agent_commands c ON c.task_id = d.task_id AND c.id = d.command_id \
         WHERE d.artifact_id = $1",
    )
    .bind(artifact_id)
    .fetch_optional(pool)
    .await?
    .ok_or(StoreError::RevisionConflict)?;
    dispatch_from_row(&row)
}

async fn update_dispatch_state(
    store: &PostgresStore,
    dispatch_id: uuid::Uuid,
    state: &str,
) -> Result<(), StoreError> {
    let timestamp = if state == "completed" {
        "completed_at"
    } else {
        "late_at"
    };
    let query = format!(
        "UPDATE context_result_dispatches SET state = $1, {timestamp} = CURRENT_TIMESTAMP \
         WHERE id = $2 AND state = 'reserved'"
    );
    sqlx::query(&query)
        .bind(state)
        .bind(dispatch_id)
        .execute(store.pool())
        .await?;
    Ok(())
}

fn dispatch_from_row(row: &sqlx::postgres::PgRow) -> Result<ContextResultDispatch, StoreError> {
    let task_revision: i64 = row.get("expected_task_revision");
    let command_revision: i64 = row.get("expected_command_revision");
    Ok(ContextResultDispatch {
        dispatch_id: row.get("dispatch_id"),
        artifact_id: row.get("artifact_id"),
        session_id: SessionId::new(row.get("session_id")),
        task_id: UserTaskId::new(row.get("task_id")),
        command_id: AgentCommandId::new(row.get("command_id")),
        expected_task_revision: u64::try_from(task_revision).map_err(|_| {
            StoreError::InvalidData("context-result task revision is malformed".to_owned())
        })?,
        expected_command_revision: u64::try_from(command_revision).map_err(|_| {
            StoreError::InvalidData("context-result command revision is malformed".to_owned())
        })?,
        task_owner: PrincipalId::new(row.get::<String, _>("principal")).map_err(|error| {
            StoreError::InvalidData(format!("context-result task owner is malformed: {error}"))
        })?,
        owns_connector: row.get("owns_connector"),
        command_key: RuntimeCommandKey::new(row.get::<String, _>("runtime_key")).map_err(
            |error| {
                StoreError::InvalidData(format!("context-result command key is malformed: {error}"))
            },
        )?,
    })
}
