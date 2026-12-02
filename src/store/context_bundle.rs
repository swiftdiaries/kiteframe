use serde_json::Value;
use sqlx::Row;

use crate::ingress::OpaqueStorageReference;
use crate::{
    ClosedSchema, ContextBundle, ContextBundleArtifact, ContextBundleError, ContextBundleLimits,
    ContextBundleRequest, PrincipalId, UserTaskId,
};

use super::{PostgresStore, StoreError};

impl PostgresStore {
    /// Finds the sole context artifact that directly preceded this persisted
    /// harness command. The source event is immutable, so a later artifact or
    /// connector configuration cannot be substituted.
    pub(crate) async fn context_artifact_for_harness_predecessor(
        &self,
        principal: &PrincipalId,
        task_id: &UserTaskId,
        command_id: &crate::AgentCommandId,
    ) -> Result<Option<(uuid::Uuid, OpaqueStorageReference)>, StoreError> {
        let row = sqlx::query(
            "SELECT a.id, a.storage_reference, a.classification, a.expires_at <= CURRENT_TIMESTAMP AS expired, \
                    t.principal AS owner_principal, \
                    cc.owner_principal = t.principal AS owns_connector \
             FROM agent_commands c \
             JOIN agent_transitions tr ON tr.id = c.transition_id AND tr.task_id = c.task_id \
             JOIN context_artifacts a ON a.task_id = c.task_id \
               AND tr.source_event_id = ('context-resolved:' || a.id::text) \
             JOIN user_tasks t ON t.id = c.task_id \
             JOIN connector_configurations cc ON cc.connector_id = a.connector_id \
             WHERE c.id = $1 AND c.task_id = $2 AND c.command_kind = 'invoke_harness'",
        )
        .bind(command_id.as_uuid())
        .bind(task_id.as_uuid())
        .fetch_optional(self.pool())
        .await?;
        let Some(row) = row else { return Ok(None) };
        if row.get::<String, _>("owner_principal") != principal.as_str() {
            return Err(StoreError::PrincipalMismatch);
        }
        if !row.get::<bool, _>("owns_connector") {
            return Err(StoreError::AgentTransitionInvalid(
                "context artifact is not available".to_owned(),
            ));
        }
        if row.get::<bool, _>("expired") {
            return Err(StoreError::AgentTransitionInvalid(
                "context_artifact_expired".to_owned(),
            ));
        }
        if row
            .get::<String, _>("classification")
            .eq_ignore_ascii_case("sensitive")
        {
            return Err(StoreError::AgentTransitionInvalid(
                "context_artifact_sensitive".to_owned(),
            ));
        }
        let reference = OpaqueStorageReference::new(row.get::<String, _>("storage_reference"))
            .map_err(|error| StoreError::AgentTransitionInvalid(error.to_string()))?;
        Ok(Some((row.get("id"), reference)))
    }

    /// Materialize one owner-authorized context artifact into transient,
    /// harness-safe content. Connector identity and the opaque storage
    /// reference are deliberately not returned.
    pub async fn materialize_context_bundle(
        &self,
        principal: &PrincipalId,
        request: ContextBundleRequest,
    ) -> Result<ContextBundle, StoreError> {
        let row = sqlx::query(
            "SELECT a.evidence_type, a.classification, a.artifact_schema, a.complete_digest, \
                    a.expires_at <= CURRENT_TIMESTAMP AS expired, t.principal AS owner_principal, \
                    (v.limits->>'maxContextBundleBytes')::bigint AS max_context_bundle_bytes \
             FROM context_artifacts a \
             JOIN user_tasks t ON t.id = a.task_id \
             JOIN connector_configurations c \
               ON c.connector_id = a.connector_id AND c.owner_principal = t.principal \
             JOIN connector_configuration_versions v \
               ON v.connector_id = a.connector_id AND v.version = a.configuration_version \
             WHERE a.id = $1 AND a.task_id = $2",
        )
        .bind(request.artifact_id)
        .bind(request.task_id.as_uuid())
        .fetch_optional(self.pool())
        .await?
        .ok_or_else(|| {
            StoreError::AgentTransitionInvalid("context artifact is not available".to_owned())
        })?;
        if row.get::<String, _>("owner_principal") != principal.as_str() {
            return Err(StoreError::PrincipalMismatch);
        }
        if row.get::<bool, _>("expired") {
            return Err(StoreError::AgentTransitionInvalid(
                "context_artifact_expired".to_owned(),
            ));
        }
        if row
            .get::<String, _>("classification")
            .eq_ignore_ascii_case("sensitive")
        {
            return Err(StoreError::AgentTransitionInvalid(
                "context_artifact_sensitive".to_owned(),
            ));
        }
        let max_output_bytes = u64::try_from(row.get::<i64, _>("max_context_bundle_bytes"))
            .map_err(|_| StoreError::InvalidData("context bundle limit is malformed".to_owned()))?;
        let schema: Value = row.get("artifact_schema");
        let artifact = ContextBundleArtifact {
            artifact_id: request.artifact_id,
            evidence_type: row.get("evidence_type"),
            classification: row.get("classification"),
            schema: ClosedSchema::from_normalized(&schema).map_err(StoreError::InvalidData)?,
            complete_digest: row.get("complete_digest"),
            content: request.content,
        };
        ContextBundle::materialize(
            artifact,
            ContextBundleLimits {
                max_input_bytes: request.max_input_bytes,
                max_output_bytes,
            },
            request.truncation,
        )
        .map_err(context_bundle_store_error)
    }
}

fn context_bundle_store_error(error: ContextBundleError) -> StoreError {
    match error {
        ContextBundleError::ContextTooLarge => {
            StoreError::AgentTransitionInvalid("context_too_large".to_owned())
        }
        ContextBundleError::DigestMismatch => {
            StoreError::AgentTransitionInvalid("context_digest_mismatch".to_owned())
        }
        ContextBundleError::SchemaViolation => {
            StoreError::AgentTransitionInvalid("context_schema_invalid".to_owned())
        }
        ContextBundleError::SensitiveContent => {
            StoreError::AgentTransitionInvalid("context_content_sensitive".to_owned())
        }
        ContextBundleError::InvalidLimits => {
            StoreError::AgentTransitionInvalid("context_bundle_limits_invalid".to_owned())
        }
        ContextBundleError::Canonicalization(error) => StoreError::InvalidData(error.to_string()),
    }
}
