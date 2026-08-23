use serde_json::{Value, json};
use sqlx::{Postgres, Row, Transaction, postgres::PgRow};

use crate::{
    ConnectorRole, IngressError, PrincipalId, RegisterConnectorConfiguration,
    RegisteredConnectorConfiguration, canonical_sha256,
};

use super::{PostgresStore, StoreError};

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
