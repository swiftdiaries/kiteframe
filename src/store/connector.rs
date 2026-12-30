use serde_json::{Value, json};
use sqlx::{Postgres, Row, Transaction, postgres::PgRow};

use crate::ingress::{
    ContextPluginUnavailable, ContextPluginWait, ContextRetrySchedule, ResolveContext,
    ResolvedContextArtifact,
};
use crate::{
    AgentCommandId, ClosedSchema, ConnectorRole, IngressError, PrincipalId,
    RegisterConnectorConfiguration, RegisteredConnectorConfiguration, RequestContext, UserTaskId,
    canonical_sha256,
};

use super::{PostgresStore, StoreError};

/// Pin every newly persisted context command to the one current Context
/// definition that accepts its request subject. This runs inside the same
/// task-transition transaction as command insertion, so failed selection
/// rolls the command back with its reservation.
pub(super) async fn register_context_reservations_for_transition(
    tx: &mut Transaction<'_, Postgres>,
    task_id: &UserTaskId,
    transition_id: uuid::Uuid,
    expected_task_revision: u64,
) -> Result<(), StoreError> {
    let rows = sqlx::query(
        "SELECT id, payload, payload_digest, revision FROM agent_commands \
         WHERE task_id = $1 AND transition_id = $2 AND command_kind = 'request_context' \
         ORDER BY ordinal",
    )
    .bind(task_id.as_uuid())
    .bind(transition_id)
    .fetch_all(&mut **tx)
    .await?;
    for row in rows {
        let command_id = AgentCommandId::new(row.get("id"));
        let request_payload: Value = row.get("payload");
        let request_digest: String = row.get("payload_digest");
        if canonical_digest(&request_payload)? != request_digest {
            return Err(StoreError::InvalidData(
                "context command payload digest is malformed".to_owned(),
            ));
        }
        let request: RequestContext = serde_json::from_value(request_payload).map_err(|_| {
            StoreError::InvalidData("context command payload is malformed".to_owned())
        })?;
        let command_revision =
            nonnegative_u64(row.get("revision"), "context command revision is malformed")?;
        let definition = current_context_definition(tx, task_id, &request).await?;
        sqlx::query(
            "INSERT INTO context_command_reservations \
             (id, task_id, command_id, connector_id, configuration_version, \
              configuration_digest, context_role_id, evidence_type, request_context_digest, \
              context_definition_digest, subject_schema_digest, artifact_schema_digest, \
              expected_task_revision, expected_command_revision) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14)",
        )
        .bind(uuid::Uuid::now_v7())
        .bind(task_id.as_uuid())
        .bind(command_id.as_uuid())
        .bind(&definition.connector_id)
        .bind(to_i64(
            definition.configuration_version,
            "context configuration version is malformed",
        )?)
        .bind(&definition.configuration_digest)
        .bind(&definition.context_role_id)
        .bind(&request.evidence_type)
        .bind(request_digest)
        .bind(&definition.definition_digest)
        .bind(&definition.subject_schema_digest)
        .bind(&definition.artifact_schema_digest)
        .bind(to_i64(
            expected_task_revision,
            "context reservation task revision is malformed",
        )?)
        .bind(to_i64(
            command_revision,
            "context reservation command revision is malformed",
        )?)
        .execute(&mut **tx)
        .await?;
    }
    Ok(())
}

impl PostgresStore {
    pub async fn register_connector_configuration(
        &self,
        principal: &PrincipalId,
        request: &RegisterConnectorConfiguration,
    ) -> Result<RegisteredConnectorConfiguration, StoreError> {
        let request_digest = request_digest(request)?;
        let configuration_digest = configuration_digest(request)?;
        let configuration = json_value(&request.configuration)?;
        let limits = json_value(&request.configuration.limits)?;
        let mut tx = self.pool().begin().await?;
        lock_connector(&mut tx, request.connector_id.as_str()).await?;

        sqlx::query(
            "INSERT INTO connector_configurations (connector_id, owner_principal) \
             VALUES ($1, $2) ON CONFLICT (connector_id) DO NOTHING",
        )
        .bind(request.connector_id.as_str())
        .bind(principal.as_str())
        .execute(&mut *tx)
        .await?;
        let owner: String = sqlx::query_scalar(
            "SELECT owner_principal FROM connector_configurations \
             WHERE connector_id = $1 FOR UPDATE",
        )
        .bind(request.connector_id.as_str())
        .fetch_one(&mut *tx)
        .await?;
        if owner != principal.as_str() {
            return Err(StoreError::PrincipalMismatch);
        }

        if let Some(row) = sqlx::query(
            "SELECT connector_id, version, request_digest, configuration_digest \
             FROM connector_configuration_versions \
             WHERE connector_id = $1 AND idempotency_key = $2 FOR UPDATE",
        )
        .bind(request.connector_id.as_str())
        .bind(request.idempotency_key.as_str())
        .fetch_optional(&mut *tx)
        .await?
        {
            if row.get::<String, _>("request_digest") != request_digest {
                return Err(StoreError::IdempotencyConflict);
            }
            let registration = registered_from_row(&row)?;
            tx.commit().await?;
            return Ok(registration);
        }

        let previous: Option<i64> = sqlx::query_scalar(
            "SELECT version FROM connector_configuration_versions \
             WHERE connector_id = $1 ORDER BY version DESC LIMIT 1 FOR UPDATE",
        )
        .bind(request.connector_id.as_str())
        .fetch_optional(&mut *tx)
        .await?;
        let version = previous.unwrap_or(0).checked_add(1).ok_or_else(|| {
            StoreError::InvalidData("connector configuration version overflowed".to_owned())
        })?;
        sqlx::query(
            "INSERT INTO connector_configuration_versions \
             (connector_id, version, schema_version, idempotency_key, request_digest, \
              configuration_digest, limits, configuration) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
        )
        .bind(request.connector_id.as_str())
        .bind(version)
        .bind(i64::from(request.configuration.schema_version))
        .bind(request.idempotency_key.as_str())
        .bind(&request_digest)
        .bind(&configuration_digest)
        .bind(limits)
        .bind(configuration)
        .execute(&mut *tx)
        .await?;

        for role in &request.configuration.roles {
            insert_role(&mut tx, request, version, role).await?;
        }
        for binding in &request.configuration.bindings {
            let binding_digest = canonical_digest(binding)?;
            sqlx::query(
                "INSERT INTO connector_event_bindings \
                 (connector_id, configuration_version, binding_id, channel_role_id, event_type, \
                  correlation_paths, task_start, binding_digest) \
                 VALUES ($1, $2, $3, $4, $5, $6, 'disabled', $7)",
            )
            .bind(request.connector_id.as_str())
            .bind(version)
            .bind(&binding.binding_id)
            .bind(&binding.channel_role_id)
            .bind(&binding.event_type)
            .bind(json_value(&binding.correlation_paths)?)
            .bind(binding_digest)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(RegisteredConnectorConfiguration {
            connector_id: request.connector_id.clone(),
            version: u64::try_from(version).map_err(|_| {
                StoreError::InvalidData("connector configuration version is malformed".to_owned())
            })?,
            configuration_digest,
        })
    }

    /// Persist a connector-owned context artifact receipt without interpreting
    /// it as a task transition. Ticket 7 owns materialization and delivery.
    pub async fn resolve_context(
        &self,
        principal: &PrincipalId,
        request: &ResolveContext,
    ) -> Result<ResolvedContextArtifact, StoreError> {
        request.validate().map_err(ingress_store_error)?;
        let request_digest = request.request_digest().map_err(ingress_store_error)?;
        let artifact_digest = request.artifact.digest().map_err(ingress_store_error)?;
        let metadata_digest = canonical_digest(&request.artifact.metadata)?;
        let artifact_metadata_bytes = request
            .artifact
            .metadata_bytes()
            .map_err(ingress_store_error)?;

        let mut tx = self.pool().begin().await?;
        let reservation =
            load_context_command_reservation(&mut tx, &request.task_id, &request.command_id)
                .await?;
        ensure_resolve_receipt_matches_reservation(&reservation, request)?;
        // Connector authentication is receipt-scoped and must also run for an
        // exact replay; it does not acquire task/session locks.
        let limits = load_context_limits(
            &mut tx,
            principal,
            &reservation.connector_id,
            reservation.configuration_version,
        )
        .await?;
        if let Some(row) = sqlx::query(
            "SELECT id, connector_id, configuration_version, context_role_id, task_id, command_id, \
                    resolution_request_digest, artifact_digest \
             FROM context_artifacts WHERE task_id = $1 AND command_id = $2 FOR UPDATE",
        )
        .bind(request.task_id.as_uuid())
        .bind(request.command_id.as_uuid())
        .fetch_optional(&mut *tx)
        .await?
        {
            if row.get::<String, _>("resolution_request_digest") != request_digest {
                return Err(StoreError::IdempotencyConflict);
            }
            let artifact = resolved_artifact_from_row(&row, &request_digest)?;
            tx.commit().await?;
            return Ok(artifact);
        }
        // New receipts read the immutable command payload only to validate the
        // pinned definition. They deliberately do not lock the task/session or
        // require a still-pending command: kernel fencing belongs to the
        // durable result dispatcher after this receipt commits.
        let command =
            load_context_command_for_receipt(&mut tx, &request.task_id, &request.command_id)
                .await?;
        if command.session_id != request.session_id {
            return Err(StoreError::RevisionConflict);
        }
        // A close that commits after this read leaves a receipt that the
        // dispatcher audits late.
        if command.session_state != "active" {
            return Err(StoreError::SessionClosed);
        }
        ensure_command_matches_reservation(
            &reservation,
            &command.request,
            &command.request_digest,
        )?;
        if request_context_bytes(&command.request)? > limits.max_context_request_bytes {
            return Err(StoreError::AgentTransitionInvalid(
                "context request exceeds the registered connector limit".to_owned(),
            ));
        }
        if artifact_metadata_bytes > limits.max_artifact_metadata_bytes {
            return Err(StoreError::AgentTransitionInvalid(
                "artifact metadata exceeds the registered connector limit".to_owned(),
            ));
        }
        let definition = load_context_definition(
            &mut tx,
            &reservation.connector_id,
            reservation.configuration_version,
            &reservation.context_role_id,
            &command.request.evidence_type,
        )
        .await?;
        ensure_definition_matches_reservation(&reservation, &definition)?;
        definition
            .subject_schema
            .validate(&command.request.subject)
            .map_err(|error| StoreError::AgentTransitionInvalid(error.to_string()))?;
        definition
            .artifact_schema
            .validate(&request.artifact.metadata)
            .map_err(|error| StoreError::AgentTransitionInvalid(error.to_string()))?;

        let artifact_id = uuid::Uuid::now_v7();
        let artifact_schema = definition.artifact_schema.normalized_json();
        let artifact_schema_digest = canonical_digest(&artifact_schema)?;
        sqlx::query(
            "INSERT INTO context_artifacts \
             (id, task_id, command_id, connector_id, configuration_version, context_role_id, \
              evidence_type, context_definition_digest, request_context_digest, \
              resolution_request_digest, artifact_digest, owner_principal, classification, \
              artifact_schema, artifact_schema_digest, metadata, metadata_digest, expires_at, \
              source_digest, derived_digest, complete_digest, storage_reference) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, \
                     $17, $18::timestamptz, $19, $20, $21, $22)",
        )
        .bind(artifact_id)
        .bind(request.task_id.as_uuid())
        .bind(request.command_id.as_uuid())
        .bind(request.connector_id.as_str())
        .bind(i64::try_from(request.configuration_version).map_err(|_| {
            StoreError::InvalidData("connector configuration version is malformed".to_owned())
        })?)
        .bind(&request.context_role_id)
        .bind(&command.request.evidence_type)
        .bind(&definition.definition_digest)
        .bind(&command.request_digest)
        .bind(&request_digest)
        .bind(&artifact_digest)
        .bind(&command.owner_principal)
        .bind(&request.artifact.classification)
        .bind(&artifact_schema)
        .bind(&artifact_schema_digest)
        .bind(&request.artifact.metadata)
        .bind(&metadata_digest)
        .bind(&request.artifact.expires_at)
        .bind(&request.artifact.source_digest)
        .bind(&request.artifact.derived_digest)
        .bind(&request.artifact.complete_digest)
        .bind(request.artifact.storage_reference.as_str())
        .execute(&mut *tx)
        .await?;
        super::context_result::reserve_context_result_dispatch(
            &mut tx,
            reservation.id,
            artifact_id,
            request.task_id.clone(),
            request.command_id.clone(),
            reservation.expected_task_revision,
            reservation.expected_command_revision,
        )
        .await?;
        tx.commit().await?;
        Ok(ResolvedContextArtifact {
            artifact_id,
            connector_id: request.connector_id.clone(),
            configuration_version: request.configuration_version,
            context_role_id: request.context_role_id.clone(),
            task_id: request.task_id.clone(),
            command_id: request.command_id.clone(),
            request_digest,
            artifact_digest,
        })
    }

    /// Record a bounded, connector-authenticated retry receipt without failing,
    /// blocking, or advancing the associated task.
    pub async fn record_context_plugin_unavailable(
        &self,
        principal: &PrincipalId,
        request: &ContextPluginUnavailable,
    ) -> Result<ContextPluginWait, StoreError> {
        request.validate().map_err(ingress_store_error)?;
        let request_digest = request.request_digest().map_err(ingress_store_error)?;
        let mut tx = self.pool().begin().await?;
        let reservation =
            load_context_command_reservation(&mut tx, &request.task_id, &request.command_id)
                .await?;
        ensure_unavailable_receipt_matches_reservation(&reservation, request)?;
        let command = load_pending_context_command(
            &mut tx,
            &request.session_id,
            &request.task_id,
            &request.command_id,
            request.expected_command_revision,
        )
        .await?;
        ensure_command_matches_reservation(
            &reservation,
            &command.request,
            &command.request_digest,
        )?;
        let limits = load_context_limits(
            &mut tx,
            principal,
            &reservation.connector_id,
            reservation.configuration_version,
        )
        .await?;
        if sqlx::query(
            "SELECT id FROM context_artifacts WHERE task_id = $1 AND command_id = $2 FOR UPDATE",
        )
        .bind(request.task_id.as_uuid())
        .bind(request.command_id.as_uuid())
        .fetch_optional(&mut *tx)
        .await?
        .is_some()
        {
            return Err(StoreError::IdempotencyConflict);
        }
        if request_context_bytes(&command.request)? > limits.max_context_request_bytes {
            return Err(StoreError::AgentTransitionInvalid(
                "context request exceeds the registered connector limit".to_owned(),
            ));
        }
        let definition = load_context_definition(
            &mut tx,
            &reservation.connector_id,
            reservation.configuration_version,
            &reservation.context_role_id,
            &command.request.evidence_type,
        )
        .await?;
        ensure_definition_matches_reservation(&reservation, &definition)?;
        definition
            .subject_schema
            .validate(&command.request.subject)
            .map_err(|error| StoreError::AgentTransitionInvalid(error.to_string()))?;

        let rows = sqlx::query(
            "SELECT id, resolution_request_digest, attempt, retry_after_seconds \
             FROM context_plugin_waits WHERE task_id = $1 AND command_id = $2 \
             ORDER BY attempt DESC FOR UPDATE",
        )
        .bind(request.task_id.as_uuid())
        .bind(request.command_id.as_uuid())
        .fetch_all(&mut *tx)
        .await?;
        if let Some(row) = rows
            .iter()
            .find(|row| row.get::<String, _>("resolution_request_digest") == request_digest)
        {
            let receipt = context_plugin_wait_from_row(row, request, &request_digest)?;
            tx.commit().await?;
            return Ok(receipt);
        }
        let attempt = rows
            .first()
            .map(|row| nonnegative_u64(row.get("attempt"), "context retry attempt is malformed"))
            .transpose()?
            .unwrap_or(0)
            .checked_add(1)
            .ok_or_else(|| {
                StoreError::InvalidData("context retry attempt overflowed".to_owned())
            })?;
        if attempt > 3 {
            return Err(StoreError::AgentTransitionInvalid(
                "context plugin retry limit is exhausted".to_owned(),
            ));
        }
        let schedule = ContextRetrySchedule::for_command(
            &request.command_id,
            u8::try_from(attempt).map_err(|_| {
                StoreError::InvalidData("context retry attempt is malformed".to_owned())
            })?,
        )
        .map_err(ingress_store_error)?;
        let wait_id = uuid::Uuid::now_v7();
        sqlx::query(
            "INSERT INTO context_plugin_waits \
             (id, task_id, command_id, connector_id, configuration_version, context_role_id, \
              evidence_type, resolution_request_digest, attempt, retry_after_seconds, state) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, 'waiting_for_plugin')",
        )
        .bind(wait_id)
        .bind(request.task_id.as_uuid())
        .bind(request.command_id.as_uuid())
        .bind(request.connector_id.as_str())
        .bind(i64::try_from(request.configuration_version).map_err(|_| {
            StoreError::InvalidData("connector configuration version is malformed".to_owned())
        })?)
        .bind(&request.context_role_id)
        .bind(&command.request.evidence_type)
        .bind(&request_digest)
        .bind(i64::try_from(attempt).map_err(|_| {
            StoreError::InvalidData("context retry attempt is malformed".to_owned())
        })?)
        .bind(
            i32::try_from(schedule.retry_after_seconds).map_err(|_| {
                StoreError::InvalidData("context retry delay is malformed".to_owned())
            })?,
        )
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(ContextPluginWait {
            wait_id,
            connector_id: request.connector_id.clone(),
            configuration_version: request.configuration_version,
            context_role_id: request.context_role_id.clone(),
            task_id: request.task_id.clone(),
            command_id: request.command_id.clone(),
            request_digest,
            attempt: schedule.attempt,
            retry_after_seconds: schedule.retry_after_seconds,
        })
    }
}

pub(super) struct ContextLimits {
    max_context_request_bytes: u64,
    pub(super) max_artifact_metadata_bytes: u64,
}

struct ContextReceiptCommand {
    request: RequestContext,
    request_digest: String,
    owner_principal: String,
    session_id: crate::SessionId,
    session_state: String,
}

pub(super) struct ContextDefinitionRecord {
    definition_digest: String,
    subject_schema: ClosedSchema,
    pub(super) artifact_schema: ClosedSchema,
}

struct ContextCommandReservation {
    id: uuid::Uuid,
    connector_id: crate::ConnectorId,
    configuration_version: u64,
    context_role_id: String,
    evidence_type: String,
    request_context_digest: String,
    context_definition_digest: String,
    subject_schema_digest: String,
    artifact_schema_digest: String,
    expected_task_revision: u64,
    expected_command_revision: u64,
}

/// A reservation pinned to a connector that the task owner does not own reads
/// as absent.
async fn load_context_command_reservation(
    tx: &mut Transaction<'_, Postgres>,
    task_id: &UserTaskId,
    command_id: &AgentCommandId,
) -> Result<ContextCommandReservation, StoreError> {
    let row = sqlx::query(
        "SELECT r.id, r.connector_id, r.configuration_version, r.context_role_id, \
                r.evidence_type, r.request_context_digest, r.context_definition_digest, \
                r.subject_schema_digest, r.artifact_schema_digest, r.expected_task_revision, \
                r.expected_command_revision \
         FROM context_command_reservations r \
         JOIN connector_configurations c ON c.connector_id = r.connector_id \
         JOIN user_tasks t ON t.id = r.task_id AND t.principal = c.owner_principal \
         WHERE r.task_id = $1 AND r.command_id = $2 FOR KEY SHARE OF r",
    )
    .bind(task_id.as_uuid())
    .bind(command_id.as_uuid())
    .fetch_optional(&mut **tx)
    .await?
    .ok_or_else(|| {
        StoreError::AgentTransitionInvalid("context command reservation is absent".to_owned())
    })?;
    Ok(ContextCommandReservation {
        id: row.get("id"),
        connector_id: crate::ConnectorId::new(row.get::<String, _>("connector_id"))
            .map_err(ingress_store_error)?,
        configuration_version: nonnegative_u64(
            row.get("configuration_version"),
            "context reservation configuration version is malformed",
        )?,
        context_role_id: row.get("context_role_id"),
        evidence_type: row.get("evidence_type"),
        request_context_digest: row.get("request_context_digest"),
        context_definition_digest: row.get("context_definition_digest"),
        subject_schema_digest: row.get("subject_schema_digest"),
        artifact_schema_digest: row.get("artifact_schema_digest"),
        expected_task_revision: nonnegative_u64(
            row.get("expected_task_revision"),
            "context reservation task revision is malformed",
        )?,
        expected_command_revision: nonnegative_u64(
            row.get("expected_command_revision"),
            "context reservation command revision is malformed",
        )?,
    })
}

fn reservation_mismatch() -> StoreError {
    StoreError::AgentTransitionInvalid(
        "context receipt does not match the pinned reservation".to_owned(),
    )
}

fn ensure_resolve_receipt_matches_reservation(
    reservation: &ContextCommandReservation,
    request: &ResolveContext,
) -> Result<(), StoreError> {
    if request.connector_id != reservation.connector_id
        || request.configuration_version != reservation.configuration_version
        || request.context_role_id != reservation.context_role_id
        || request.expected_command_revision != reservation.expected_command_revision
    {
        return Err(reservation_mismatch());
    }
    Ok(())
}

fn ensure_unavailable_receipt_matches_reservation(
    reservation: &ContextCommandReservation,
    request: &ContextPluginUnavailable,
) -> Result<(), StoreError> {
    if request.connector_id != reservation.connector_id
        || request.configuration_version != reservation.configuration_version
        || request.context_role_id != reservation.context_role_id
        || request.expected_command_revision != reservation.expected_command_revision
    {
        return Err(reservation_mismatch());
    }
    Ok(())
}

fn ensure_command_matches_reservation(
    reservation: &ContextCommandReservation,
    request: &RequestContext,
    request_digest: &str,
) -> Result<(), StoreError> {
    if request.evidence_type != reservation.evidence_type
        || request_digest != reservation.request_context_digest
    {
        return Err(StoreError::InvalidData(
            "context command does not match the pinned reservation".to_owned(),
        ));
    }
    Ok(())
}

fn ensure_definition_matches_reservation(
    reservation: &ContextCommandReservation,
    definition: &ContextDefinitionRecord,
) -> Result<(), StoreError> {
    let subject_schema_digest = canonical_digest(&definition.subject_schema.normalized_json())?;
    let artifact_schema_digest = canonical_digest(&definition.artifact_schema.normalized_json())?;
    if definition.definition_digest != reservation.context_definition_digest
        || subject_schema_digest != reservation.subject_schema_digest
        || artifact_schema_digest != reservation.artifact_schema_digest
    {
        return Err(StoreError::InvalidData(
            "context definition does not match the pinned reservation".to_owned(),
        ));
    }
    Ok(())
}

pub(super) struct CurrentContextDefinition {
    pub(super) connector_id: String,
    pub(super) configuration_version: u64,
    configuration_digest: String,
    pub(super) context_role_id: String,
    definition_digest: String,
    subject_schema_digest: String,
    artifact_schema_digest: String,
}

async fn current_context_definition(
    tx: &mut Transaction<'_, Postgres>,
    task_id: &UserTaskId,
    request: &RequestContext,
) -> Result<CurrentContextDefinition, StoreError> {
    let owner: Option<String> =
        sqlx::query_scalar("SELECT principal FROM user_tasks WHERE id = $1")
            .bind(task_id.as_uuid())
            .fetch_optional(&mut **tx)
            .await?;
    let mut matches = match owner {
        Some(owner) => {
            current_context_routes(tx, &owner, &request.evidence_type, &request.subject).await?
        }
        None => Vec::new(),
    };
    if matches.len() != 1 {
        return Err(StoreError::AgentTransitionInvalid(
            "RequestContext must resolve to exactly one current applicable Context definition"
                .to_owned(),
        ));
    }
    Ok(matches.remove(0))
}

/// Every current context definition of `evidence_type` that `owner` registered and whose
/// subject schema accepts `subject`. Exactly one is a route; none or several are not.
pub(super) async fn current_context_routes(
    tx: &mut Transaction<'_, Postgres>,
    owner: &str,
    evidence_type: &str,
    subject: &Value,
) -> Result<Vec<CurrentContextDefinition>, StoreError> {
    let rows = sqlx::query(
        "SELECT definitions.connector_id, definitions.configuration_version, definitions.role_id, \
                versions.configuration_digest, definitions.definition_digest, \
                definitions.subject_schema, definitions.artifact_schema \
         FROM context_definitions AS definitions \
         JOIN connector_configuration_versions AS versions \
           ON versions.connector_id = definitions.connector_id \
          AND versions.version = definitions.configuration_version \
         JOIN connector_configurations AS configurations \
           ON configurations.connector_id = definitions.connector_id \
         WHERE definitions.evidence_type = $1 AND configurations.owner_principal = $2 \
           AND definitions.configuration_version = ( \
               SELECT MAX(current_versions.version) \
               FROM connector_configuration_versions AS current_versions \
               WHERE current_versions.connector_id = definitions.connector_id \
           ) \
         ORDER BY definitions.connector_id, definitions.role_id",
    )
    .bind(evidence_type)
    .bind(owner)
    .fetch_all(&mut **tx)
    .await?;
    let mut matches = Vec::new();
    for row in rows {
        let subject_schema: Value = row.get("subject_schema");
        let artifact_schema: Value = row.get("artifact_schema");
        let subject_schema_parsed =
            ClosedSchema::from_normalized(&subject_schema).map_err(StoreError::InvalidData)?;
        ClosedSchema::from_normalized(&artifact_schema).map_err(StoreError::InvalidData)?;
        if subject_schema_parsed.validate(subject).is_ok() {
            matches.push(CurrentContextDefinition {
                connector_id: row.get("connector_id"),
                configuration_version: nonnegative_u64(
                    row.get("configuration_version"),
                    "context configuration version is malformed",
                )?,
                configuration_digest: row.get("configuration_digest"),
                context_role_id: row.get("role_id"),
                definition_digest: row.get("definition_digest"),
                subject_schema_digest: canonical_digest(&subject_schema)?,
                artifact_schema_digest: canonical_digest(&artifact_schema)?,
            });
        }
    }
    Ok(matches)
}

pub(super) async fn load_context_limits(
    tx: &mut Transaction<'_, Postgres>,
    principal: &PrincipalId,
    connector_id: &crate::ConnectorId,
    configuration_version: u64,
) -> Result<ContextLimits, StoreError> {
    let row = sqlx::query(
        "SELECT c.owner_principal, \
                (v.limits->>'maxContextRequestBytes')::bigint AS max_context_request_bytes, \
                (v.limits->>'maxArtifactMetadataBytes')::bigint AS max_artifact_metadata_bytes \
         FROM connector_configurations c \
         JOIN connector_configuration_versions v ON v.connector_id = c.connector_id \
         WHERE c.connector_id = $1 AND v.version = $2 \
         FOR KEY SHARE OF c, v",
    )
    .bind(connector_id.as_str())
    .bind(i64::try_from(configuration_version).map_err(|_| {
        StoreError::InvalidData("connector configuration version is malformed".to_owned())
    })?)
    .fetch_optional(&mut **tx)
    .await?
    .ok_or_else(|| {
        StoreError::AgentTransitionInvalid("connector configuration is not registered".to_owned())
    })?;
    if row.get::<String, _>("owner_principal") != principal.as_str() {
        return Err(StoreError::PrincipalMismatch);
    }
    Ok(ContextLimits {
        max_context_request_bytes: nonnegative_u64(
            row.get("max_context_request_bytes"),
            "connector context-request limit is malformed",
        )?,
        max_artifact_metadata_bytes: nonnegative_u64(
            row.get("max_artifact_metadata_bytes"),
            "connector artifact-metadata limit is malformed",
        )?,
    })
}

async fn load_pending_context_command(
    tx: &mut Transaction<'_, Postgres>,
    session_id: &crate::SessionId,
    task_id: &crate::UserTaskId,
    command_id: &crate::AgentCommandId,
    expected_command_revision: u64,
) -> Result<PendingContextCommand, StoreError> {
    let row = sqlx::query(
        "SELECT c.command_kind, c.payload, c.payload_digest, c.state, c.revision, \
                s.state AS session_state \
         FROM agent_commands c \
         JOIN user_tasks t ON t.id = c.task_id \
         JOIN sessions s ON s.id = t.session_id \
         WHERE c.task_id = $1 AND t.session_id = $2 AND c.id = $3 \
         FOR UPDATE OF c, t, s",
    )
    .bind(task_id.as_uuid())
    .bind(session_id.as_uuid())
    .bind(command_id.as_uuid())
    .fetch_optional(&mut **tx)
    .await?
    .ok_or(StoreError::RevisionConflict)?;
    if row.get::<String, _>("session_state") != "active" {
        return Err(StoreError::SessionClosed);
    }
    if row.get::<String, _>("command_kind") != "request_context"
        || row.get::<String, _>("state") != "pending"
        || nonnegative_u64(row.get("revision"), "context command revision is malformed")?
            != expected_command_revision
    {
        return Err(StoreError::RevisionConflict);
    }
    let payload: Value = row.get("payload");
    let request_digest: String = row.get("payload_digest");
    if canonical_digest(&payload)? != request_digest {
        return Err(StoreError::InvalidData(
            "context command payload digest is malformed".to_owned(),
        ));
    }
    let request = serde_json::from_value(payload)
        .map_err(|_| StoreError::InvalidData("context command payload is malformed".to_owned()))?;
    Ok(PendingContextCommand {
        request,
        request_digest,
    })
}

struct PendingContextCommand {
    request: RequestContext,
    request_digest: String,
}

async fn load_context_command_for_receipt(
    tx: &mut Transaction<'_, Postgres>,
    task_id: &crate::UserTaskId,
    command_id: &crate::AgentCommandId,
) -> Result<ContextReceiptCommand, StoreError> {
    let row = sqlx::query(
        "SELECT c.command_kind, c.payload, c.payload_digest, t.principal AS owner_principal, \
                t.session_id, s.state AS session_state \
         FROM agent_commands c \
         JOIN user_tasks t ON t.id = c.task_id \
         JOIN sessions s ON s.id = t.session_id \
         WHERE c.task_id = $1 AND c.id = $2",
    )
    .bind(task_id.as_uuid())
    .bind(command_id.as_uuid())
    .fetch_optional(&mut **tx)
    .await?
    .ok_or(StoreError::RevisionConflict)?;
    if row.get::<String, _>("command_kind") != "request_context" {
        return Err(StoreError::RevisionConflict);
    }
    let payload: Value = row.get("payload");
    let request_digest: String = row.get("payload_digest");
    if canonical_digest(&payload)? != request_digest {
        return Err(StoreError::InvalidData(
            "context command payload digest is malformed".to_owned(),
        ));
    }
    Ok(ContextReceiptCommand {
        request: serde_json::from_value(payload).map_err(|_| {
            StoreError::InvalidData("context command payload is malformed".to_owned())
        })?,
        request_digest,
        owner_principal: row.get("owner_principal"),
        session_id: crate::SessionId::new(row.get("session_id")),
        session_state: row.get("session_state"),
    })
}

pub(super) async fn load_context_definition(
    tx: &mut Transaction<'_, Postgres>,
    connector_id: &crate::ConnectorId,
    configuration_version: u64,
    context_role_id: &str,
    evidence_type: &str,
) -> Result<ContextDefinitionRecord, StoreError> {
    let row = sqlx::query(
        "SELECT definition_digest, subject_schema, artifact_schema \
         FROM context_definitions \
         WHERE connector_id = $1 AND configuration_version = $2 \
           AND role_id = $3 AND evidence_type = $4",
    )
    .bind(connector_id.as_str())
    .bind(i64::try_from(configuration_version).map_err(|_| {
        StoreError::InvalidData("connector configuration version is malformed".to_owned())
    })?)
    .bind(context_role_id)
    .bind(evidence_type)
    .fetch_optional(&mut **tx)
    .await?
    .ok_or_else(|| {
        StoreError::AgentTransitionInvalid(
            "Context role does not define the requested evidence type".to_owned(),
        )
    })?;
    let subject_schema: Value = row.get("subject_schema");
    let artifact_schema: Value = row.get("artifact_schema");
    Ok(ContextDefinitionRecord {
        definition_digest: row.get("definition_digest"),
        subject_schema: ClosedSchema::from_normalized(&subject_schema)
            .map_err(StoreError::InvalidData)?,
        artifact_schema: ClosedSchema::from_normalized(&artifact_schema)
            .map_err(StoreError::InvalidData)?,
    })
}

fn request_context_bytes(request: &RequestContext) -> Result<u64, StoreError> {
    u64::try_from(
        crate::canonical_json(request)
            .map_err(|error| StoreError::InvalidData(error.to_string()))?
            .len(),
    )
    .map_err(|_| StoreError::InvalidData("context request is too large".to_owned()))
}

fn nonnegative_u64(value: i64, message: &str) -> Result<u64, StoreError> {
    u64::try_from(value).map_err(|_| StoreError::InvalidData(message.to_owned()))
}

fn to_i64(value: u64, message: &str) -> Result<i64, StoreError> {
    i64::try_from(value).map_err(|_| StoreError::InvalidData(message.to_owned()))
}

fn resolved_artifact_from_row(
    row: &PgRow,
    request_digest: &str,
) -> Result<ResolvedContextArtifact, StoreError> {
    Ok(ResolvedContextArtifact {
        artifact_id: row.get("id"),
        connector_id: crate::ConnectorId::new(row.get::<String, _>("connector_id"))
            .map_err(ingress_store_error)?,
        configuration_version: nonnegative_u64(
            row.get("configuration_version"),
            "connector configuration version is malformed",
        )?,
        context_role_id: row.get("context_role_id"),
        task_id: crate::UserTaskId::new(row.get("task_id")),
        command_id: crate::AgentCommandId::new(row.get("command_id")),
        request_digest: request_digest.to_owned(),
        artifact_digest: row.get("artifact_digest"),
    })
}

fn context_plugin_wait_from_row(
    row: &PgRow,
    request: &ContextPluginUnavailable,
    request_digest: &str,
) -> Result<ContextPluginWait, StoreError> {
    Ok(ContextPluginWait {
        wait_id: row.get("id"),
        connector_id: request.connector_id.clone(),
        configuration_version: request.configuration_version,
        context_role_id: request.context_role_id.clone(),
        task_id: request.task_id.clone(),
        command_id: request.command_id.clone(),
        request_digest: request_digest.to_owned(),
        attempt: u8::try_from(nonnegative_u64(
            row.get("attempt"),
            "context retry attempt is malformed",
        )?)
        .map_err(|_| StoreError::InvalidData("context retry attempt is malformed".to_owned()))?,
        retry_after_seconds: u32::try_from(row.get::<i32, _>("retry_after_seconds"))
            .map_err(|_| StoreError::InvalidData("context retry delay is malformed".to_owned()))?,
    })
}

async fn lock_connector(
    tx: &mut Transaction<'_, Postgres>,
    connector_id: &str,
) -> Result<(), StoreError> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("connector:{connector_id}"))
        .execute(&mut **tx)
        .await?;
    Ok(())
}

async fn insert_role(
    tx: &mut Transaction<'_, Postgres>,
    request: &RegisterConnectorConfiguration,
    version: i64,
    role: &ConnectorRole,
) -> Result<(), StoreError> {
    let (role_id, role_kind) = match role {
        ConnectorRole::Channel(channel) => (&channel.role_id, "channel"),
        ConnectorRole::Context(context) => (&context.role_id, "context"),
    };
    sqlx::query(
        "INSERT INTO connector_role_versions \
         (connector_id, configuration_version, role_id, role_kind, role_digest, definition) \
         VALUES ($1, $2, $3, $4, $5, $6)",
    )
    .bind(request.connector_id.as_str())
    .bind(version)
    .bind(role_id)
    .bind(role_kind)
    .bind(canonical_digest(role)?)
    .bind(json_value(role)?)
    .execute(&mut **tx)
    .await?;

    match role {
        ConnectorRole::Channel(channel) => {
            for definition in &channel.event_definitions {
                let normalized_schema = definition.data_schema.normalized_json();
                sqlx::query(
                    "INSERT INTO channel_event_definitions \
                     (connector_id, configuration_version, role_id, event_type, data_schema, \
                      schema_digest, max_normalized_bytes) \
                     VALUES ($1, $2, $3, $4, $5, $6, $7)",
                )
                .bind(request.connector_id.as_str())
                .bind(version)
                .bind(&channel.role_id)
                .bind(&definition.event_type)
                .bind(&normalized_schema)
                .bind(canonical_digest(&normalized_schema)?)
                .bind(i64::try_from(definition.max_normalized_bytes).map_err(|_| {
                    StoreError::InvalidData("event byte limit is malformed".to_owned())
                })?)
                .execute(&mut **tx)
                .await?;
            }
        }
        ConnectorRole::Context(context) => {
            for definition in &context.context_definitions {
                let subject_schema = definition.subject_schema.normalized_json();
                let artifact_schema = definition.artifact_schema.normalized_json();
                sqlx::query(
                    "INSERT INTO context_definitions \
                     (connector_id, configuration_version, role_id, evidence_type, subject_schema, \
                      artifact_schema, definition_digest) \
                     VALUES ($1, $2, $3, $4, $5, $6, $7)",
                )
                .bind(request.connector_id.as_str())
                .bind(version)
                .bind(&context.role_id)
                .bind(&definition.evidence_type)
                .bind(&subject_schema)
                .bind(&artifact_schema)
                .bind(canonical_digest(&json!({
                    "evidenceType": definition.evidence_type,
                    "subjectSchema": subject_schema,
                    "artifactSchema": artifact_schema,
                }))?)
                .execute(&mut **tx)
                .await?;
            }
        }
    }
    Ok(())
}

fn registered_from_row(row: &PgRow) -> Result<RegisteredConnectorConfiguration, StoreError> {
    let connector_id = crate::ConnectorId::new(row.get::<String, _>("connector_id"))
        .map_err(ingress_store_error)?;
    let version: i64 = row.get("version");
    Ok(RegisteredConnectorConfiguration {
        connector_id,
        version: u64::try_from(version).map_err(|_| {
            StoreError::InvalidData("connector configuration version is malformed".to_owned())
        })?,
        configuration_digest: row.get("configuration_digest"),
    })
}

fn request_digest(request: &RegisterConnectorConfiguration) -> Result<String, StoreError> {
    request.request_digest().map_err(ingress_store_error)
}

fn configuration_digest(request: &RegisterConnectorConfiguration) -> Result<String, StoreError> {
    request.configuration.digest().map_err(ingress_store_error)
}

fn canonical_digest<T: serde::Serialize>(value: &T) -> Result<String, StoreError> {
    canonical_sha256(value).map_err(|error| StoreError::InvalidData(error.to_string()))
}

fn json_value<T: serde::Serialize>(value: &T) -> Result<Value, StoreError> {
    serde_json::to_value(value).map_err(|error| StoreError::InvalidData(error.to_string()))
}

fn ingress_store_error(error: IngressError) -> StoreError {
    StoreError::InvalidData(error.to_string())
}
