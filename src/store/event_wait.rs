use serde_json::Value;
use sqlx::{Postgres, Row, Transaction, postgres::PgRow};

use crate::{
    AcceptedSemanticEvent, AgentCommandId, PrincipalId, RuntimeCommandKey, SessionId, UserTaskId,
    WaitForEvent, canonical_json,
};

use super::{PostgresStore, StoreError};

use crate::event_wait::{MatchedEventWait, semantic_event_id};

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
    /// Reserves at most one active, cursor-eligible wait for an accepted
    /// semantic event. The caller must pass the reservation to the kernel for
    /// the normal command claim and revision-checked transition.
    pub(crate) async fn match_event_wait(
        &self,
        receipt: &AcceptedSemanticEvent,
    ) -> Result<Option<MatchedEventWait>, StoreError> {
        let mut tx = self.pool().begin().await?;
        let event = sqlx::query(
            "SELECT event_type, normalized_event FROM semantic_event_deliveries \
             WHERE connector_id = $1 AND configuration_version = $2 AND binding_id = $3 \
               AND provider_delivery_id = $4 AND event_cursor = $5 AND outcome = 'accepted' \
             FOR UPDATE",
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
        .await?
        .ok_or_else(|| StoreError::InvalidData("accepted semantic event is absent".to_owned()))?;
        let event_type: String = event.get("event_type");
        let data: Value = event.get("normalized_event");
        let rows = sqlx::query(
            "SELECT waits.id, waits.task_id, waits.command_id, waits.correlation_paths, \
                    waits.correlation_values, waits.expected_command_revision, \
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
            tx.commit().await?;
            return Ok(None);
        };
        let wait_id: uuid::Uuid = row.get("id");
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
        let match_record =
            matched_event_wait_from_row(&row, event_type, data, semantic_event_id(receipt))?;
        tx.commit().await?;
        Ok(Some(match_record))
    }

    /// Lists committed semantic-event reservations that remain in the normal
    /// kernel command lifecycle. The original accepted delivery remains the
    /// source of truth; callers must resume it rather than ingest a new event.
    pub(crate) async fn recover_matched_event_waits(
        &self,
        limit: i64,
    ) -> Result<Vec<MatchedEventWait>, StoreError> {
        if limit <= 0 {
            return Ok(Vec::new());
        }
        let rows = sqlx::query(
            "SELECT waits.task_id, waits.command_id, waits.expected_command_revision, \
                    tasks.session_id, tasks.principal AS task_owner, commands.runtime_key, \
                    deliveries.event_type AS matched_event_type, \
                    deliveries.normalized_event AS matched_event_data, \
                    deliveries.event_digest AS matched_event_digest \
             FROM durable_event_waits AS waits \
             JOIN user_tasks AS tasks ON tasks.id = waits.task_id \
             JOIN goal_states AS goals ON goals.task_id = waits.task_id \
             JOIN agent_commands AS commands \
               ON commands.task_id = waits.task_id AND commands.id = waits.command_id \
             JOIN semantic_event_deliveries AS deliveries \
               ON deliveries.connector_id = waits.connector_id \
              AND deliveries.configuration_version = waits.configuration_version \
              AND deliveries.binding_id = waits.binding_id \
              AND deliveries.event_cursor = waits.matched_event_cursor \
              AND deliveries.outcome = 'accepted' \
             WHERE waits.state = 'matched' \
               AND tasks.state = 'running' AND tasks.operational_status = 'waiting_for_event' \
               AND goals.phase = 'active' AND commands.state IN ('pending', 'claimed') \
             ORDER BY waits.matched_at, waits.id LIMIT $1",
        )
        .bind(limit.clamp(1, 256))
        .fetch_all(self.pool())
        .await?;
        rows.iter()
            .map(|row| {
                matched_event_wait_from_row(
                    row,
                    row.get("matched_event_type"),
                    row.get("matched_event_data"),
                    format!(
                        "semantic-event:{}",
                        row.get::<String, _>("matched_event_digest")
                    ),
                )
            })
            .collect()
    }
}

fn matched_event_wait_from_row(
    row: &PgRow,
    event_type: String,
    data: Value,
    event_id: String,
) -> Result<MatchedEventWait, StoreError> {
    Ok(MatchedEventWait {
        session_id: SessionId::new(row.get("session_id")),
        task_id: UserTaskId::new(row.get("task_id")),
        command_id: AgentCommandId::new(row.get("command_id")),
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
        event_id,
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
