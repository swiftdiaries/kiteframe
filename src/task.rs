use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::dsl::DefinitionKind;
use crate::{
    GoalBlocker, GoalContract, GoalContractError, GoalPhase, IdempotencyKey, PrincipalId,
    RuntimeStateSnapshot, SessionId, UserTaskId, canonical_sha256,
};

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskLifecycle {
    Accepted,
    Running,
    Succeeded,
    Failed,
    Cancelled,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum OperationalStatus {
    NotStarted,
    Runnable,
    WaitingForContext,
    WaitingForEvent,
    WaitingForHarness,
    WaitingForApproval,
    Paused,
    Blocked,
    Finished,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct StartAgent {
    pub session_id: SessionId,
    pub task_id: UserTaskId,
    pub expected_task_revision: u64,
    pub expected_goal_revision: u64,
    pub idempotency_key: IdempotencyKey,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PauseUserTask {
    pub session_id: SessionId,
    pub task_id: UserTaskId,
    pub expected_task_revision: u64,
    pub expected_goal_revision: u64,
    pub reason: String,
    pub idempotency_key: IdempotencyKey,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ResumeUserTask {
    pub session_id: SessionId,
    pub task_id: UserTaskId,
    pub expected_task_revision: u64,
    pub expected_goal_revision: u64,
    pub idempotency_key: IdempotencyKey,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CancelUserTask {
    pub session_id: SessionId,
    pub task_id: UserTaskId,
    pub expected_task_revision: u64,
    pub expected_goal_revision: u64,
    pub reason: Option<String>,
    pub idempotency_key: IdempotencyKey,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PublishedDefinition {
    pub id: uuid::Uuid,
    pub kind: DefinitionKind,
    pub name: String,
    pub version: u32,
    pub definition_hash: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AcceptedUserTask {
    pub id: UserTaskId,
    pub session_id: SessionId,
    pub principal: PrincipalId,
    pub definition: PublishedDefinition,
    pub target: TaskTarget,
    pub preferences: TaskPreferences,
    pub goal: GoalContract,
    pub goal_digest: String,
    pub revision: u64,
    pub created_at: time::OffsetDateTime,
}

#[derive(Clone, Debug, PartialEq)]
pub struct AgentExecutionView {
    pub task: AcceptedUserTask,
    pub lifecycle: TaskLifecycle,
    pub operational_status: OperationalStatus,
    pub task_revision: u64,
    pub goal_phase: GoalPhase,
    pub goal_revision: u64,
    pub blocker: Option<GoalBlocker>,
    pub runtime: Option<RuntimeStateSnapshot>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum TaskTarget {
    GithubPullRequest {
        repository: String,
        number: u64,
    },
    /// The whole input of an assignment. Only `assignment/start` creates it.
    AgentInput {
        input: serde_json::Value,
    },
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HarnessRole {
    Reasoning,
    Coding,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TaskPreferences {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness_role: Option<HarnessRole>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AgentSelector {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<u32>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SubmitUserTask {
    pub session_id: SessionId,
    pub agent: AgentSelector,
    pub target: TaskTarget,
    pub preferences: TaskPreferences,
    pub goal: GoalContract,
    pub idempotency_key: IdempotencyKey,
}

#[derive(Clone, Debug, Eq, Error, PartialEq)]
pub enum UserTaskError {
    #[error(transparent)]
    InvalidGoal(#[from] GoalContractError),
    #[error("agent name must be a valid DSL identifier of at most 256 bytes")]
    InvalidAgentName,
    #[error("agent version must be greater than zero when supplied")]
    InvalidAgentVersion,
    #[error("GitHub repository must be an owner/name path of at most 255 characters")]
    InvalidRepository,
    #[error("GitHub pull request number must be greater than zero")]
    InvalidPullRequestNumber,
    #[error(
        "task/submit targets a GitHub pull request; an agent input starts through assignment/start"
    )]
    AgentInputTarget,
    #[error("task idempotency key must not be blank")]
    InvalidIdempotencyKey,
    #[error("agent input is invalid: {0}")]
    InvalidAgentInput(String),
    #[error("task canonicalization failed: {0}")]
    Canonicalization(String),
}

pub(crate) fn valid_agent_name(value: &str) -> bool {
    let mut bytes = value.bytes();
    value.len() <= 256
        && matches!(bytes.next(), Some(b'A'..=b'Z' | b'a'..=b'z' | b'_'))
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

fn valid_repository(value: &str) -> bool {
    let valid_segment = |segment: &str| {
        !segment.is_empty()
            && segment
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
    };
    value.chars().count() <= 255
        && value.split('/').count() == 2
        && value.split('/').all(valid_segment)
}

impl SubmitUserTask {
    pub fn validate(&self) -> Result<(), UserTaskError> {
        self.goal.validate()?;
        if !valid_agent_name(&self.agent.name) {
            return Err(UserTaskError::InvalidAgentName);
        }
        if self.agent.version == Some(0) {
            return Err(UserTaskError::InvalidAgentVersion);
        }
        let TaskTarget::GithubPullRequest { repository, number } = &self.target else {
            return Err(UserTaskError::AgentInputTarget);
        };
        if !valid_repository(repository) {
            return Err(UserTaskError::InvalidRepository);
        }
        if *number == 0 {
            return Err(UserTaskError::InvalidPullRequestNumber);
        }
        if self.idempotency_key.as_str().trim().is_empty() {
            return Err(UserTaskError::InvalidIdempotencyKey);
        }
        Ok(())
    }

    pub fn request_digest(&self) -> Result<String, UserTaskError> {
        let mut value = serde_json::to_value(self)
            .map_err(|error| UserTaskError::Canonicalization(error.to_string()))?;
        value
            .as_object_mut()
            .expect("SubmitUserTask serializes as an object")
            .remove("idempotencyKey");
        canonical_sha256(&value).map_err(|error| UserTaskError::Canonicalization(error.to_string()))
    }
}
