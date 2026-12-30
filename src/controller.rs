use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use time::OffsetDateTime;

use crate::dsl::{CompiledAgent, CompiledType};
use crate::task::valid_agent_name;
use crate::{
    AgentExecutionView, AgentLifecycleAuthorizer, AgentSelector, GoalContract, IdempotencyKey,
    OperationalStatus, PostgresStore, PrincipalId, SessionId, StoreError, SuccessCriterion,
    TaskLifecycle, UserTaskError, UserTaskId, canonical_sha256,
};

/// Owns the outer loop of assignments: agents declared without `->`.
pub struct Controller {
    store: Arc<PostgresStore>,
    authorizer: Arc<dyn AgentLifecycleAuthorizer>,
}

impl Controller {
    #[must_use]
    pub fn new(store: Arc<PostgresStore>, authorizer: Arc<dyn AgentLifecycleAuthorizer>) -> Self {
        Self { store, authorizer }
    }

    pub async fn start(
        &self,
        principal: &PrincipalId,
        request: StartAssignment,
    ) -> Result<AssignmentView, StoreError> {
        request
            .validate()
            .map_err(|error| StoreError::InvalidUserTask(error.to_string()))?;
        self.store
            .start_assignment(principal, &request, self.authorizer.as_ref())
            .await
    }

    /// Reads the principal's assignment by id alone, so it reaches the assignment from any
    /// session or none, after the session that started it closed or expired. Another
    /// principal's assignment is reported as `UserTaskNotFound`, like an unknown one.
    pub async fn get(
        &self,
        principal: &PrincipalId,
        task_id: UserTaskId,
    ) -> Result<AssignmentView, StoreError> {
        self.store.get_assignment(principal, &task_id).await
    }

    /// One page of the principal's assignments, newest first. Pass the last id of a page as
    /// `before` to read the next one.
    pub async fn list(
        &self,
        principal: &PrincipalId,
        request: ListAssignments,
    ) -> Result<Vec<AssignmentView>, StoreError> {
        if !(1..=ListAssignments::MAX_LIMIT).contains(&request.limit) {
            return Err(StoreError::InvalidUserTask(format!(
                "limit must be between 1 and {}",
                ListAssignments::MAX_LIMIT
            )));
        }
        self.store.list_assignments(principal, &request).await
    }

    /// Claims up to `limit` running assignments whose wake or deadline is due by the database
    /// clock. A due deadline expires the assignment; otherwise it starts one new generation,
    /// however late the wake is. Locked assignments are skipped, so concurrent ticks and a
    /// concurrent stop never claim the same assignment twice. A `limit` below 1 claims nothing.
    ///
    /// Each claim commits on its own. A malformed assignment fails only its own claim, and the
    /// first such failure is returned after the others commit, so an `Err` does not mean that
    /// nothing changed. A malformed assignment stays due and fails again on every tick.
    pub async fn tick(&self, limit: i64) -> Result<TickReport, StoreError> {
        self.store.tick_assignments(limit).await
    }

    /// Stops the principal's assignment for good. It needs no session and no revision, so it
    /// cannot lose a race with a tick. An ended assignment is returned unchanged. Another
    /// principal's assignment is reported as `UserTaskNotFound`, like an unknown one.
    pub async fn stop(
        &self,
        principal: &PrincipalId,
        task_id: UserTaskId,
    ) -> Result<AssignmentView, StoreError> {
        self.store.stop_assignment(principal, &task_id).await
    }
}

/// What one tick changed. Both counts are zero when nothing was due.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct TickReport {
    /// Assignments that started a new generation.
    pub woke: usize,
    /// Assignments that reached their deadline and failed with `elapsed_limit_reached`.
    pub expired: usize,
}

/// A page request for `Controller::list`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ListAssignments {
    /// Only assignments in this phase; all phases when absent.
    pub phase: Option<Phase>,
    /// Only assignments started before this one.
    pub before: Option<UserTaskId>,
    /// From 1 to `MAX_LIMIT`.
    pub limit: u32,
}

impl ListAssignments {
    pub const MAX_LIMIT: u32 = 100;
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct StartAssignment {
    pub session_id: SessionId,
    pub agent: AgentSelector,
    pub input: Value,
    pub idempotency_key: IdempotencyKey,
}

impl StartAssignment {
    pub fn validate(&self) -> Result<(), UserTaskError> {
        if !valid_agent_name(&self.agent.name) {
            return Err(UserTaskError::InvalidAgentName);
        }
        if self.agent.version == Some(0) {
            return Err(UserTaskError::InvalidAgentVersion);
        }
        if !self.input.is_object() {
            return Err(UserTaskError::InvalidAgentInput(
                "input must be an object".to_owned(),
            ));
        }
        if self.idempotency_key.as_str().trim().is_empty() {
            return Err(UserTaskError::InvalidIdempotencyKey);
        }
        Ok(())
    }

    /// Digest of the request without its idempotency key. Callers set `agent.version` to the
    /// resolved version first, so a replay that omits the version still matches.
    pub fn request_digest(&self) -> Result<String, UserTaskError> {
        let mut value = serde_json::to_value(self)
            .map_err(|error| UserTaskError::Canonicalization(error.to_string()))?;
        value
            .as_object_mut()
            .expect("StartAssignment serializes as an object")
            .remove("idempotencyKey");
        canonical_sha256(&value).map_err(|error| UserTaskError::Canonicalization(error.to_string()))
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Sleeping,
    Observing,
    Met,
    Stopped,
    Expired,
}

impl Phase {
    /// Sleeping and Observing reuse two running statuses, so the lifecycle CHECK is unchanged.
    pub(crate) fn from_stored(
        lifecycle: TaskLifecycle,
        status: OperationalStatus,
    ) -> Result<Self, StoreError> {
        match (lifecycle, status) {
            (TaskLifecycle::Running, OperationalStatus::WaitingForEvent) => Ok(Self::Sleeping),
            (TaskLifecycle::Running, OperationalStatus::WaitingForContext) => Ok(Self::Observing),
            (TaskLifecycle::Succeeded, _) => Ok(Self::Met),
            (TaskLifecycle::Cancelled, _) => Ok(Self::Stopped),
            (TaskLifecycle::Failed, _) => Ok(Self::Expired),
            _ => Err(StoreError::InvalidData(
                "assignment lifecycle is malformed".to_owned(),
            )),
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Satisfied,
    Unsatisfied,
}

#[derive(Clone, Debug, PartialEq)]
pub struct AssignmentView {
    pub execution: AgentExecutionView,
    pub phase: Phase,
    pub generation: u64,
    pub next_wake_at: OffsetDateTime,
    pub deadline_at: OffsetDateTime,
    pub conditions: Vec<ConditionView>,
}

/// A condition is observed in the current generation when its last observation's
/// generation equals the assignment's.
#[derive(Clone, Debug, PartialEq)]
pub struct ConditionView {
    pub condition: String,
    pub evidence_type: String,
    pub last_observation: Option<ObservationView>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ObservationView {
    pub id: uuid::Uuid,
    pub generation: u64,
    pub verdict: Verdict,
    pub facts: Value,
    pub observed_at: OffsetDateTime,
}

pub(crate) fn validate_input(agent: &CompiledAgent, input: &Value) -> Result<(), UserTaskError> {
    let invalid = |message: String| Err(UserTaskError::InvalidAgentInput(message));
    let Some(fields) = input.as_object() else {
        return invalid("input must be an object".to_owned());
    };
    if let Some(unknown) = fields.keys().find(|name| !agent.inputs.contains_key(*name)) {
        return invalid(format!("`{unknown}` is not an input of `{}`", agent.name));
    }
    for (name, ty) in &agent.inputs {
        match fields.get(name) {
            None if matches!(ty, CompiledType::Optional(_)) => {}
            None => return invalid(format!("input `{name}` is missing")),
            Some(value) if !crate::harness::matches_type(value, ty) => {
                return invalid(format!("input `{name}` has the wrong type"));
            }
            Some(_) => {}
        }
    }
    Ok(())
}

/// The client never supplies the goal: it is a function of the agent's `goal` block.
pub(crate) fn goal_contract(agent: &CompiledAgent) -> GoalContract {
    GoalContract {
        version: 1,
        objective: format!("Every goal condition of `{}` is satisfied.", agent.name),
        success: agent
            .goal
            .iter()
            .map(|(condition, goal)| SuccessCriterion {
                id: condition.clone(),
                statement: format!(
                    "`{condition}` is satisfied, according to `{}`.",
                    goal.evidence_type
                ),
                evidence: goal.evidence_type.clone(),
            })
            .collect(),
        constraints: Vec::new(),
        blocked_when: Vec::new(),
    }
}
