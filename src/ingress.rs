use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

use crate::{
    AgentCommandId, ClosedSchema, IdempotencyKey, SessionId, UserTaskId, canonical_sha256,
};

const MAX_CONNECTOR_IDENTIFIER_LENGTH: usize = 128;
const MAX_ROLE_COUNT: usize = 32;
const MAX_DEFINITIONS_PER_ROLE: usize = 64;
const MAX_BINDINGS: usize = 128;
const MAX_CORRELATION_PATHS: usize = 16;
const MAX_BYTES: u64 = 16 * 1024 * 1024;
const MAX_STORAGE_REFERENCE_LENGTH: usize = 512;
const SHA256_DIGEST_LENGTH: usize = 64;
const MAX_PLUGIN_RETRY_SECONDS: u32 = 300;
const MAX_CONTEXT_PLUGIN_ATTEMPTS: u8 = 3;

/// A server-owned retry schedule for a temporarily unavailable Context role.
///
/// The delay is deterministic from the durable command identity and attempt,
/// so a connector retry or process restart cannot choose a different schedule.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ContextRetrySchedule {
    pub attempt: u8,
    pub retry_after_seconds: u32,
}

impl ContextRetrySchedule {
    pub fn for_command(command_id: &AgentCommandId, attempt: u8) -> Result<Self, IngressError> {
        if !(1..=MAX_CONTEXT_PLUGIN_ATTEMPTS).contains(&attempt) {
            return Err(IngressError::Invalid(format!(
                "context retry attempt must be between 1 and {MAX_CONTEXT_PLUGIN_ATTEMPTS}"
            )));
        }
        let digest = canonical_sha256(&ContextRetryJitterInput {
            command_id,
            attempt,
        })
        .map_err(|error| IngressError::Canonicalization(error.to_string()))?;
        let jitter = u32::from_str_radix(&digest[..2], 16)
            .map_err(|error| IngressError::Canonicalization(error.to_string()))?
            % 16;
        let base_delay = 15 * (1_u32 << u32::from(attempt - 1));
        Ok(Self {
            attempt,
            retry_after_seconds: (base_delay + jitter).min(MAX_PLUGIN_RETRY_SECONDS),
        })
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ContextRetryJitterInput<'a> {
    command_id: &'a AgentCommandId,
    attempt: u8,
}

#[derive(Clone, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(transparent)]
pub struct ConnectorId(String);

impl ConnectorId {
    pub fn new(value: impl Into<String>) -> Result<Self, IngressError> {
        let value = value.into();
        validate_identifier("connector id", &value)?;
        Ok(Self(value))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RegisterConnectorConfiguration {
    pub connector_id: ConnectorId,
    pub idempotency_key: IdempotencyKey,
    pub configuration: ConnectorConfiguration,
}

impl RegisterConnectorConfiguration {
    pub fn request_digest(&self) -> Result<String, IngressError> {
        canonical_sha256(&RegistrationDigestInput {
            connector_id: &self.connector_id,
            configuration: &self.configuration,
        })
        .map_err(|error| IngressError::Canonicalization(error.to_string()))
    }
}

/// A Context-role connector's immutable artifact receipt. The referenced bytes
/// stay in connector-managed storage and must never accompany this request.
#[derive(Clone, Debug, PartialEq)]
pub struct ResolveContext {
    pub connector_id: ConnectorId,
    pub configuration_version: u64,
    pub context_role_id: String,
    pub session_id: SessionId,
    pub task_id: UserTaskId,
    pub command_id: AgentCommandId,
    pub expected_command_revision: u64,
    pub idempotency_key: IdempotencyKey,
    pub artifact: ContextArtifactSubmission,
}

impl ResolveContext {
    pub fn validate(&self) -> Result<(), IngressError> {
        if self.configuration_version == 0 {
            return Err(IngressError::Invalid(
                "configurationVersion must be positive".to_owned(),
            ));
        }
        validate_identifier("context role id", &self.context_role_id)?;
        validate_classification(&self.artifact.classification)?;
        validate_expiry(&self.artifact.expires_at)?;
        for (name, digest) in [
            ("sourceDigest", &self.artifact.source_digest),
            ("derivedDigest", &self.artifact.derived_digest),
            ("completeDigest", &self.artifact.complete_digest),
        ] {
            validate_digest(name, digest)?;
        }
        self.artifact.validate_no_sensitive_metadata()
    }

    /// This covers the command identity and normalized, provider-neutral
    /// receipt. The transport idempotency key is deliberately not part of the
    /// digest so exact receipt replay stays stable across a transport retry.
    pub fn request_digest(&self) -> Result<String, IngressError> {
        canonical_sha256(&ContextResolutionDigestInput {
            connector_id: &self.connector_id,
            configuration_version: self.configuration_version,
            context_role_id: &self.context_role_id,
            session_id: &self.session_id,
            task_id: &self.task_id,
            command_id: &self.command_id,
            expected_command_revision: self.expected_command_revision,
            artifact: &self.artifact,
        })
        .map_err(|error| IngressError::Canonicalization(error.to_string()))
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResolvedContextArtifact {
    pub artifact_id: uuid::Uuid,
    pub connector_id: ConnectorId,
    pub configuration_version: u64,
    pub context_role_id: String,
    pub task_id: UserTaskId,
    pub command_id: AgentCommandId,
    pub request_digest: String,
    pub artifact_digest: String,
}

/// A bounded retry receipt when a registered Context role is temporarily
/// unavailable. It is not a task transition and does not contain artifacts.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ContextPluginUnavailable {
    pub connector_id: ConnectorId,
    pub configuration_version: u64,
    pub context_role_id: String,
    pub session_id: SessionId,
    pub task_id: UserTaskId,
    pub command_id: AgentCommandId,
    pub expected_command_revision: u64,
    pub idempotency_key: IdempotencyKey,
    pub retry_after_seconds: u32,
}

impl ContextPluginUnavailable {
    pub fn validate(&self) -> Result<(), IngressError> {
        if self.configuration_version == 0 {
            return Err(IngressError::Invalid(
                "configurationVersion must be positive".to_owned(),
            ));
        }
        validate_identifier("context role id", &self.context_role_id)?;
        if !(1..=MAX_PLUGIN_RETRY_SECONDS).contains(&self.retry_after_seconds) {
            return Err(IngressError::Invalid(format!(
                "retryAfterSeconds must be between 1 and {MAX_PLUGIN_RETRY_SECONDS}"
            )));
        }
        Ok(())
    }

    pub fn request_digest(&self) -> Result<String, IngressError> {
        canonical_sha256(&ContextPluginUnavailableDigestInput {
            connector_id: &self.connector_id,
            configuration_version: self.configuration_version,
            context_role_id: &self.context_role_id,
            session_id: &self.session_id,
            task_id: &self.task_id,
            command_id: &self.command_id,
            expected_command_revision: self.expected_command_revision,
            idempotency_key: &self.idempotency_key,
        })
        .map_err(|error| IngressError::Canonicalization(error.to_string()))
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ContextPluginUnavailableDigestInput<'a> {
    connector_id: &'a ConnectorId,
    configuration_version: u64,
    context_role_id: &'a str,
    session_id: &'a SessionId,
    task_id: &'a UserTaskId,
    command_id: &'a AgentCommandId,
    expected_command_revision: u64,
    idempotency_key: &'a IdempotencyKey,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ContextPluginWait {
    pub wait_id: uuid::Uuid,
    pub connector_id: ConnectorId,
    pub configuration_version: u64,
    pub context_role_id: String,
    pub task_id: UserTaskId,
    pub command_id: AgentCommandId,
    pub request_digest: String,
    pub attempt: u8,
    pub retry_after_seconds: u32,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ContextResolutionDigestInput<'a> {
    connector_id: &'a ConnectorId,
    configuration_version: u64,
    context_role_id: &'a str,
    session_id: &'a SessionId,
    task_id: &'a UserTaskId,
    command_id: &'a AgentCommandId,
    expected_command_revision: u64,
    artifact: &'a ContextArtifactSubmission,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextArtifactSubmission {
    pub metadata: Value,
    pub classification: String,
    pub storage_reference: OpaqueStorageReference,
    pub expires_at: String,
    pub source_digest: String,
    pub derived_digest: String,
    pub complete_digest: String,
}

impl ContextArtifactSubmission {
    pub fn digest(&self) -> Result<String, IngressError> {
        canonical_sha256(self).map_err(|error| IngressError::Canonicalization(error.to_string()))
    }

    pub fn metadata_bytes(&self) -> Result<u64, IngressError> {
        u64::try_from(
            crate::canonical_json(&self.metadata)
                .map_err(|error| IngressError::Canonicalization(error.to_string()))?
                .len(),
        )
        .map_err(|_| IngressError::Invalid("artifact metadata is too large".to_owned()))
    }

    pub fn validate_no_sensitive_metadata(&self) -> Result<(), IngressError> {
        forbid_sensitive_metadata_keys(&self.metadata)
    }
}

#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(transparent)]
pub struct OpaqueStorageReference(String);

impl OpaqueStorageReference {
    pub fn new(value: impl Into<String>) -> Result<Self, IngressError> {
        let value = value.into();
        let valid = (1..=MAX_STORAGE_REFERENCE_LENGTH).contains(&value.len())
            && value.bytes().all(|byte| {
                byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-' | b'/')
            })
            && !value.starts_with('/')
            && !value.ends_with('/')
            && !value.contains("//")
            && !value.split('/').any(|part| matches!(part, "." | ".."));
        valid.then_some(Self(value)).ok_or_else(|| {
            IngressError::Invalid(
                "storageReference must be an opaque relative identifier without credentials or an endpoint"
                    .to_owned(),
            )
        })
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RegistrationDigestInput<'a> {
    connector_id: &'a ConnectorId,
    configuration: &'a ConnectorConfiguration,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectorConfiguration {
    pub schema_version: u32,
    pub limits: ConnectorLimits,
    pub roles: Vec<ConnectorRole>,
    pub bindings: Vec<ConnectorBinding>,
}

impl ConnectorConfiguration {
    pub fn digest(&self) -> Result<String, IngressError> {
        canonical_sha256(self).map_err(|error| IngressError::Canonicalization(error.to_string()))
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectorLimits {
    pub max_normalized_event_bytes: u64,
    pub max_rejected_metadata_bytes: u64,
    pub max_context_request_bytes: u64,
    pub max_artifact_metadata_bytes: u64,
    pub max_context_bundle_bytes: u64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", tag = "kind")]
pub enum ConnectorRole {
    Channel(ChannelRole),
    Context(ContextRole),
}

impl ConnectorRole {
    #[must_use]
    pub fn role_id(&self) -> &str {
        match self {
            Self::Channel(role) => &role.role_id,
            Self::Context(role) => &role.role_id,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChannelRole {
    pub role_id: String,
    pub event_definitions: Vec<EventDefinition>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextRole {
    pub role_id: String,
    pub context_definitions: Vec<ContextDefinition>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EventDefinition {
    pub event_type: String,
    pub data_schema: ClosedSchema,
    pub max_normalized_bytes: u64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextDefinition {
    pub evidence_type: String,
    pub subject_schema: ClosedSchema,
    pub artifact_schema: ClosedSchema,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectorBinding {
    pub binding_id: String,
    pub channel_role_id: String,
    pub event_type: String,
    pub correlation_paths: Vec<String>,
    pub task_start: TaskStart,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum TaskStart {
    Disabled,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RegisteredConnectorConfiguration {
    pub connector_id: ConnectorId,
    pub version: u64,
    pub configuration_digest: String,
}

#[derive(Debug, Error)]
pub enum IngressError {
    #[error("connector Action roles are unavailable in Slice 4")]
    ActionRoleUnavailable,
    #[error("connector configuration is invalid: {0}")]
    Invalid(String),
    #[error("connector configuration cannot be canonicalized: {0}")]
    Canonicalization(String),
}

impl IngressError {
    #[must_use]
    pub const fn stable_code(&self) -> Option<&'static str> {
        match self {
            Self::ActionRoleUnavailable => Some("connector_action_role_unavailable"),
            Self::Invalid(_) | Self::Canonicalization(_) => None,
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RegisterConnectorConfigurationWire {
    connector_id: String,
    idempotency_key: IdempotencyKey,
    configuration: ConnectorConfigurationWire,
    #[serde(default, rename = "_meta")]
    _meta: Option<serde_json::Map<String, Value>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ConnectorConfigurationWire {
    schema_version: u32,
    limits: ConnectorLimitsWire,
    roles: Vec<ConnectorRoleWire>,
    bindings: Vec<ConnectorBindingWire>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ConnectorLimitsWire {
    max_normalized_event_bytes: u64,
    max_rejected_metadata_bytes: u64,
    max_context_request_bytes: u64,
    max_artifact_metadata_bytes: u64,
    max_context_bundle_bytes: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", tag = "kind", deny_unknown_fields)]
enum ConnectorRoleWire {
    Channel {
        #[serde(rename = "roleId")]
        role_id: String,
        #[serde(rename = "eventDefinitions")]
        event_definitions: Vec<EventDefinitionWire>,
    },
    Context {
        #[serde(rename = "roleId")]
        role_id: String,
        #[serde(rename = "contextDefinitions")]
        context_definitions: Vec<ContextDefinitionWire>,
    },
    Action {
        #[serde(rename = "roleId")]
        role_id: String,
    },
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct EventDefinitionWire {
    event_type: String,
    data_schema: Value,
    max_normalized_bytes: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ContextDefinitionWire {
    evidence_type: String,
    subject_schema: Value,
    artifact_schema: Value,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ConnectorBindingWire {
    binding_id: String,
    channel_role_id: String,
    event_type: String,
    correlation_paths: Vec<String>,
    task_start: TaskStartWire,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
enum TaskStartWire {
    Disabled,
}

pub fn parse_registration(params: Value) -> Result<RegisterConnectorConfiguration, IngressError> {
    let wire: RegisterConnectorConfigurationWire =
        serde_json::from_value(params).map_err(|error| IngressError::Invalid(error.to_string()))?;
    let connector_id = ConnectorId::new(wire.connector_id)?;
    let configuration = parse_configuration(wire.configuration)?;
    Ok(RegisterConnectorConfiguration {
        connector_id,
        idempotency_key: wire.idempotency_key,
        configuration,
    })
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ResolveContextWire {
    connector_id: String,
    configuration_version: u64,
    context_role_id: String,
    session_id: SessionId,
    task_id: UserTaskId,
    command_id: AgentCommandId,
    expected_command_revision: u64,
    idempotency_key: IdempotencyKey,
    artifact: ContextArtifactSubmissionWire,
    #[serde(default, rename = "_meta")]
    _meta: Option<serde_json::Map<String, Value>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ContextArtifactSubmissionWire {
    metadata: Value,
    classification: String,
    storage_reference: String,
    expires_at: String,
    source_digest: String,
    derived_digest: String,
    complete_digest: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ContextPluginUnavailableWire {
    connector_id: String,
    configuration_version: u64,
    context_role_id: String,
    session_id: SessionId,
    task_id: UserTaskId,
    command_id: AgentCommandId,
    expected_command_revision: u64,
    idempotency_key: IdempotencyKey,
    retry_after_seconds: u32,
    #[serde(default, rename = "_meta")]
    _meta: Option<serde_json::Map<String, Value>>,
}

pub fn parse_context_resolution(params: Value) -> Result<ResolveContext, IngressError> {
    let wire: ResolveContextWire =
        serde_json::from_value(params).map_err(|error| IngressError::Invalid(error.to_string()))?;
    let request = ResolveContext {
        connector_id: ConnectorId::new(wire.connector_id)?,
        configuration_version: wire.configuration_version,
        context_role_id: wire.context_role_id,
        session_id: wire.session_id,
        task_id: wire.task_id,
        command_id: wire.command_id,
        expected_command_revision: wire.expected_command_revision,
        idempotency_key: wire.idempotency_key,
        artifact: ContextArtifactSubmission {
            metadata: wire.artifact.metadata,
            classification: wire.artifact.classification,
            storage_reference: OpaqueStorageReference::new(wire.artifact.storage_reference)?,
            expires_at: wire.artifact.expires_at,
            source_digest: wire.artifact.source_digest,
            derived_digest: wire.artifact.derived_digest,
            complete_digest: wire.artifact.complete_digest,
        },
    };
    request.validate()?;
    Ok(request)
}

pub fn parse_context_plugin_unavailable(
    params: Value,
) -> Result<ContextPluginUnavailable, IngressError> {
    let wire: ContextPluginUnavailableWire =
        serde_json::from_value(params).map_err(|error| IngressError::Invalid(error.to_string()))?;
    let request = ContextPluginUnavailable {
        connector_id: ConnectorId::new(wire.connector_id)?,
        configuration_version: wire.configuration_version,
        context_role_id: wire.context_role_id,
        session_id: wire.session_id,
        task_id: wire.task_id,
        command_id: wire.command_id,
        expected_command_revision: wire.expected_command_revision,
        idempotency_key: wire.idempotency_key,
        retry_after_seconds: wire.retry_after_seconds,
    };
    request.validate()?;
    Ok(request)
}

fn parse_configuration(
    wire: ConnectorConfigurationWire,
) -> Result<ConnectorConfiguration, IngressError> {
    if wire.schema_version != 1 {
        return Err(IngressError::Invalid(
            "connector schemaVersion must be 1".to_owned(),
        ));
    }
    let limits = parse_limits(wire.limits)?;
    if wire.roles.is_empty() || wire.roles.len() > MAX_ROLE_COUNT {
        return Err(IngressError::Invalid(format!(
            "connector configuration must contain between 1 and {MAX_ROLE_COUNT} roles"
        )));
    }
    if wire.bindings.len() > MAX_BINDINGS {
        return Err(IngressError::Invalid(format!(
            "connector configuration must contain at most {MAX_BINDINGS} bindings"
        )));
    }

    let mut roles = Vec::with_capacity(wire.roles.len());
    let mut role_ids = BTreeSet::new();
    let mut event_definitions = BTreeMap::new();
    let mut evidence_types = BTreeSet::new();
    for role in wire.roles {
        match role {
            ConnectorRoleWire::Action { role_id } => {
                validate_identifier("role id", &role_id)?;
                return Err(IngressError::ActionRoleUnavailable);
            }
            ConnectorRoleWire::Channel {
                role_id,
                event_definitions: wire_definitions,
            } => {
                validate_identifier("role id", &role_id)?;
                if !role_ids.insert(role_id.clone()) {
                    return Err(duplicate("role id", &role_id));
                }
                if wire_definitions.is_empty() || wire_definitions.len() > MAX_DEFINITIONS_PER_ROLE
                {
                    return Err(too_many("event definitions", MAX_DEFINITIONS_PER_ROLE));
                }
                let mut definitions = Vec::with_capacity(wire_definitions.len());
                for definition in wire_definitions {
                    validate_semantic_type("event type", &definition.event_type)?;
                    if event_definitions.contains_key(&definition.event_type) {
                        return Err(duplicate("event type", &definition.event_type));
                    }
                    if definition.max_normalized_bytes == 0
                        || definition.max_normalized_bytes > limits.max_normalized_event_bytes
                    {
                        return Err(IngressError::Invalid(format!(
                            "event definition {} exceeds maxNormalizedEventBytes",
                            definition.event_type
                        )));
                    }
                    let schema =
                        parse_closed_schema(&definition.data_schema, &definition.event_type)?;
                    event_definitions.insert(
                        definition.event_type.clone(),
                        (role_id.clone(), schema.clone()),
                    );
                    definitions.push(EventDefinition {
                        event_type: definition.event_type,
                        data_schema: schema,
                        max_normalized_bytes: definition.max_normalized_bytes,
                    });
                }
                definitions.sort_by(|left, right| left.event_type.cmp(&right.event_type));
                roles.push(ConnectorRole::Channel(ChannelRole {
                    role_id,
                    event_definitions: definitions,
                }));
            }
            ConnectorRoleWire::Context {
                role_id,
                context_definitions: wire_definitions,
            } => {
                validate_identifier("role id", &role_id)?;
                if !role_ids.insert(role_id.clone()) {
                    return Err(duplicate("role id", &role_id));
                }
                if wire_definitions.is_empty() || wire_definitions.len() > MAX_DEFINITIONS_PER_ROLE
                {
                    return Err(too_many("context definitions", MAX_DEFINITIONS_PER_ROLE));
                }
                let mut definitions = Vec::with_capacity(wire_definitions.len());
                for definition in wire_definitions {
                    validate_semantic_type("evidence type", &definition.evidence_type)?;
                    if !evidence_types.insert(definition.evidence_type.clone()) {
                        return Err(duplicate("evidence type", &definition.evidence_type));
                    }
                    definitions.push(ContextDefinition {
                        evidence_type: definition.evidence_type.clone(),
                        subject_schema: parse_closed_schema(
                            &definition.subject_schema,
                            &format!("{} subject", definition.evidence_type),
                        )?,
                        artifact_schema: parse_closed_schema(
                            &definition.artifact_schema,
                            &format!("{} artifact", definition.evidence_type),
                        )?,
                    });
                }
                definitions.sort_by(|left, right| left.evidence_type.cmp(&right.evidence_type));
                roles.push(ConnectorRole::Context(ContextRole {
                    role_id,
                    context_definitions: definitions,
                }));
            }
        }
    }
    roles.sort_by(|left, right| left.role_id().cmp(right.role_id()));

    let mut binding_ids = BTreeSet::new();
    let mut bindings = Vec::with_capacity(wire.bindings.len());
    for binding in wire.bindings {
        validate_identifier("binding id", &binding.binding_id)?;
        if !binding_ids.insert(binding.binding_id.clone()) {
            return Err(duplicate("binding id", &binding.binding_id));
        }
        let Some((role_id, schema)) = event_definitions.get(&binding.event_type) else {
            return Err(IngressError::Invalid(format!(
                "binding {} references an absent event type {}",
                binding.binding_id, binding.event_type
            )));
        };
        if role_id != &binding.channel_role_id {
            return Err(IngressError::Invalid(format!(
                "binding {} does not reference the owning Channel role",
                binding.binding_id
            )));
        }
        if binding.correlation_paths.is_empty()
            || binding.correlation_paths.len() > MAX_CORRELATION_PATHS
        {
            return Err(too_many("correlation paths", MAX_CORRELATION_PATHS));
        }
        let mut correlation_paths = binding.correlation_paths;
        correlation_paths.sort();
        for pair in correlation_paths.windows(2) {
            if pair[0] == pair[1] {
                return Err(duplicate("correlation path", &pair[0]));
            }
        }
        for path in &correlation_paths {
            validate_correlation_path(schema, path)?;
        }
        bindings.push(ConnectorBinding {
            binding_id: binding.binding_id,
            channel_role_id: binding.channel_role_id,
            event_type: binding.event_type,
            correlation_paths,
            task_start: match binding.task_start {
                TaskStartWire::Disabled => TaskStart::Disabled,
            },
        });
    }
    bindings.sort_by(|left, right| left.binding_id.cmp(&right.binding_id));
    Ok(ConnectorConfiguration {
        schema_version: wire.schema_version,
        limits,
        roles,
        bindings,
    })
}

fn parse_limits(wire: ConnectorLimitsWire) -> Result<ConnectorLimits, IngressError> {
    let limits = ConnectorLimits {
        max_normalized_event_bytes: wire.max_normalized_event_bytes,
        max_rejected_metadata_bytes: wire.max_rejected_metadata_bytes,
        max_context_request_bytes: wire.max_context_request_bytes,
        max_artifact_metadata_bytes: wire.max_artifact_metadata_bytes,
        max_context_bundle_bytes: wire.max_context_bundle_bytes,
    };
    for (name, value) in [
        ("maxNormalizedEventBytes", limits.max_normalized_event_bytes),
        (
            "maxRejectedMetadataBytes",
            limits.max_rejected_metadata_bytes,
        ),
        ("maxContextRequestBytes", limits.max_context_request_bytes),
        (
            "maxArtifactMetadataBytes",
            limits.max_artifact_metadata_bytes,
        ),
        ("maxContextBundleBytes", limits.max_context_bundle_bytes),
    ] {
        if value == 0 || value > MAX_BYTES {
            return Err(IngressError::Invalid(format!(
                "{name} must be between 1 and {MAX_BYTES}"
            )));
        }
    }
    Ok(limits)
}

fn parse_closed_schema(value: &Value, name: &str) -> Result<ClosedSchema, IngressError> {
    let object = value
        .as_object()
        .ok_or_else(|| IngressError::Invalid(format!("{name} schema must be an object")))?;
    let kind = object
        .get("type")
        .and_then(Value::as_str)
        .ok_or_else(|| IngressError::Invalid(format!("{name} schema type is required")))?;
    match kind {
        "boolean" => primitive_schema(object, name, ClosedSchema::boolean),
        "integer" => primitive_schema(object, name, ClosedSchema::integer),
        "number" => primitive_schema(object, name, ClosedSchema::number),
        "string" => primitive_schema(object, name, ClosedSchema::string),
        "object" => parse_closed_object_schema(object, name),
        "array" => parse_closed_array_schema(object, name),
        _ => Err(IngressError::Invalid(format!(
            "{name} schema type {kind:?} is unsupported"
        ))),
    }
}

fn parse_closed_array_schema(
    object: &serde_json::Map<String, Value>,
    name: &str,
) -> Result<ClosedSchema, IngressError> {
    require_exact_schema_keys(object, &["type", "items"], name)?;
    let items = object
        .get("items")
        .ok_or_else(|| IngressError::Invalid(format!("{name} array items are required")))?;
    Ok(ClosedSchema::array(parse_closed_schema(
        items,
        &format!("{name}[]"),
    )?))
}

fn primitive_schema(
    object: &serde_json::Map<String, Value>,
    name: &str,
    schema: impl FnOnce() -> ClosedSchema,
) -> Result<ClosedSchema, IngressError> {
    require_exact_schema_keys(object, &["type"], name)?;
    Ok(schema())
}

fn parse_closed_object_schema(
    object: &serde_json::Map<String, Value>,
    name: &str,
) -> Result<ClosedSchema, IngressError> {
    require_exact_schema_keys(
        object,
        &["type", "additionalProperties", "required", "properties"],
        name,
    )?;
    if object.get("additionalProperties") != Some(&Value::Bool(false)) {
        return Err(IngressError::Invalid(format!(
            "{name} object schema must set additionalProperties to false"
        )));
    }
    let properties = object
        .get("properties")
        .and_then(Value::as_object)
        .ok_or_else(|| IngressError::Invalid(format!("{name} object properties are required")))?;
    if properties.is_empty() {
        return Err(IngressError::Invalid(format!(
            "{name} object schema must declare at least one property"
        )));
    }
    let required = object
        .get("required")
        .and_then(Value::as_array)
        .ok_or_else(|| IngressError::Invalid(format!("{name} object required is required")))?;
    let required = required
        .iter()
        .map(|value| {
            value.as_str().map(ToOwned::to_owned).ok_or_else(|| {
                IngressError::Invalid(format!("{name} object required entries must be strings"))
            })
        })
        .collect::<Result<BTreeSet<_>, _>>()?;
    let property_names = properties.keys().cloned().collect::<BTreeSet<_>>();
    if required != property_names {
        return Err(IngressError::Invalid(format!(
            "{name} object schema must require every declared property"
        )));
    }
    let parsed = properties
        .iter()
        .map(|(property, schema)| {
            parse_closed_schema(schema, &format!("{name}.{property}"))
                .map(|schema| (property.clone(), schema))
        })
        .collect::<Result<BTreeMap<_, _>, _>>()?;
    Ok(ClosedSchema::object(name, parsed))
}

fn require_exact_schema_keys(
    object: &serde_json::Map<String, Value>,
    expected: &[&str],
    name: &str,
) -> Result<(), IngressError> {
    let actual = object.keys().map(String::as_str).collect::<BTreeSet<_>>();
    let expected = expected.iter().copied().collect::<BTreeSet<_>>();
    if actual != expected {
        return Err(IngressError::Invalid(format!(
            "{name} schema contains unsupported or missing keywords"
        )));
    }
    Ok(())
}

fn validate_correlation_path(schema: &ClosedSchema, path: &str) -> Result<(), IngressError> {
    let pointer = path.strip_prefix('/').ok_or_else(|| {
        IngressError::Invalid("correlation paths must be JSON pointers".to_owned())
    })?;
    if pointer.is_empty() || pointer.contains('~') || pointer.split('/').any(str::is_empty) {
        return Err(IngressError::Invalid(
            "correlation paths must name declared direct properties".to_owned(),
        ));
    }
    let mut current = schema;
    for segment in pointer.split('/') {
        let ClosedSchema::Object { properties, .. } = current else {
            return Err(IngressError::Invalid(format!(
                "correlation path {path} does not resolve through an object schema"
            )));
        };
        current = properties.get(segment).ok_or_else(|| {
            IngressError::Invalid(format!(
                "correlation path {path} does not resolve to a declared property"
            ))
        })?;
    }
    if matches!(
        current,
        ClosedSchema::Boolean | ClosedSchema::Integer | ClosedSchema::Number | ClosedSchema::String
    ) {
        Ok(())
    } else {
        Err(IngressError::Invalid(format!(
            "correlation path {path} must resolve to a primitive field"
        )))
    }
}

fn validate_identifier(kind: &str, value: &str) -> Result<(), IngressError> {
    if value.is_empty()
        || value.len() > MAX_CONNECTOR_IDENTIFIER_LENGTH
        || !value.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'-' | b'_')
        })
        || !value.as_bytes()[0].is_ascii_lowercase()
    {
        return Err(IngressError::Invalid(format!(
            "{kind} must start with a lowercase letter and contain only lowercase letters, digits, hyphens, or underscores"
        )));
    }
    Ok(())
}

fn validate_semantic_type(kind: &str, value: &str) -> Result<(), IngressError> {
    if !valid_semantic_name(value) {
        return Err(IngressError::Invalid(format!(
            "{kind} must be a lowercase dotted semantic name ending in .v<positive integer>"
        )));
    }
    Ok(())
}

pub(crate) fn valid_semantic_name(value: &str) -> bool {
    value.len() <= MAX_CONNECTOR_IDENTIFIER_LENGTH
        && value.rsplit_once('.').is_some_and(|(prefix, version)| {
            !prefix.is_empty()
                && prefix.split('.').all(valid_semantic_component)
                && version.strip_prefix('v').is_some_and(|number| {
                    !number.is_empty()
                        && !number.starts_with('0')
                        && number.bytes().all(|byte| byte.is_ascii_digit())
                        && number.parse::<u32>().is_ok_and(|number| number > 0)
                })
        })
}

fn valid_semantic_component(value: &str) -> bool {
    let mut bytes = value.bytes();
    matches!(bytes.next(), Some(byte) if byte.is_ascii_lowercase())
        && bytes.all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'-' | b'_')
        })
}

fn validate_classification(value: &str) -> Result<(), IngressError> {
    validate_identifier("artifact classification", value)
}

fn validate_expiry(value: &str) -> Result<(), IngressError> {
    let bytes = value.as_bytes();
    let fractional_start = if bytes.len() == 20 && bytes.last() == Some(&b'Z') {
        None
    } else if (21..=35).contains(&bytes.len())
        && bytes.get(19) == Some(&b'.')
        && bytes.last() == Some(&b'Z')
    {
        Some(19)
    } else {
        return Err(IngressError::Invalid(
            "expiresAt must be an RFC 3339 UTC timestamp".to_owned(),
        ));
    };
    let valid = bytes.get(4) == Some(&b'-')
        && bytes.get(7) == Some(&b'-')
        && bytes.get(10) == Some(&b'T')
        && bytes.get(13) == Some(&b':')
        && bytes.get(16) == Some(&b':')
        && bytes[0..4].iter().all(u8::is_ascii_digit)
        && bytes[5..7].iter().all(u8::is_ascii_digit)
        && bytes[8..10].iter().all(u8::is_ascii_digit)
        && bytes[11..13].iter().all(u8::is_ascii_digit)
        && bytes[14..16].iter().all(u8::is_ascii_digit)
        && bytes[17..19].iter().all(u8::is_ascii_digit)
        && fractional_start.is_none_or(|start| {
            bytes.get(start) == Some(&b'.')
                && bytes[start + 1..bytes.len() - 1]
                    .iter()
                    .all(u8::is_ascii_digit)
        })
        && valid_utc_date_time(bytes);
    valid.then_some(()).ok_or_else(|| {
        IngressError::Invalid("expiresAt must be an RFC 3339 UTC timestamp".to_owned())
    })
}

fn valid_utc_date_time(value: &[u8]) -> bool {
    let (Some(year), Some(month), Some(day), Some(hour), Some(minute), Some(second)) = (
        decimal(value, 0, 4),
        decimal(value, 5, 7),
        decimal(value, 8, 10),
        decimal(value, 11, 13),
        decimal(value, 14, 16),
        decimal(value, 17, 19),
    ) else {
        return false;
    };
    let days = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if year % 400 == 0 || (year % 4 == 0 && year % 100 != 0) => 29,
        2 => 28,
        _ => return false,
    };
    (1..=days).contains(&day) && hour < 24 && minute < 60 && second < 60
}

fn decimal(value: &[u8], start: usize, end: usize) -> Option<u32> {
    value
        .get(start..end)?
        .iter()
        .try_fold(0_u32, |number, byte| {
            if byte.is_ascii_digit() {
                number.checked_mul(10)?.checked_add(u32::from(*byte - b'0'))
            } else {
                None
            }
        })
}

fn validate_digest(name: &str, value: &str) -> Result<(), IngressError> {
    let valid = value.len() == SHA256_DIGEST_LENGTH
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
    valid
        .then_some(())
        .ok_or_else(|| IngressError::Invalid(format!("{name} must be a lowercase SHA-256 digest")))
}

pub(crate) fn forbid_sensitive_metadata_keys(value: &Value) -> Result<(), IngressError> {
    match value {
        Value::Array(values) => {
            for value in values {
                forbid_sensitive_metadata_keys(value)?;
            }
        }
        Value::Object(values) => {
            for (key, value) in values {
                let normalized = key.to_ascii_lowercase();
                if ["authorization", "credential", "password", "secret", "token"]
                    .iter()
                    .any(|needle| normalized.contains(needle))
                {
                    return Err(IngressError::Invalid(
                        "artifact metadata cannot contain credentials or secrets".to_owned(),
                    ));
                }
                forbid_sensitive_metadata_keys(value)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn duplicate(kind: &str, value: &str) -> IngressError {
    IngressError::Invalid(format!("duplicate {kind}: {value}"))
}

fn too_many(kind: &str, maximum: usize) -> IngressError {
    IngressError::Invalid(format!(
        "connector configuration must contain 1 to {maximum} {kind}"
    ))
}
