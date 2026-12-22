use crate::dsl::CompiledDefinition;
use crate::{
    AgentCommandId, AgentExecutionView, KernelCommandPayload, RuntimeCommandKey, UserTaskId,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AgentCommandState {
    Pending,
    Claimed,
    Completed,
    Failed,
    Cancelled,
}

#[derive(Clone, Debug)]
pub struct AgentCommandView {
    pub id: AgentCommandId,
    pub task_id: UserTaskId,
    pub key: RuntimeCommandKey,
    pub ordinal: u16,
    pub schema_version: u16,
    pub payload: KernelCommandPayload,
    pub payload_digest: String,
    pub state: AgentCommandState,
    pub revision: u64,
    pub claimant: Option<String>,
}

#[derive(Clone, Debug)]
pub struct AgentCommandContext {
    pub execution: AgentExecutionView,
    pub definition: CompiledDefinition,
    pub command: AgentCommandView,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AgentRecoveryReport {
    pub pending: u64,
    pub claimed: u64,
}
