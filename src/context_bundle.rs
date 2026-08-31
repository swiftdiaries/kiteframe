use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;
use uuid::Uuid;

use crate::ingress::OpaqueStorageReference;
use crate::{ClosedSchema, UserTaskId, canonical_json, canonical_sha256};

pub const MAX_CONTEXT_BUNDLE_INPUT_BYTES: u64 = 16 * 1024 * 1024;

/// Kernel-local byte boundary for an already-authorized context artifact.
/// Loaders receive neither task nor connector identity and cannot persist or
/// dispatch anything; production installs the default-deny implementation.
#[async_trait::async_trait]
pub trait ContextArtifactContentLoader: Send + Sync {
    async fn load(
        &self,
        reference: OpaqueStorageReference,
        max_input_bytes: u64,
    ) -> Result<ContextArtifactContent, ContextArtifactLoaderError>;
}

#[derive(Clone, Debug, Default)]
pub struct DenyContextArtifactContentLoader;

#[async_trait::async_trait]
impl ContextArtifactContentLoader for DenyContextArtifactContentLoader {
    async fn load(
        &self,
        _reference: OpaqueStorageReference,
        _max_input_bytes: u64,
    ) -> Result<ContextArtifactContent, ContextArtifactLoaderError> {
        Err(ContextArtifactLoaderError::Unavailable)
    }
}

#[derive(Debug, Error)]
pub enum ContextArtifactLoaderError {
    #[error("context content loader is unavailable")]
    Unavailable,
    #[error("context content loader failed: {0}")]
    Failed(String),
}

/// Transient artifact bytes. This type is deliberately not persisted and is
/// only permitted in an in-memory, harness-visible `ContextBundle`.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(untagged)]
pub enum ContextArtifactContent {
    Text(String),
    Json(Value),
}

impl ContextArtifactContent {
    fn as_value(&self) -> Value {
        match self {
            Self::Text(value) => Value::String(value.clone()),
            Self::Json(value) => value.clone(),
        }
    }
}

/// A single kernel-authorized artifact prepared for a transient bundle. It
/// intentionally contains neither connector identity nor storage reference.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ContextBundleArtifact {
    pub artifact_id: Uuid,
    pub evidence_type: String,
    pub classification: String,
    pub schema: ClosedSchema,
    pub complete_digest: String,
    pub content: ContextArtifactContent,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ContextBundleLimits {
    pub max_input_bytes: u64,
    pub max_output_bytes: u64,
}

/// Kernel-only materialization input. `content` is fetched by trusted local
/// code from the opaque artifact reference and is never accepted over ACP or
/// written to the database.
#[derive(Clone, Debug, PartialEq)]
pub struct ContextBundleRequest {
    pub task_id: UserTaskId,
    pub artifact_id: Uuid,
    pub content: ContextArtifactContent,
    pub max_input_bytes: u64,
    pub truncation: ContextTruncation,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ContextTruncation {
    /// The complete context is required; oversized content fails closed.
    CompleteEvidence,
    /// No partial delivery has been approved.
    Forbidden,
    /// Only textual content may use the head-and-tail omission form.
    ApprovedText,
    /// Structured values may be projected only in a way the closed schema
    /// still accepts (currently an array prefix).
    SchemaProjection,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ContextBundle {
    pub max_bytes: u64,
    pub artifacts: Vec<ContextBundleArtifact>,
}

impl ContextBundle {
    pub fn materialize(
        artifact: ContextBundleArtifact,
        limits: ContextBundleLimits,
        truncation: ContextTruncation,
    ) -> Result<Self, ContextBundleError> {
        if limits.max_input_bytes == 0
            || limits.max_input_bytes > MAX_CONTEXT_BUNDLE_INPUT_BYTES
            || limits.max_output_bytes == 0
        {
            return Err(ContextBundleError::InvalidLimits);
        }
        artifact
            .schema
            .validate(&artifact.content.as_value())
            .map_err(|_| ContextBundleError::SchemaViolation)?;
        forbid_sensitive_content(&artifact.content.as_value())?;
        if canonical_sha256(&artifact.content).map_err(ContextBundleError::Canonicalization)?
            != artifact.complete_digest
        {
            return Err(ContextBundleError::DigestMismatch);
        }
        if content_bytes(&artifact.content)? > limits.max_input_bytes {
            return Err(ContextBundleError::ContextTooLarge);
        }

        let complete = Self {
            max_bytes: limits.max_output_bytes,
            artifacts: vec![artifact.clone()],
        };
        if complete.byte_len()? <= limits.max_output_bytes {
            return Ok(complete);
        }

        let projected = match (&artifact.content, truncation) {
            (ContextArtifactContent::Text(text), ContextTruncation::ApprovedText) => {
                truncate_text(&artifact, text, limits.max_output_bytes)?
            }
            (ContextArtifactContent::Json(value), ContextTruncation::SchemaProjection) => {
                project_json_array(&artifact, value, limits.max_output_bytes)?
            }
            _ => return Err(ContextBundleError::ContextTooLarge),
        };
        projected
            .schema
            .validate(&projected.content.as_value())
            .map_err(|_| ContextBundleError::SchemaViolation)?;
        let bundle = Self {
            max_bytes: limits.max_output_bytes,
            artifacts: vec![projected],
        };
        (bundle.byte_len()? <= limits.max_output_bytes)
            .then_some(bundle)
            .ok_or(ContextBundleError::ContextTooLarge)
    }

    pub fn byte_len(&self) -> Result<u64, ContextBundleError> {
        u64::try_from(
            canonical_json(self)
                .map_err(ContextBundleError::Canonicalization)?
                .len(),
        )
        .map_err(|_| ContextBundleError::ContextTooLarge)
    }

    pub fn validate(&self) -> Result<(), ContextBundleError> {
        if self.max_bytes == 0 || self.byte_len()? > self.max_bytes {
            return Err(ContextBundleError::ContextTooLarge);
        }
        Ok(())
    }
}

fn content_bytes(content: &ContextArtifactContent) -> Result<u64, ContextBundleError> {
    u64::try_from(
        canonical_json(content)
            .map_err(ContextBundleError::Canonicalization)?
            .len(),
    )
    .map_err(|_| ContextBundleError::ContextTooLarge)
}

fn truncate_text(
    artifact: &ContextBundleArtifact,
    text: &str,
    max_output_bytes: u64,
) -> Result<ContextBundleArtifact, ContextBundleError> {
    let marker = format!(
        "\n…[truncated; completeDigest={}]\n",
        artifact.complete_digest
    );
    let characters: Vec<char> = text.chars().collect();
    for retained in (0..=characters.len()).rev() {
        let head_len = retained.div_ceil(2);
        let tail_len = retained / 2;
        let head: String = characters[..head_len].iter().collect();
        let tail: String = characters[characters.len() - tail_len..].iter().collect();
        let mut candidate = artifact.clone();
        candidate.content = ContextArtifactContent::Text(format!("{head}{marker}{tail}"));
        let bundle = ContextBundle {
            max_bytes: max_output_bytes,
            artifacts: vec![candidate.clone()],
        };
        if bundle.byte_len()? <= max_output_bytes {
            return Ok(candidate);
        }
    }
    Err(ContextBundleError::ContextTooLarge)
}

fn project_json_array(
    artifact: &ContextBundleArtifact,
    value: &Value,
    max_output_bytes: u64,
) -> Result<ContextBundleArtifact, ContextBundleError> {
    let (ClosedSchema::Array(item_schema), Some(values)) = (&artifact.schema, value.as_array())
    else {
        return Err(ContextBundleError::ContextTooLarge);
    };
    for length in (0..=values.len()).rev() {
        let projected = Value::Array(values[..length].to_vec());
        if values[..length]
            .iter()
            .all(|item| item_schema.validate(item).is_ok())
        {
            let mut candidate = artifact.clone();
            candidate.content = ContextArtifactContent::Json(projected);
            let bundle = ContextBundle {
                max_bytes: max_output_bytes,
                artifacts: vec![candidate.clone()],
            };
            if bundle.byte_len()? <= max_output_bytes {
                return Ok(candidate);
            }
        }
    }
    Err(ContextBundleError::ContextTooLarge)
}

fn forbid_sensitive_content(value: &Value) -> Result<(), ContextBundleError> {
    const FORBIDDEN_KEY_PARTS: [&str; 5] =
        ["authorization", "credential", "password", "secret", "token"];
    match value {
        Value::Object(values) => {
            for (key, value) in values {
                if FORBIDDEN_KEY_PARTS
                    .iter()
                    .any(|part| key.to_ascii_lowercase().contains(part))
                {
                    return Err(ContextBundleError::SensitiveContent);
                }
                forbid_sensitive_content(value)?;
            }
        }
        Value::Array(values) => {
            for value in values {
                forbid_sensitive_content(value)?;
            }
        }
        _ => {}
    }
    Ok(())
}

#[derive(Debug, Error)]
pub enum ContextBundleError {
    #[error("context_too_large")]
    ContextTooLarge,
    #[error("context content digest does not match the immutable artifact")]
    DigestMismatch,
    #[error("context content does not match the immutable artifact schema")]
    SchemaViolation,
    #[error("context content contains a sensitive field")]
    SensitiveContent,
    #[error("context bundle limits must be positive")]
    InvalidLimits,
    #[error("context bundle canonicalization failed: {0}")]
    Canonicalization(#[source] crate::HashError),
}
