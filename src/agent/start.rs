use crate::dsl::CompiledDefinition;
use crate::{
    AgentExecutionView, AgentPolicyDecision, PrincipalId, RuntimeCeilings, RuntimeTransition,
    StartAgent,
};

#[derive(Clone, Debug)]
pub struct AgentStartSeed {
    pub execution: AgentExecutionView,
    pub definition: CompiledDefinition,
}

pub struct AgentStartCommit<'a> {
    pub principal: &'a PrincipalId,
    pub request: &'a StartAgent,
    pub frozen_definition_id: uuid::Uuid,
    pub frozen_definition_hash: &'a str,
    pub policy: &'a AgentPolicyDecision,
    pub transition: &'a RuntimeTransition,
    pub ceilings: &'a RuntimeCeilings,
}
