use serde_json::{Value, json};
use sqlx::{Postgres, Row, Transaction, postgres::PgRow};

use crate::{
    AcceptedSemanticEvent, AgentCommandId, AgentCommandState, AgentCommandView, ClaimAgentCommand,
    ConnectorId, IdempotencyKey, KernelCommandPayload, PrincipalId, RuntimeCommandKey, SessionId,
    UserTaskId, WaitForEvent, canonical_json, canonical_sha256,
};

use super::{PostgresStore, StoreError};

use crate::event_wait::{MatchedEventDispatch, MatchedEventWait, MatchedEventWaitClaim};

const EVENT_WAIT_CLAIMANT: &str = "event-wait-dispatcher";

pub(crate) struct UnreservedEventDispatchRecovery {
    pub(crate) processed: i64,
}

/// Register every newly persisted `WaitForEvent` command in the same
/// transaction that makes its task revision visible. This is the cursor
/// boundary: an event that already has a cursor at this point is historical
/// and can never be claimed by this wait.
pub(super) async fn register_event_waits_for_transition(
    tx: &mut Transaction<'_, Postgres>,
    task_id: &UserTaskId,
    transition_id: uuid::Uuid,
    expected_task_revision: u64,
) -> Result<(), StoreError> {
    let rows = sqlx::query(
        "SELECT id, payload, revision FROM agent_commands \
         WHERE task_id = $1 AND transition_id = $2 AND command_kind = 'wait_for_event' \
         ORDER BY ordinal",
    )
    .bind(task_id.as_uuid())
    .bind(transition_id)
    .fetch_all(&mut **tx)
    .await?;
    for row in rows {
        let command_id = AgentCommandId::new(row.get("id"));
        let command_revision = nonnegative_u64(
            row.get("revision"),
            "event-wait command revision is malformed",
        )?;
        let payload: Value = row.get("payload");
        let wait: WaitForEvent = serde_json::from_value(payload)
            .map_err(|_| StoreError::InvalidData("event-wait payload is malformed".to_owned()))?;
        let binding = current_binding(tx, &wait.event_type).await?;
        let correlation_values = normalized_scalar_tuple(&wait.correlation, binding.paths.len())?;
        sqlx::query(
            "INSERT INTO durable_event_waits \
             (id, task_id, command_id, connector_id, configuration_version, binding_id, \
              event_type, correlation_paths, correlation_values, after_cursor, \
              expected_task_revision, expected_command_revision) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)",
        )
        .bind(uuid::Uuid::now_v7())
        .bind(task_id.as_uuid())
        .bind(command_id.as_uuid())
        .bind(&binding.connector_id)
        .bind(to_i64(
            binding.configuration_version,
            "event-wait configuration version is malformed",
        )?)
        .bind(&binding.binding_id)
        .bind(&wait.event_type)
        .bind(serde_json::to_value(&binding.paths).map_err(|error| {
            StoreError::InvalidData(format!(
                "event binding correlation paths are malformed: {error}"
            ))
        })?)
        .bind(correlation_values)
        .bind(to_i64(
            binding.after_cursor,
            "event-wait cursor is malformed",
        )?)
        .bind(to_i64(
            expected_task_revision,
            "event-wait task revision is malformed",
        )?)
        .bind(to_i64(
            command_revision,
            "event-wait command revision is malformed",
        )?)
        .execute(&mut **tx)
        .await?;
    }
    Ok(())
}

impl PostgresStore {
    /// Fences one reserved event handoff under the same dispatch-first and
    /// aggregate lock order used for reservation. A stale handoff becomes a
    /// terminal dispatch before any command claim can occur.
    pub(crate) async fn claim_matched_event_wait_or_mark_stale(
        &self,
        wait: &MatchedEventWait,
    ) -> Result<MatchedEventWaitClaim, StoreError> {
        let mut tx = self.pool().begin().await?;
        let dispatch = sqlx::query(
            "SELECT state, matched_wait_id, reserved_task_revision, reserved_command_revision \
             FROM semantic_event_dispatches \
             WHERE connector_id = $1 AND configuration_version = $2 AND binding_id = $3 \
               AND provider_delivery_id = $4 AND event_cursor = $5 \
             FOR UPDATE",
        )
        .bind(wait.dispatch.connector_id.as_str())
        .bind(to_i64(
            wait.dispatch.configuration_version,
            "semantic event configuration version is malformed",
        )?)
        .bind(&wait.dispatch.binding_id)
        .bind(&wait.dispatch.provider_delivery_id)
        .bind(to_i64(
            wait.dispatch.cursor,
            "semantic event cursor is malformed",
        )?)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(StoreError::RevisionConflict)?;
        if dispatch.get::<String, _>("state") != "reserved" {
            tx.commit().await?;
            return Ok(MatchedEventWaitClaim::Noop);
        }
        if dispatch.get::<uuid::Uuid, _>("matched_wait_id") != wait.wait_id
            || nonnegative_u64(
                dispatch.get("reserved_task_revision"),
                "reserved event task revision is malformed",
            )? != wait.expected_task_revision
            || nonnegative_u64(
                dispatch.get("reserved_command_revision"),
                "reserved event command revision is malformed",
            )? != wait.expected_command_revision
        {
            mark_dispatch_stale(&mut tx, wait, "reservation_revision_mismatch").await?;
            tx.commit().await?;
            return Ok(MatchedEventWaitClaim::Noop);
        }

        let session = sqlx::query("SELECT state FROM sessions WHERE id = $1 FOR UPDATE")
            .bind(wait.session_id.as_uuid())
            .fetch_optional(&mut *tx)
            .await?;
        let Some(session) = session else {
            mark_dispatch_stale(&mut tx, wait, "session_missing").await?;
            tx.commit().await?;
            return Ok(MatchedEventWaitClaim::Noop);
        };
        let task = sqlx::query(
            "SELECT state, operational_status, revision FROM user_tasks \
             WHERE id = $1 AND session_id = $2 FOR UPDATE",
        )
        .bind(wait.task_id.as_uuid())
        .bind(wait.session_id.as_uuid())
        .fetch_optional(&mut *tx)
        .await?;
        let Some(task) = task else {
            mark_dispatch_stale(&mut tx, wait, "task_missing").await?;
            tx.commit().await?;
            return Ok(MatchedEventWaitClaim::Noop);
        };
        let goal =
            sqlx::query("SELECT phase, revision FROM goal_states WHERE task_id = $1 FOR UPDATE")
                .bind(wait.task_id.as_uuid())
                .fetch_optional(&mut *tx)
                .await?;
        let Some(goal) = goal else {
            mark_dispatch_stale(&mut tx, wait, "goal_missing").await?;
            tx.commit().await?;
            return Ok(MatchedEventWaitClaim::Noop);
        };
        let command = sqlx::query(
            "SELECT id, task_id, runtime_key, ordinal, schema_version, command_kind, payload, \
                    payload_digest, state, revision, claimant, claim_idempotency_key, \
                    claim_request_digest \
             FROM agent_commands WHERE task_id = $1 AND id = $2 FOR UPDATE",
        )
        .bind(wait.task_id.as_uuid())
        .bind(wait.command_id.as_uuid())
        .fetch_optional(&mut *tx)
        .await?;
        let Some(command) = command else {
            mark_dispatch_stale(&mut tx, wait, "command_missing").await?;
            tx.commit().await?;
            return Ok(MatchedEventWaitClaim::Noop);
        };

        let task_state: String = task.get("state");
        let command_state: String = command.get("state");
        if task_state == "cancelled" || command_state == "cancelled" {
            tx.commit().await?;
            return Ok(MatchedEventWaitClaim::LateAudit);
        }
        if command_state == "completed" {
            tx.commit().await?;
            return Ok(MatchedEventWaitClaim::Noop);
        }
        if nonnegative_u64(
            task.get("revision"),
            "event-wait task revision is malformed",
        )? != wait.expected_task_revision
        {
            mark_dispatch_stale(&mut tx, wait, "task_revision_mismatch").await?;
            tx.commit().await?;
            return Ok(MatchedEventWaitClaim::Noop);
        }
        if session.get::<String, _>("state") != "active"
            || task_state != "running"
            || goal.get::<String, _>("phase") != "active"
            || task.get::<String, _>("operational_status") != "waiting_for_event"
        {
            tx.commit().await?;
            return Ok(MatchedEventWaitClaim::Noop);
        }
        let idempotency_key =
            IdempotencyKey::new(format!("{EVENT_WAIT_CLAIMANT}:{}", wait.event_id))
                .map_err(|error| StoreError::AgentTransitionInvalid(error.to_string()))?;
        let claim = ClaimAgentCommand {
            session_id: wait.session_id.clone(),
            task_id: wait.task_id.clone(),
            command_id: wait.command_id.clone(),
            expected_command_revision: wait.expected_command_revision,
            claimant: EVENT_WAIT_CLAIMANT.to_owned(),
            idempotency_key: idempotency_key.clone(),
        };
        let claim_digest = event_wait_claim_digest(&claim)?;
        let state: String = command.get("state");
        let revision = nonnegative_u64(
            command.get("revision"),
            "event-wait command revision is malformed",
        )?;
        let claimed = if state == "claimed"
            && revision
                == wait
                    .expected_command_revision
                    .checked_add(1)
                    .ok_or_else(|| {
                        StoreError::InvalidData("event-wait command revision overflowed".to_owned())
                    })?
            && command
                .get::<Option<String>, _>("claim_idempotency_key")
                .as_deref()
                == Some(idempotency_key.as_str())
        {
            if command
                .get::<Option<String>, _>("claim_request_digest")
                .as_deref()
                != Some(claim_digest.as_str())
            {
                return Err(StoreError::IdempotencyConflict);
            }
            event_wait_command_view(&command)?
        } else if state == "pending" && revision == wait.expected_command_revision {
            let claimed = sqlx::query(
                "UPDATE agent_commands SET state = 'claimed', claimant = $1, \
                 claim_idempotency_key = $2, claim_request_digest = $3, revision = revision + 1, \
                 updated_at = CURRENT_TIMESTAMP \
                 WHERE id = $4 AND task_id = $5 AND state = 'pending' AND revision = $6 \
                 RETURNING id, task_id, runtime_key, ordinal, schema_version, command_kind, payload, \
                           payload_digest, state, revision, claimant, claim_idempotency_key, \
                           claim_request_digest",
            )
            .bind(EVENT_WAIT_CLAIMANT)
            .bind(idempotency_key.as_str())
            .bind(&claim_digest)
            .bind(wait.command_id.as_uuid())
            .bind(wait.task_id.as_uuid())
            .bind(to_i64(
                wait.expected_command_revision,
                "event-wait command revision is malformed",
            )?)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(StoreError::RevisionConflict)?;
            let claimed = event_wait_command_view(&claimed)?;
            sqlx::query(
                "INSERT INTO agent_task_events \
                 (task_id, sequence, kind, metadata, task_revision, goal_revision) \
                 SELECT $1, COALESCE(MAX(sequence), 0) + 1, 'command.claimed', $2, $3, $4 \
                 FROM agent_task_events WHERE task_id = $1",
            )
            .bind(wait.task_id.as_uuid())
            .bind(json!({
                "command_id": wait.command_id.as_uuid(),
                "command_key": claimed.key.as_str(),
                "claimant": EVENT_WAIT_CLAIMANT,
                "command_revision": claimed.revision,
            }))
            .bind(task.get::<i64, _>("revision"))
            .bind(goal.get::<i64, _>("revision"))
            .execute(&mut *tx)
            .await?;
            claimed
        } else {
            mark_dispatch_stale(&mut tx, wait, "command_revision_mismatch").await?;
            tx.commit().await?;
            return Ok(MatchedEventWaitClaim::Noop);
        };
        tx.commit().await?;
        Ok(MatchedEventWaitClaim::Claimed(Box::new(claimed)))
    }

    pub(crate) async fn mark_matched_event_dispatch_stale(
        &self,
        wait: &MatchedEventWait,
        reason: &str,
    ) -> Result<(), StoreError> {
        let mut tx = self.pool().begin().await?;
        let row = sqlx::query(
            "SELECT state FROM semantic_event_dispatches \
             WHERE connector_id = $1 AND configuration_version = $2 AND binding_id = $3 \
               AND provider_delivery_id = $4 AND event_cursor = $5 FOR UPDATE",
        )
        .bind(wait.dispatch.connector_id.as_str())
        .bind(to_i64(
            wait.dispatch.configuration_version,
            "semantic event configuration version is malformed",
        )?)
        .bind(&wait.dispatch.binding_id)
        .bind(&wait.dispatch.provider_delivery_id)
        .bind(to_i64(
            wait.dispatch.cursor,
            "semantic event cursor is malformed",
        )?)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(StoreError::RevisionConflict)?;
        if row.get::<String, _>("state") == "reserved" {
            mark_dispatch_stale(&mut tx, wait, reason).await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// Reserves at most one active, cursor-eligible wait for an accepted
    /// semantic event. The caller must pass the reservation to the kernel for
    /// the normal command claim and revision-checked transition.
    pub(crate) async fn match_event_wait(
        &self,
        receipt: &AcceptedSemanticEvent,
    ) -> Result<Option<MatchedEventWait>, StoreError> {
        let mut tx = self.pool().begin().await?;
        let event = sqlx::query(
            "SELECT deliveries.event_type, deliveries.normalized_event \
             FROM semantic_event_dispatches AS dispatches \
             JOIN semantic_event_deliveries AS deliveries \
               ON deliveries.connector_id = dispatches.connector_id \
              AND deliveries.configuration_version = dispatches.configuration_version \
              AND deliveries.binding_id = dispatches.binding_id \
              AND deliveries.provider_delivery_id = dispatches.provider_delivery_id \
              AND deliveries.event_cursor = dispatches.event_cursor \
             WHERE dispatches.connector_id = $1 AND dispatches.configuration_version = $2 \
               AND dispatches.binding_id = $3 AND dispatches.provider_delivery_id = $4 \
               AND dispatches.event_cursor = $5 AND dispatches.state = 'unreserved' \
               AND deliveries.outcome = 'accepted' \
             FOR UPDATE OF dispatches",
        )
        .bind(receipt.connector_id.as_str())
        .bind(to_i64(
            receipt.configuration_version,
            "semantic event configuration version is malformed",
        )?)
        .bind(&receipt.binding_id)
        .bind(&receipt.provider_delivery_id)
        .bind(to_i64(
            receipt.cursor,
            "semantic event cursor is malformed",
        )?)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(event) = event else {
            tx.commit().await?;
            return Ok(None);
        };
        let event_type: String = event.get("event_type");
        let data: Value = event.get("normalized_event");
        let rows = sqlx::query(
            "SELECT waits.id AS wait_id, waits.task_id, waits.command_id, waits.correlation_paths, \
                    waits.correlation_values, waits.expected_task_revision, \
                    waits.expected_command_revision, \
                    tasks.session_id, tasks.principal AS task_owner, commands.runtime_key \
             FROM durable_event_waits AS waits \
             JOIN user_tasks AS tasks ON tasks.id = waits.task_id \
             JOIN goal_states AS goals ON goals.task_id = waits.task_id \
             JOIN agent_commands AS commands \
               ON commands.task_id = waits.task_id AND commands.id = waits.command_id \
             WHERE waits.connector_id = $1 AND waits.configuration_version = $2 \
               AND waits.binding_id = $3 AND waits.event_type = $4 AND waits.state = 'active' \
               AND waits.after_cursor < $5 \
               AND tasks.state = 'running' AND tasks.operational_status = 'waiting_for_event' \
               AND tasks.revision = waits.expected_task_revision \
               AND goals.phase = 'active' \
               AND commands.state = 'pending' \
               AND commands.revision = waits.expected_command_revision \
             ORDER BY waits.created_at, waits.id \
             FOR UPDATE OF waits, tasks, goals, commands",
        )
        .bind(receipt.connector_id.as_str())
        .bind(to_i64(
            receipt.configuration_version,
            "semantic event configuration version is malformed",
        )?)
        .bind(&receipt.binding_id)
        .bind(&event_type)
        .bind(to_i64(
            receipt.cursor,
            "semantic event cursor is malformed",
        )?)
        .fetch_all(&mut *tx)
        .await?;
        let mut matched = None;
        for row in rows {
            let paths: Vec<String> =
                serde_json::from_value(row.get("correlation_paths")).map_err(|_| {
                    StoreError::InvalidData("event-wait correlation paths are malformed".to_owned())
                })?;
            let expected: Value = row.get("correlation_values");
            let actual = scalar_tuple_from_event(&data, &paths)?;
            if canonical_json(&actual).map_err(invalid_data)?
                == canonical_json(&expected).map_err(invalid_data)?
            {
                matched = Some(row);
                break;
            }
        }
        let Some(row) = matched else {
            let updated = sqlx::query(
                "UPDATE semantic_event_dispatches \
                 SET state = 'unmatched', unmatched_at = CURRENT_TIMESTAMP \
                 WHERE connector_id = $1 AND configuration_version = $2 AND binding_id = $3 \
                   AND provider_delivery_id = $4 AND event_cursor = $5 AND state = 'unreserved'",
            )
            .bind(receipt.connector_id.as_str())
            .bind(to_i64(
                receipt.configuration_version,
                "semantic event configuration version is malformed",
            )?)
            .bind(&receipt.binding_id)
            .bind(&receipt.provider_delivery_id)
            .bind(to_i64(
                receipt.cursor,
                "semantic event cursor is malformed",
            )?)
            .execute(&mut *tx)
            .await?;
            if updated.rows_affected() != 1 {
                return Err(StoreError::RevisionConflict);
            }
            tx.commit().await?;
            return Ok(None);
        };
        let wait_id: uuid::Uuid = row.get("wait_id");
        let updated = sqlx::query(
            "UPDATE durable_event_waits SET state = 'matched', matched_event_cursor = $1, \
                    matched_at = CURRENT_TIMESTAMP \
             WHERE id = $2 AND state = 'active'",
        )
        .bind(to_i64(
            receipt.cursor,
            "semantic event cursor is malformed",
        )?)
        .bind(wait_id)
        .execute(&mut *tx)
        .await?;
        if updated.rows_affected() != 1 {
            return Err(StoreError::RevisionConflict);
        }
        let dispatch_updated = sqlx::query(
            "UPDATE semantic_event_dispatches \
             SET state = 'reserved', matched_wait_id = $1, reserved_at = CURRENT_TIMESTAMP, \
                 reserved_task_revision = $2, reserved_command_revision = $3 \
             WHERE connector_id = $4 AND configuration_version = $5 AND binding_id = $6 \
               AND provider_delivery_id = $7 AND event_cursor = $8 AND state = 'unreserved'",
        )
        .bind(wait_id)
        .bind(row.get::<i64, _>("expected_task_revision"))
        .bind(row.get::<i64, _>("expected_command_revision"))
        .bind(receipt.connector_id.as_str())
        .bind(to_i64(
            receipt.configuration_version,
            "semantic event configuration version is malformed",
        )?)
        .bind(&receipt.binding_id)
        .bind(&receipt.provider_delivery_id)
        .bind(to_i64(
            receipt.cursor,
            "semantic event cursor is malformed",
        )?)
        .execute(&mut *tx)
        .await?;
        if dispatch_updated.rows_affected() != 1 {
            return Err(StoreError::RevisionConflict);
        }
        let match_record = matched_event_wait_from_row(&row, event_type, data, receipt)?;
        tx.commit().await?;
        Ok(Some(match_record))
    }

    /// Reconciles accepted deliveries that committed before their dispatcher
    /// could reserve a wait. The dispatch row is locked before any task rows,
    /// so this never retains a binding-cursor lock while acquiring task locks.
    pub(crate) async fn recover_unreserved_event_dispatches(
        &self,
        limit: i64,
    ) -> Result<UnreservedEventDispatchRecovery, StoreError> {
        self.recover_unreserved_event_dispatches_scoped(None, None, limit)
            .await
    }

    #[cfg(feature = "test-support")]
    pub(crate) async fn recover_unreserved_event_dispatches_for_connector(
        &self,
        connector_id: &ConnectorId,
        configuration_version: u64,
        limit: i64,
    ) -> Result<UnreservedEventDispatchRecovery, StoreError> {
        self.recover_unreserved_event_dispatches_scoped(
            Some(connector_id.as_str()),
            Some(to_i64(
                configuration_version,
                "semantic event configuration version is malformed",
            )?),
            limit,
        )
        .await
    }

    async fn recover_unreserved_event_dispatches_scoped(
        &self,
        connector_id: Option<&str>,
        configuration_version: Option<i64>,
        limit: i64,
    ) -> Result<UnreservedEventDispatchRecovery, StoreError> {
        if limit <= 0 {
            return Ok(UnreservedEventDispatchRecovery { processed: 0 });
        }
        let rows = sqlx::query(
            "SELECT deliveries.connector_id, deliveries.configuration_version, deliveries.binding_id, \
                    deliveries.provider_delivery_id, deliveries.event_cursor, deliveries.event_digest \
             FROM semantic_event_dispatches AS dispatches \
             JOIN semantic_event_deliveries AS deliveries \
               ON deliveries.connector_id = dispatches.connector_id \
              AND deliveries.configuration_version = dispatches.configuration_version \
              AND deliveries.binding_id = dispatches.binding_id \
              AND deliveries.provider_delivery_id = dispatches.provider_delivery_id \
              AND deliveries.event_cursor = dispatches.event_cursor \
             WHERE dispatches.state = 'unreserved' AND deliveries.outcome = 'accepted' \
               AND ($2::text IS NULL OR (dispatches.connector_id = $2 \
                    AND dispatches.configuration_version = $3)) \
             ORDER BY dispatches.created_at, dispatches.connector_id, dispatches.configuration_version, \
                      dispatches.binding_id, dispatches.provider_delivery_id \
             LIMIT $1",
        )
        .bind(limit.clamp(1, 256))
        .bind(connector_id)
        .bind(configuration_version)
        .fetch_all(self.pool())
        .await?;
        let processed = i64::try_from(rows.len()).map_err(|_| {
            StoreError::InvalidData(
                "unreserved event dispatch recovery count is malformed".to_owned(),
            )
        })?;
        for row in rows {
            let accepted = AcceptedSemanticEvent {
                connector_id: ConnectorId::new(row.get::<String, _>("connector_id"))
                    .map_err(|error| StoreError::InvalidData(error.to_string()))?,
                configuration_version: nonnegative_u64(
                    row.get("configuration_version"),
                    "semantic event configuration version is malformed",
                )?,
                binding_id: row.get("binding_id"),
                provider_delivery_id: row.get("provider_delivery_id"),
                cursor: nonnegative_u64(
                    row.get("event_cursor"),
                    "semantic event cursor is malformed",
                )?,
                event_digest: row.get("event_digest"),
            };
            let _ = self.match_event_wait(&accepted).await?;
        }
        Ok(UnreservedEventDispatchRecovery { processed })
    }

    /// Lists committed semantic-event reservations that remain in the normal
    /// kernel command lifecycle. The original accepted delivery remains the
    /// source of truth; callers must resume it rather than ingest a new event.
    pub(crate) async fn recover_matched_event_waits(
        &self,
        limit: i64,
    ) -> Result<Vec<MatchedEventWait>, StoreError> {
        self.recover_matched_event_waits_scoped(None, None, limit)
            .await
    }

    #[cfg(feature = "test-support")]
    pub(crate) async fn recover_matched_event_waits_for_connector(
        &self,
        connector_id: &ConnectorId,
        configuration_version: u64,
        limit: i64,
    ) -> Result<Vec<MatchedEventWait>, StoreError> {
        self.recover_matched_event_waits_scoped(
            Some(connector_id.as_str()),
            Some(to_i64(
                configuration_version,
                "semantic event configuration version is malformed",
            )?),
            limit,
        )
        .await
    }

    async fn recover_matched_event_waits_scoped(
        &self,
        connector_id: Option<&str>,
        configuration_version: Option<i64>,
        limit: i64,
    ) -> Result<Vec<MatchedEventWait>, StoreError> {
        if limit <= 0 {
            return Ok(Vec::new());
        }
        let rows = sqlx::query(
            "SELECT waits.id AS wait_id, waits.task_id, waits.command_id, \
                    waits.expected_task_revision, waits.expected_command_revision, \
                    tasks.session_id, tasks.principal AS task_owner, commands.runtime_key, \
                    deliveries.connector_id AS matched_connector_id, \
                    deliveries.configuration_version AS matched_configuration_version, \
                    deliveries.binding_id AS matched_binding_id, \
                    deliveries.provider_delivery_id AS matched_provider_delivery_id, \
                    deliveries.event_cursor AS matched_event_cursor, \
                    deliveries.event_type AS matched_event_type, \
                    deliveries.normalized_event AS matched_event_data, \
                    deliveries.event_digest AS matched_event_digest \
             FROM durable_event_waits AS waits \
             JOIN user_tasks AS tasks ON tasks.id = waits.task_id \
             JOIN goal_states AS goals ON goals.task_id = waits.task_id \
             JOIN agent_commands AS commands \
               ON commands.task_id = waits.task_id AND commands.id = waits.command_id \
             JOIN semantic_event_dispatches AS dispatches \
               ON dispatches.matched_wait_id = waits.id AND dispatches.state = 'reserved' \
             JOIN semantic_event_deliveries AS deliveries \
               ON deliveries.connector_id = dispatches.connector_id \
              AND deliveries.configuration_version = dispatches.configuration_version \
              AND deliveries.binding_id = dispatches.binding_id \
              AND deliveries.provider_delivery_id = dispatches.provider_delivery_id \
              AND deliveries.event_cursor = dispatches.event_cursor \
              AND deliveries.outcome = 'accepted' \
             WHERE waits.state = 'matched' AND ( \
                    commands.state IN ('pending', 'claimed') \
                    OR (commands.state = 'cancelled' AND commands.completion_idempotency_key IS NULL) \
             ) AND ($2::text IS NULL OR (dispatches.connector_id = $2 \
                   AND dispatches.configuration_version = $3)) \
             ORDER BY waits.matched_at, waits.id LIMIT $1",
        )
        .bind(limit.clamp(1, 256))
        .bind(connector_id)
        .bind(configuration_version)
        .fetch_all(self.pool())
        .await?;
        rows.iter()
            .map(|row| {
                let accepted = AcceptedSemanticEvent {
                    connector_id: ConnectorId::new(row.get::<String, _>("matched_connector_id"))
                        .map_err(|error| StoreError::InvalidData(error.to_string()))?,
                    configuration_version: nonnegative_u64(
                        row.get("matched_configuration_version"),
                        "matched semantic event configuration version is malformed",
                    )?,
                    binding_id: row.get("matched_binding_id"),
                    provider_delivery_id: row.get("matched_provider_delivery_id"),
                    cursor: nonnegative_u64(
                        row.get("matched_event_cursor"),
                        "matched semantic event cursor is malformed",
                    )?,
                    event_digest: row.get("matched_event_digest"),
                };
                matched_event_wait_from_row(
                    row,
                    row.get("matched_event_type"),
                    row.get("matched_event_data"),
                    &accepted,
                )
            })
            .collect()
    }
}

async fn mark_dispatch_stale(
    tx: &mut Transaction<'_, Postgres>,
    wait: &MatchedEventWait,
    reason: &str,
) -> Result<(), StoreError> {
    if reason.is_empty()
        || reason.len() > 128
        || !reason
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte == b'_')
    {
        return Err(StoreError::InvalidData(
            "event dispatch stale reason is malformed".to_owned(),
        ));
    }
    let updated = sqlx::query(
        "UPDATE semantic_event_dispatches \
         SET state = 'stale', stale_reason = $1, stale_at = CURRENT_TIMESTAMP \
         WHERE connector_id = $2 AND configuration_version = $3 AND binding_id = $4 \
           AND provider_delivery_id = $5 AND event_cursor = $6 \
           AND matched_wait_id = $7 AND state = 'reserved'",
    )
    .bind(reason)
    .bind(wait.dispatch.connector_id.as_str())
    .bind(to_i64(
        wait.dispatch.configuration_version,
        "semantic event configuration version is malformed",
    )?)
    .bind(&wait.dispatch.binding_id)
    .bind(&wait.dispatch.provider_delivery_id)
    .bind(to_i64(
        wait.dispatch.cursor,
        "semantic event cursor is malformed",
    )?)
    .bind(wait.wait_id)
    .execute(&mut **tx)
    .await?;
    if updated.rows_affected() != 1 {
        return Err(StoreError::RevisionConflict);
    }
    Ok(())
}

fn event_wait_command_view(row: &PgRow) -> Result<AgentCommandView, StoreError> {
    let payload: Value = row.get("payload");
    let payload_digest: String = row.get("payload_digest");
    if canonical_sha256(&payload).map_err(|_| {
        StoreError::InvalidData("event-wait command payload is malformed".to_owned())
    })? != payload_digest
    {
        return Err(StoreError::InvalidData(
            "event-wait command payload digest is malformed".to_owned(),
        ));
    }
    if row.get::<String, _>("command_kind") != "wait_for_event" {
        return Err(StoreError::RevisionConflict);
    }
    let wait: WaitForEvent = serde_json::from_value(payload)
        .map_err(|_| StoreError::InvalidData("event-wait payload is malformed".to_owned()))?;
    let state = match row.get::<String, _>("state").as_str() {
        "pending" => AgentCommandState::Pending,
        "claimed" => AgentCommandState::Claimed,
        "completed" => AgentCommandState::Completed,
        "failed" => AgentCommandState::Failed,
        "cancelled" => AgentCommandState::Cancelled,
        _ => {
            return Err(StoreError::InvalidData(
                "event-wait command state is malformed".to_owned(),
            ));
        }
    };
    Ok(AgentCommandView {
        id: AgentCommandId::new(row.get("id")),
        task_id: UserTaskId::new(row.get("task_id")),
        key: RuntimeCommandKey::new(row.get::<String, _>("runtime_key"))
            .map_err(|error| StoreError::InvalidData(error.to_string()))?,
        ordinal: u16::try_from(row.get::<i32, _>("ordinal")).map_err(|_| {
            StoreError::InvalidData("event-wait command ordinal is malformed".to_owned())
        })?,
        schema_version: u16::try_from(row.get::<i32, _>("schema_version")).map_err(|_| {
            StoreError::InvalidData("event-wait command schema version is malformed".to_owned())
        })?,
        payload: KernelCommandPayload::WaitForEvent(wait),
        payload_digest,
        state,
        revision: nonnegative_u64(
            row.get("revision"),
            "event-wait command revision is malformed",
        )?,
        claimant: row.get("claimant"),
    })
}

fn event_wait_claim_digest(request: &ClaimAgentCommand) -> Result<String, StoreError> {
    canonical_sha256(&json!({
        "sessionId": &request.session_id,
        "taskId": &request.task_id,
        "commandId": &request.command_id,
        "expectedCommandRevision": request.expected_command_revision,
        "claimant": &request.claimant,
    }))
    .map_err(|error| StoreError::AgentTransitionInvalid(error.to_string()))
}

fn matched_event_wait_from_row(
    row: &PgRow,
    event_type: String,
    data: Value,
    accepted: &AcceptedSemanticEvent,
) -> Result<MatchedEventWait, StoreError> {
    Ok(MatchedEventWait {
        wait_id: row.get("wait_id"),
        dispatch: MatchedEventDispatch {
            connector_id: accepted.connector_id.clone(),
            configuration_version: accepted.configuration_version,
            binding_id: accepted.binding_id.clone(),
            provider_delivery_id: accepted.provider_delivery_id.clone(),
            cursor: accepted.cursor,
        },
        session_id: SessionId::new(row.get("session_id")),
        task_id: UserTaskId::new(row.get("task_id")),
        command_id: AgentCommandId::new(row.get("command_id")),
        expected_task_revision: nonnegative_u64(
            row.get("expected_task_revision"),
            "event-wait task revision is malformed",
        )?,
        expected_command_revision: nonnegative_u64(
            row.get("expected_command_revision"),
            "event-wait command revision is malformed",
        )?,
        task_owner: PrincipalId::new(row.get::<String, _>("task_owner"))
            .map_err(|error| StoreError::InvalidData(error.to_string()))?,
        command_key: RuntimeCommandKey::new(row.get::<String, _>("runtime_key"))
            .map_err(|error| StoreError::InvalidData(error.to_string()))?,
        event_type,
        data,
        event_id: accepted.semantic_event_id(),
    })
}

struct CurrentBinding {
    connector_id: String,
    configuration_version: u64,
    binding_id: String,
    paths: Vec<String>,
    after_cursor: u64,
}

async fn current_binding(
    tx: &mut Transaction<'_, Postgres>,
    event_type: &str,
) -> Result<CurrentBinding, StoreError> {
    let rows = sqlx::query(
        "SELECT bindings.connector_id, bindings.configuration_version, bindings.binding_id, \
                bindings.correlation_paths \
         FROM connector_event_bindings AS bindings \
         JOIN connector_configuration_versions AS versions \
           ON versions.connector_id = bindings.connector_id \
          AND versions.version = bindings.configuration_version \
         WHERE bindings.event_type = $1 \
           AND bindings.configuration_version = ( \
               SELECT MAX(current_versions.version) \
               FROM connector_configuration_versions AS current_versions \
               WHERE current_versions.connector_id = bindings.connector_id \
           ) \
         ORDER BY bindings.connector_id, bindings.binding_id \
         FOR SHARE OF bindings, versions",
    )
    .bind(event_type)
    .fetch_all(&mut **tx)
    .await?;
    let [row] = rows.as_slice() else {
        return Err(StoreError::AgentTransitionInvalid(
            "WaitForEvent must resolve to exactly one current connector binding".to_owned(),
        ));
    };
    let paths: Vec<String> =
        serde_json::from_value(row.get("correlation_paths")).map_err(|_| {
            StoreError::InvalidData("event binding correlation paths are malformed".to_owned())
        })?;
    Ok(CurrentBinding {
        connector_id: row.get("connector_id"),
        configuration_version: nonnegative_u64(
            row.get("configuration_version"),
            "event binding configuration version is malformed",
        )?,
        binding_id: row.get("binding_id"),
        paths,
        after_cursor: cursor_after_for_binding(
            tx,
            row.get("connector_id"),
            nonnegative_u64(
                row.get("configuration_version"),
                "event binding configuration version is malformed",
            )?,
            row.get("binding_id"),
        )
        .await?,
    })
}

/// Uses the same row-level cursor lock as semantic-event receipt. The durable
/// wait is not committed until this snapshot is locked, so a receipt that
/// committed first is historical and a receipt that commits second is later.
async fn cursor_after_for_binding(
    tx: &mut Transaction<'_, Postgres>,
    connector_id: String,
    configuration_version: u64,
    binding_id: String,
) -> Result<u64, StoreError> {
    let configuration_version = to_i64(
        configuration_version,
        "event binding configuration version is malformed",
    )?;
    sqlx::query(
        "INSERT INTO semantic_event_binding_cursors \
         (connector_id, configuration_version, binding_id) VALUES ($1, $2, $3) \
         ON CONFLICT (connector_id, configuration_version, binding_id) DO NOTHING",
    )
    .bind(&connector_id)
    .bind(configuration_version)
    .bind(&binding_id)
    .execute(&mut **tx)
    .await?;
    let after_cursor: i64 = sqlx::query_scalar(
        "SELECT last_cursor FROM semantic_event_binding_cursors \
         WHERE connector_id = $1 AND configuration_version = $2 AND binding_id = $3 FOR UPDATE",
    )
    .bind(connector_id)
    .bind(configuration_version)
    .bind(binding_id)
    .fetch_one(&mut **tx)
    .await?;
    nonnegative_u64(after_cursor, "event binding cursor is malformed")
}

fn normalized_scalar_tuple(value: &Value, expected_len: usize) -> Result<Value, StoreError> {
    let values = value.as_array().ok_or_else(|| {
        StoreError::AgentTransitionInvalid(
            "WaitForEvent correlation must be an ordered scalar array".to_owned(),
        )
    })?;
    if values.len() != expected_len || values.iter().any(|value| !is_scalar(value)) {
        return Err(StoreError::AgentTransitionInvalid(
            "WaitForEvent correlation must match declared ordered scalar field paths".to_owned(),
        ));
    }
    canonical_value(&Value::Array(values.clone()))
}

fn scalar_tuple_from_event(data: &Value, paths: &[String]) -> Result<Value, StoreError> {
    let mut values = Vec::with_capacity(paths.len());
    for path in paths {
        let value = data.pointer(path).ok_or_else(|| {
            StoreError::InvalidData("accepted event lacks a declared correlation field".to_owned())
        })?;
        if !is_scalar(value) {
            return Err(StoreError::InvalidData(
                "accepted event correlation field is not scalar".to_owned(),
            ));
        }
        values.push(value.clone());
    }
    canonical_value(&Value::Array(values))
}

fn canonical_value(value: &Value) -> Result<Value, StoreError> {
    serde_json::from_slice(
        &canonical_json(value).map_err(|error| StoreError::InvalidData(error.to_string()))?,
    )
    .map_err(|error| StoreError::InvalidData(error.to_string()))
}

fn is_scalar(value: &Value) -> bool {
    value.is_boolean() || value.is_number() || value.is_string()
}

fn nonnegative_u64(value: i64, message: &str) -> Result<u64, StoreError> {
    u64::try_from(value).map_err(|_| StoreError::InvalidData(message.to_owned()))
}

fn to_i64(value: u64, message: &str) -> Result<i64, StoreError> {
    i64::try_from(value).map_err(|_| StoreError::InvalidData(message.to_owned()))
}

fn invalid_data(error: impl std::fmt::Display) -> StoreError {
    StoreError::InvalidData(error.to_string())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{StoreError, normalized_scalar_tuple, scalar_tuple_from_event};

    #[test]
    fn correlation_tuples_preserve_declared_path_order_and_canonical_scalars() {
        let actual = scalar_tuple_from_event(
            &json!({"repository": "acme/widgets", "pull_request": 142}),
            &["/pull_request".to_owned(), "/repository".to_owned()],
        )
        .unwrap();

        assert_eq!(actual, json!([142, "acme/widgets"]));
        assert_eq!(normalized_scalar_tuple(&actual, 2).unwrap(), actual);
    }

    #[test]
    fn correlation_tuples_reject_wrong_shape_or_non_scalar_values() {
        for value in [
            json!({"subject": "acme/widgets#142"}),
            json!([null]),
            json!([{}]),
            json!([[]]),
        ] {
            assert!(matches!(
                normalized_scalar_tuple(&value, 1),
                Err(StoreError::AgentTransitionInvalid(_))
            ));
        }
    }
}
