use serde_json::{Value, json};
use sqlx::{Postgres, Row, Transaction, postgres::PgRow};

use crate::{
    AcceptedSemanticEvent, ClosedSchema, ConnectorEventReceipt, PrincipalId, ReceiveConnectorEvent,
    RejectedSemanticEvent, canonical_json,
};

use super::{PostgresStore, StoreError};

const EVENT_INVALID: &str = "event_invalid";

impl PostgresStore {
    /// Persists one normalized semantic event before returning an acknowledgement.
    ///
    /// Event delivery intentionally does not inspect or mutate agent task state;
    /// durable wait correlation starts in the next Slice 4 ticket.
    pub async fn receive_connector_event(
        &self,
        principal: &PrincipalId,
        request: &ReceiveConnectorEvent,
    ) -> Result<ConnectorEventReceipt, StoreError> {
        let configuration_version = i64::try_from(request.configuration_version).map_err(|_| {
            StoreError::InvalidData("connector configuration version is malformed".to_owned())
        })?;
        let request_digest = request
            .request_digest()
            .map_err(|error| StoreError::InvalidData(error.to_string()))?;
        let event_digest = request
            .event_digest()
            .map_err(|error| StoreError::InvalidData(error.to_string()))?;
        let normalized_event_bytes = request
            .normalized_event_bytes()
            .map_err(|error| StoreError::InvalidData(error.to_string()))?;

        let mut tx = self.pool().begin().await?;
        let binding = load_binding(&mut tx, request, configuration_version).await?;
        if binding.owner_principal != principal.as_str() {
            return Err(StoreError::PrincipalMismatch);
        }
        lock_delivery(&mut tx, request, configuration_version).await?;

        if let Some(row) = existing_delivery(&mut tx, request, configuration_version).await? {
            if row.get::<String, _>("request_digest") != request_digest {
                return Err(StoreError::IdempotencyConflict);
            }
            let receipt = receipt_from_row(request, &row)?;
            tx.commit().await?;
            return Ok(receipt);
        }

        let valid = request.event_type == binding.event_type
            && normalized_event_bytes <= binding.max_normalized_event_bytes
            && binding.schema.validate(&request.data).is_ok();
        let receipt = if valid {
            let cursor = next_cursor(&mut tx, request, configuration_version).await?;
            sqlx::query(
                "INSERT INTO semantic_event_deliveries \
                 (connector_id, configuration_version, binding_id, provider_delivery_id, request_digest, \
                  event_type, event_digest, outcome, event_cursor, normalized_event) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7, 'accepted', $8, $9)",
            )
            .bind(request.connector_id.as_str())
            .bind(configuration_version)
            .bind(&request.binding_id)
            .bind(&request.provider_delivery_id)
            .bind(&request_digest)
            .bind(&request.event_type)
            .bind(&event_digest)
            .bind(i64::try_from(cursor).map_err(|_| {
                StoreError::InvalidData("semantic event cursor is malformed".to_owned())
            })?)
            .bind(&request.data)
            .execute(&mut *tx)
            .await?;
            sqlx::query(
                "INSERT INTO semantic_event_dispatches \
                 (connector_id, configuration_version, binding_id, provider_delivery_id, event_cursor) \
                 VALUES ($1, $2, $3, $4, $5)",
            )
            .bind(request.connector_id.as_str())
            .bind(configuration_version)
            .bind(&request.binding_id)
            .bind(&request.provider_delivery_id)
            .bind(i64::try_from(cursor).map_err(|_| {
                StoreError::InvalidData("semantic event cursor is malformed".to_owned())
            })?)
            .execute(&mut *tx)
            .await?;
            ConnectorEventReceipt::Accepted(AcceptedSemanticEvent {
                connector_id: request.connector_id.clone(),
                configuration_version: request.configuration_version,
                binding_id: request.binding_id.clone(),
                provider_delivery_id: request.provider_delivery_id.clone(),
                cursor,
                event_digest,
            })
        } else {
            let (metadata, metadata_bytes) = bounded_rejection_metadata(
                binding.max_rejected_metadata_bytes,
                &event_digest,
                normalized_event_bytes,
            )?;
            sqlx::query(
                "INSERT INTO semantic_event_deliveries \
                 (connector_id, configuration_version, binding_id, provider_delivery_id, request_digest, \
                  event_type, event_digest, outcome, rejection_code, rejection_metadata, \
                  rejection_metadata_bytes) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7, 'rejected', $8, $9, $10)",
            )
            .bind(request.connector_id.as_str())
            .bind(configuration_version)
            .bind(&request.binding_id)
            .bind(&request.provider_delivery_id)
            .bind(&request_digest)
            .bind(&request.event_type)
            .bind(&event_digest)
            .bind(EVENT_INVALID)
            .bind(metadata)
            .bind(metadata_bytes)
            .execute(&mut *tx)
            .await?;
            ConnectorEventReceipt::Rejected(RejectedSemanticEvent {
                connector_id: request.connector_id.clone(),
                configuration_version: request.configuration_version,
                binding_id: request.binding_id.clone(),
                provider_delivery_id: request.provider_delivery_id.clone(),
                rejection_code: EVENT_INVALID,
            })
        };
        tx.commit().await?;
        Ok(receipt)
    }
}

struct BindingDefinition {
    owner_principal: String,
    event_type: String,
    schema: ClosedSchema,
    max_normalized_event_bytes: u64,
    max_rejected_metadata_bytes: u64,
}

async fn load_binding(
    tx: &mut Transaction<'_, Postgres>,
    request: &ReceiveConnectorEvent,
    configuration_version: i64,
) -> Result<BindingDefinition, StoreError> {
    let row = sqlx::query(
        "SELECT configurations.owner_principal, bindings.event_type, definitions.data_schema, \
                definitions.max_normalized_bytes, versions.limits \
         FROM connector_configurations AS configurations \
         JOIN connector_configuration_versions AS versions \
           ON versions.connector_id = configurations.connector_id \
         JOIN connector_event_bindings AS bindings \
           ON bindings.connector_id = versions.connector_id \
          AND bindings.configuration_version = versions.version \
         JOIN channel_event_definitions AS definitions \
           ON definitions.connector_id = bindings.connector_id \
          AND definitions.configuration_version = bindings.configuration_version \
          AND definitions.role_id = bindings.channel_role_id \
          AND definitions.event_type = bindings.event_type \
         WHERE bindings.connector_id = $1 \
           AND bindings.configuration_version = $2 \
           AND bindings.binding_id = $3",
    )
    .bind(request.connector_id.as_str())
    .bind(configuration_version)
    .bind(&request.binding_id)
    .fetch_optional(&mut **tx)
    .await?
    .ok_or_else(|| {
        StoreError::InvalidData("registered Channel binding was not found".to_owned())
    })?;
    let schema = ClosedSchema::from_normalized(&row.get::<Value, _>("data_schema"))
        .map_err(StoreError::InvalidData)?;
    let max_normalized_event_bytes = u64::try_from(row.get::<i64, _>("max_normalized_bytes"))
        .map_err(|_| StoreError::InvalidData("event byte limit is malformed".to_owned()))?;
    let max_rejected_metadata_bytes = row
        .get::<Value, _>("limits")
        .get("maxRejectedMetadataBytes")
        .and_then(Value::as_u64)
        .ok_or_else(|| {
            StoreError::InvalidData("rejected event metadata limit is malformed".to_owned())
        })?;
    Ok(BindingDefinition {
        owner_principal: row.get("owner_principal"),
        event_type: row.get("event_type"),
        schema,
        max_normalized_event_bytes,
        max_rejected_metadata_bytes,
    })
}

async fn lock_delivery(
    tx: &mut Transaction<'_, Postgres>,
    request: &ReceiveConnectorEvent,
    configuration_version: i64,
) -> Result<(), StoreError> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!(
            "semantic-event:{}:{configuration_version}:{}:{}",
            request.connector_id.as_str(),
            request.binding_id,
            request.provider_delivery_id
        ))
        .execute(&mut **tx)
        .await?;
    Ok(())
}

async fn existing_delivery(
    tx: &mut Transaction<'_, Postgres>,
    request: &ReceiveConnectorEvent,
    configuration_version: i64,
) -> Result<Option<PgRow>, StoreError> {
    Ok(sqlx::query(
        "SELECT request_digest, outcome, event_cursor, event_digest, rejection_code \
         FROM semantic_event_deliveries \
         WHERE connector_id = $1 AND configuration_version = $2 AND binding_id = $3 \
           AND provider_delivery_id = $4 \
         FOR UPDATE",
    )
    .bind(request.connector_id.as_str())
    .bind(configuration_version)
    .bind(&request.binding_id)
    .bind(&request.provider_delivery_id)
    .fetch_optional(&mut **tx)
    .await?)
}

async fn next_cursor(
    tx: &mut Transaction<'_, Postgres>,
    request: &ReceiveConnectorEvent,
    configuration_version: i64,
) -> Result<u64, StoreError> {
    sqlx::query(
        "INSERT INTO semantic_event_binding_cursors \
         (connector_id, configuration_version, binding_id) VALUES ($1, $2, $3) \
         ON CONFLICT (connector_id, configuration_version, binding_id) DO NOTHING",
    )
    .bind(request.connector_id.as_str())
    .bind(configuration_version)
    .bind(&request.binding_id)
    .execute(&mut **tx)
    .await?;
    let last_cursor: i64 = sqlx::query_scalar(
        "SELECT last_cursor FROM semantic_event_binding_cursors \
         WHERE connector_id = $1 AND configuration_version = $2 AND binding_id = $3 FOR UPDATE",
    )
    .bind(request.connector_id.as_str())
    .bind(configuration_version)
    .bind(&request.binding_id)
    .fetch_one(&mut **tx)
    .await?;
    let next_cursor = last_cursor
        .checked_add(1)
        .ok_or_else(|| StoreError::InvalidData("semantic event cursor overflowed".to_owned()))?;
    sqlx::query(
        "UPDATE semantic_event_binding_cursors \
         SET last_cursor = $1, updated_at = CURRENT_TIMESTAMP \
         WHERE connector_id = $2 AND configuration_version = $3 AND binding_id = $4",
    )
    .bind(next_cursor)
    .bind(request.connector_id.as_str())
    .bind(configuration_version)
    .bind(&request.binding_id)
    .execute(&mut **tx)
    .await?;
    u64::try_from(next_cursor)
        .map_err(|_| StoreError::InvalidData("semantic event cursor is malformed".to_owned()))
}

fn receipt_from_row(
    request: &ReceiveConnectorEvent,
    row: &PgRow,
) -> Result<ConnectorEventReceipt, StoreError> {
    match row.get::<String, _>("outcome").as_str() {
        "accepted" => Ok(ConnectorEventReceipt::Accepted(AcceptedSemanticEvent {
            connector_id: request.connector_id.clone(),
            configuration_version: request.configuration_version,
            binding_id: request.binding_id.clone(),
            provider_delivery_id: request.provider_delivery_id.clone(),
            cursor: u64::try_from(row.get::<i64, _>("event_cursor")).map_err(|_| {
                StoreError::InvalidData("semantic event cursor is malformed".to_owned())
            })?,
            event_digest: row.get("event_digest"),
        })),
        "rejected" if row.get::<String, _>("rejection_code") == EVENT_INVALID => {
            Ok(ConnectorEventReceipt::Rejected(RejectedSemanticEvent {
                connector_id: request.connector_id.clone(),
                configuration_version: request.configuration_version,
                binding_id: request.binding_id.clone(),
                provider_delivery_id: request.provider_delivery_id.clone(),
                rejection_code: EVENT_INVALID,
            }))
        }
        _ => Err(StoreError::InvalidData(
            "semantic event delivery record is malformed".to_owned(),
        )),
    }
}

fn bounded_rejection_metadata(
    limit: u64,
    event_digest: &str,
    normalized_event_bytes: u64,
) -> Result<(Option<Value>, i64), StoreError> {
    for metadata in [
        json!({
            "code": EVENT_INVALID,
            "eventDigest": event_digest,
            "normalizedEventBytes": normalized_event_bytes,
        }),
        json!({"code": EVENT_INVALID, "eventDigest": event_digest}),
        json!({"code": EVENT_INVALID}),
        json!({}),
    ] {
        let bytes = canonical_json(&metadata)
            .map_err(|error| StoreError::InvalidData(error.to_string()))?;
        if bytes.len() <= usize::try_from(limit).unwrap_or(usize::MAX) {
            return Ok((
                Some(metadata),
                i64::try_from(bytes.len()).map_err(|_| {
                    StoreError::InvalidData("rejection metadata is too large".to_owned())
                })?,
            ));
        }
    }
    Ok((None, 0))
}
