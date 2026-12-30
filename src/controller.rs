use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use time::OffsetDateTime;

use crate::dsl::{CompiledAgent, CompiledType};
use crate::task::valid_agent_name;
use crate::{
    AgentExecutionView, AgentLifecycleAuthorizer, AgentSelector, ConnectorId, GoalContract,
    IdempotencyKey, OperationalStatus, PostgresStore, PrincipalId, SessionId, StoreError,
    SuccessCriterion, TaskLifecycle, UserTaskError, UserTaskId, canonical_sha256,
};

/// Owns the outer loop of assignments: agents declared without `->`.
pub struct Controller {
    store: Arc<PostgresStore>,
    authorizer: Arc<dyn AgentLifecycleAuthorizer>,
    max_observation_spread: time::Duration,
}

/// The widest gap between the first and last observation that one judgement accepts.
pub const DEFAULT_MAX_OBSERVATION_SPREAD: time::Duration = time::Duration::seconds(60);

impl Controller {
    #[must_use]
    pub fn new(store: Arc<PostgresStore>, authorizer: Arc<dyn AgentLifecycleAuthorizer>) -> Self {
        Self {
            store,
            authorizer,
            max_observation_spread: DEFAULT_MAX_OBSERVATION_SPREAD,
        }
    }

    /// Replaces the default 60 s spread. Verdicts recorded further apart than this are not
    /// judged together as Met. A zero spread meets only a one-condition goal; a negative one
    /// never meets.
    #[must_use]
    pub fn with_max_observation_spread(mut self, spread: time::Duration) -> Self {
        self.max_observation_spread = spread;
        self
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

    pub async fn get(
        &self,
        principal: &PrincipalId,
        session_id: SessionId,
        task_id: UserTaskId,
    ) -> Result<AssignmentView, StoreError> {
        self.store
            .get_assignment(principal, &session_id, &task_id)
            .await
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

    /// The principal's open observation requests, ordered by task id then condition: one per
    /// condition of each Observing assignment's open generation that has no observation yet
    /// and exactly one current route. Another principal's assignments are never listed.
    pub async fn observation_requests(
        &self,
        principal: &PrincipalId,
    ) -> Result<Vec<ObservationRequest>, StoreError> {
        self.store.list_observation_requests(principal).await
    }

    /// Records one verdict. The observation that completes its generation is judged with the
    /// others in the same transaction: Met when every verdict is satisfied and they were
    /// recorded within the maximum spread, otherwise Sleeping until the next wake.
    ///
    /// A stale generation is `StaleGeneration`; a task that is not observing, or a record at or
    /// after the deadline, is `ObservationClosed`; neither changes a row. Another principal's
    /// assignment is `PrincipalMismatch`. A retry with the same key and request returns the
    /// current view; a changed request or a second row for the condition is
    /// `IdempotencyConflict`.
    pub async fn record(
        &self,
        principal: &PrincipalId,
        request: RecordObservation,
    ) -> Result<AssignmentView, StoreError> {
        request.validate().map_err(StoreError::InvalidUserTask)?;
        self.store
            .record_observation(principal, &request, self.max_observation_spread)
            .await
    }
}

/// One condition a connector should observe now. The subject is the assignment's whole input.
#[derive(Clone, Debug, PartialEq)]
pub struct ObservationRequest {
    pub task_id: UserTaskId,
    pub generation: u64,
    pub condition: String,
    pub evidence_type: String,
    pub subject: Value,
    pub connector_id: ConnectorId,
    pub configuration_version: u64,
    pub context_role_id: String,
}

/// A connector's verdict on one condition of one generation, with the facts behind it.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RecordObservation {
    pub task_id: UserTaskId,
    pub generation: u64,
    pub condition: String,
    pub connector_id: ConnectorId,
    pub configuration_version: u64,
    pub context_role_id: String,
    pub verdict: Verdict,
    pub facts: Value,
    pub source_digest: String,
    pub idempotency_key: IdempotencyKey,
}

impl RecordObservation {
    /// Checks what needs no stored state. The facts schema and byte limit belong to the
    /// connector's context definition and are checked by the store.
    pub fn validate(&self) -> Result<(), String> {
        if self.generation == 0 {
            return Err("observation generation must be at least 1".to_owned());
        }
        if self.condition.is_empty() || self.context_role_id.is_empty() {
            return Err("observation condition and context role must not be empty".to_owned());
        }
        if self.source_digest.trim().is_empty() || self.source_digest.len() > 256 {
            return Err("observation source digest must hold 1 to 256 bytes".to_owned());
        }
        if self.idempotency_key.as_str().trim().is_empty() {
            return Err("observation idempotency key must not be blank".to_owned());
        }
        crate::ingress::forbid_sensitive_metadata_keys(&self.facts)
            .map_err(|_| "observation facts cannot contain credentials or secrets".to_owned())
    }

    /// Digest of the request without its idempotency key.
    pub fn request_digest(&self) -> Result<String, StoreError> {
        let mut value = serde_json::to_value(self)
            .map_err(|error| StoreError::InvalidUserTask(error.to_string()))?;
        if let Some(fields) = value.as_object_mut() {
            fields.remove("idempotencyKey");
        }
        canonical_sha256(&value).map_err(|error| StoreError::InvalidUserTask(error.to_string()))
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

impl Verdict {
    /// The string stored in `observations.verdict`.
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Satisfied => "satisfied",
            Self::Unsatisfied => "unsatisfied",
        }
    }

    pub(crate) fn parse(value: &str) -> Result<Self, StoreError> {
        match value {
            "satisfied" => Ok(Self::Satisfied),
            "unsatisfied" => Ok(Self::Unsatisfied),
            _ => Err(StoreError::InvalidData(
                "observation verdict is malformed".to_owned(),
            )),
        }
    }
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
