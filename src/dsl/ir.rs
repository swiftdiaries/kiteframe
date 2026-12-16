use std::collections::BTreeMap;

use serde::de::Error as _;
use serde::ser::SerializeStruct;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::{CatalogEpochId, CatalogTool};

/// Deployment ceilings for author-supplied definition budgets.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Limits {
    pub steps: u64,
    pub model_turns_per_task: u64,
    pub tool_calls_per_response: u64,
    pub parallel_branches: u64,
    pub response_item_bytes: u64,
    pub active_execution_seconds: u64,
    pub elapsed_seconds: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            steps: u64::MAX,
            model_turns_per_task: u64::MAX,
            tool_calls_per_response: u64::MAX,
            parallel_branches: u64::MAX,
            response_item_bytes: u64::MAX,
            active_execution_seconds: u64::MAX,
            elapsed_seconds: u64::MAX,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DefinitionKind {
    #[default]
    Workflow,
    Agent,
}

impl DefinitionKind {
    pub const fn is_workflow(&self) -> bool {
        matches!(self, Self::Workflow)
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextMode {
    #[default]
    Legacy,
    Isolated,
    Kept,
}

impl ContextMode {
    pub const fn is_legacy(&self) -> bool {
        matches!(self, Self::Legacy)
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelRole {
    Reasoning,
    Coding,
}

/// A descriptor binding captured from a principal-scoped catalog at publication time.
#[derive(Clone, Debug)]
pub struct CompiledToolBinding {
    pub qualified_name: String,
    pub catalog_epoch_id: CatalogEpochId,
    pub descriptor_digest: String,
    pub descriptor: CatalogTool,
}

impl Serialize for CompiledToolBinding {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let mut state = serializer.serialize_struct("CompiledToolBinding", 4)?;
        state.serialize_field("qualified_name", &self.qualified_name)?;
        state.serialize_field("catalog_epoch_id", &self.catalog_epoch_id)?;
        state.serialize_field("descriptor_digest", &self.descriptor_digest)?;
        state.serialize_field("descriptor", &self.descriptor.normalized_descriptor())?;
        state.end()
    }
}

impl<'de> Deserialize<'de> for CompiledToolBinding {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct StoredBinding {
            qualified_name: String,
            catalog_epoch_id: CatalogEpochId,
            descriptor_digest: String,
            descriptor: serde_json::Value,
        }

        let stored = StoredBinding::deserialize(deserializer)?;
        let descriptor =
            CatalogTool::from_normalized(&stored.descriptor).map_err(D::Error::custom)?;
        if descriptor.qualified_name() != stored.qualified_name
            || descriptor.descriptor_digest() != stored.descriptor_digest
        {
            return Err(D::Error::custom(
                "compiled tool binding does not match its descriptor",
            ));
        }
        Ok(Self {
            qualified_name: stored.qualified_name,
            catalog_epoch_id: stored.catalog_epoch_id,
            descriptor_digest: stored.descriptor_digest,
            descriptor,
        })
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case", tag = "kind", content = "item")]
pub enum CompiledType {
    String,
    Integer,
    Number,
    Boolean,
    Record(String),
    Optional(Box<Self>),
    List(Box<Self>),
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case", tag = "kind", content = "value")]
pub enum CompiledValue {
    Binding(String),
    String(String),
    Number(String),
    Boolean(bool),
    Null,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
pub struct CompiledCall {
    pub task: String,
    pub arguments: BTreeMap<String, CompiledValue>,
    #[serde(default, skip_serializing_if = "ContextMode::is_legacy")]
    pub context: ContextMode,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
pub struct CompiledCallBinding {
    pub binding: String,
    pub call: CompiledCall,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case", tag = "operation")]
pub enum CompiledStatement {
    Call {
        binding: String,
        call: CompiledCall,
    },
    Parallel {
        calls: Vec<CompiledCallBinding>,
    },
    Ask {
        binding: String,
        answer_type: CompiledType,
        question: CompiledValue,
    },
    Goto {
        call: CompiledCall,
    },
    Done {
        value: CompiledValue,
    },
    Fail {
        code: CompiledValue,
        message: CompiledValue,
    },
    CompleteGoal {
        criterion_evidence: BTreeMap<String, CompiledValue>,
    },
    BlockGoal {
        blocked_when_index: u16,
        reason_code: CompiledValue,
        explanation: CompiledValue,
        evidence: Vec<CompiledValue>,
        unlock_conditions: Vec<CompiledValue>,
    },
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
pub struct CompiledOutcome {
    pub fields: BTreeMap<String, CompiledType>,
    pub statements: Vec<CompiledStatement>,
}

/// The closed, tagged-union wire contract for the internal `complete_task` tool.
#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
pub struct CompletionContract {
    pub outcomes: BTreeMap<String, BTreeMap<String, CompiledType>>,
    pub required_nullable_fields: BTreeMap<String, CompiledType>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct CompiledTask {
    pub inputs: BTreeMap<String, CompiledType>,
    pub result: CompiledType,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_role: Option<ModelRole>,
    pub prompt: String,
    #[serde(default)]
    pub tools: Vec<CompiledToolBinding>,
    pub outcomes: BTreeMap<String, CompiledOutcome>,
    pub completion: CompletionContract,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
pub struct CompiledContextDeclaration {
    pub binding: String,
    pub evidence_type: String,
    pub subject: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
pub struct CompiledWaitDeclaration {
    pub binding: String,
    pub event_type: String,
    pub correlation: BTreeMap<String, String>,
    pub approval: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct CompiledDefinition {
    pub dsl_version: u8,
    #[serde(default, skip_serializing_if = "DefinitionKind::is_workflow")]
    pub definition_kind: DefinitionKind,
    pub name: String,
    pub source: String,
    pub definition_hash: String,
    pub inputs: BTreeMap<String, CompiledType>,
    pub result: CompiledType,
    pub entry: CompiledCall,
    pub limits: BTreeMap<String, u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub events: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<CompiledContextDeclaration>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait: Option<CompiledWaitDeclaration>,
    pub records: BTreeMap<String, BTreeMap<String, CompiledType>>,
    pub tasks: BTreeMap<String, CompiledTask>,
    #[serde(default)]
    pub tool_bindings: Vec<CompiledToolBinding>,
}

/// An agent declared without `->`. Stored with definition kind `agent` and `dsl_version` 3.
#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CompiledAgent {
    pub dsl_version: u8,
    pub name: String,
    pub source: String,
    pub definition_hash: String,
    pub inputs: BTreeMap<String, CompiledType>,
    pub goal: BTreeMap<String, GoalCondition>,
    pub wake_every_seconds: u64,
    pub elapsed_seconds: u64,
}

impl CompiledAgent {
    pub const DSL_VERSION: u8 = 3;
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct GoalCondition {
    pub evidence_type: String,
}

#[deprecated(note = "use CompiledDefinition")]
pub type CompiledWorkflow = CompiledDefinition;
