use serde_json::{Value, json};
use sqlx::{Postgres, Row, Transaction};
use time::OffsetDateTime;

use crate::controller::{
    AssignmentView, ConditionView, ObservationRequest, Phase, RecordObservation, Verdict,
};
use crate::dsl::CompiledAgent;
use crate::{ConnectorId, PrincipalId, TaskTarget, UserTaskId};

use super::agent::{
    agent_execution_from_row, agent_row_in, append_agent_task_event, operational_status,
    task_lifecycle,
};
use super::assignment::{nonnegative, observation_from_row, to_i64};
use super::connector::{current_context_routes, load_context_definition, load_context_limits};
use super::{AgentTaskEventKind, PostgresStore, StoreError};

/// Named in the `goal.completed` event of a Met judgement.
const ALL_CONDITIONS_SATISFIED: &str = "all_conditions_satisfied";

impl PostgresStore {
    /// Reads no session. Assignments past their deadline are left out even before the tick
    /// expires them, because a record for them would be refused.
    pub(crate) async fn list_observation_requests(
        &self,
        principal: &PrincipalId,
    ) -> Result<Vec<ObservationRequest>, StoreError> {
        let mut tx = self.pool().begin().await?;
        let rows = sqlx::query(
            "SELECT t.id, t.target, w.generation, d.compiled_definition, \
                    ARRAY(SELECT o.condition FROM observations o \
                          WHERE o.task_id = t.id AND o.generation = w.generation) AS recorded \
             FROM user_tasks t \
             JOIN assignment_wakes w ON w.task_id = t.id \
             JOIN workflow_definitions d ON d.id = t.definition_id \
             WHERE t.principal = $1 AND t.state = 'running' \
               AND t.operational_status = 'waiting_for_context' \
               AND w.deadline_at > clock_timestamp() \
             ORDER BY t.id",
        )
        .bind(principal.as_str())
        .fetch_all(&mut *tx)
        .await?;
        let mut requests = Vec::new();
        for row in rows {
            let task_id = UserTaskId::new(row.get("id"));
            let generation = nonnegative(row.get("generation"), "assignment generation")?;
            let agent = compiled_agent(row.get("compiled_definition"))?;
            let input = assignment_input(row.get("target"))?;
            let recorded: Vec<String> = row.get("recorded");
            // The goal is a BTreeMap, so conditions come out in name order.
            for (condition, goal) in agent.goal {
                if recorded.contains(&condition) {
                    continue;
                }
                // A condition with no route or two routes is not listed, so its generation
                // stays open until the next wake or the deadline.
                let mut routes = current_context_routes(
                    &mut tx,
                    principal.as_str(),
                    &goal.evidence_type,
                    &input,
                )
                .await?;
                if routes.len() != 1 {
                    continue;
                }
                let route = routes.remove(0);
                requests.push(ObservationRequest {
                    task_id: task_id.clone(),
                    generation,
                    condition,
                    evidence_type: goal.evidence_type,
                    subject: input.clone(),
                    connector_id: ConnectorId::new(route.connector_id)
                        .map_err(|error| StoreError::InvalidData(error.to_string()))?,
                    configuration_version: route.configuration_version,
                    context_role_id: route.context_role_id,
                });
            }
        }
        tx.commit().await?;
        Ok(requests)
    }

    /// Records one observation and, when it is the last of its generation, judges the
    /// generation in the same transaction. Every refusal returns before the insert, and the
    /// transaction rolls back on drop, so a refused record changes no row.
    ///
    /// Statement order is the lock order: user task, goal state, then wake row, as in the tick
    /// and `assignment/stop`. The deadline is compared with the database clock after those
    /// locks are held, so a tick that expires the assignment and a record that meets it are
    /// serialized by the task lock and only the first can win.
    pub(crate) async fn record_observation(
        &self,
        principal: &PrincipalId,
        request: &RecordObservation,
        max_spread: time::Duration,
    ) -> Result<AssignmentView, StoreError> {
        let request_digest = request.request_digest()?;
        let task_id = &request.task_id;
        let mut tx = self.pool().begin().await?;
        // Read without a lock first, so a stranger never locks or waits on another's task.
        let owner: Option<String> =
            sqlx::query_scalar("SELECT principal FROM user_tasks WHERE id = $1")
                .bind(task_id.as_uuid())
                .fetch_optional(&mut *tx)
                .await?;
        match owner {
            None => return Err(StoreError::UserTaskNotFound),
            Some(owner) if owner != principal.as_str() => {
                return Err(StoreError::PrincipalMismatch);
            }
            Some(_) => {}
        }
        let task = sqlx::query(
            "SELECT t.state, t.operational_status, t.revision, t.target, \
                    d.definition_hash, d.compiled_definition \
             FROM user_tasks t JOIN workflow_definitions d ON d.id = t.definition_id \
             WHERE t.id = $1 AND t.principal = $2 FOR UPDATE OF t",
        )
        .bind(task_id.as_uuid())
        .bind(principal.as_str())
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(StoreError::UserTaskNotFound)?;
        let goal_revision: i64 =
            sqlx::query_scalar("SELECT revision FROM goal_states WHERE task_id = $1 FOR UPDATE")
                .bind(task_id.as_uuid())
                .fetch_optional(&mut *tx)
                .await?
                .ok_or_else(|| StoreError::InvalidData("goal state is absent".to_owned()))?;
        let goal_revision = nonnegative(goal_revision, "goal revision")?;
        let wake = sqlx::query(
            "SELECT generation, deadline_at FROM assignment_wakes WHERE task_id = $1 FOR UPDATE",
        )
        .bind(task_id.as_uuid())
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(StoreError::UserTaskNotFound)?;

        // A retry is answered before the state checks, so it still returns the view after its
        // own record met the goal or put the assignment to sleep.
        let replayed: Option<String> = sqlx::query_scalar(
            "SELECT request_digest FROM observations WHERE task_id = $1 AND idempotency_key = $2",
        )
        .bind(task_id.as_uuid())
        .bind(request.idempotency_key.as_str())
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(stored_digest) = replayed {
            if stored_digest != request_digest {
                return Err(StoreError::IdempotencyConflict);
            }
            let view = self.assignment_view_in(&mut tx, principal, task_id).await?;
            tx.commit().await?;
            return Ok(view);
        }

        match Phase::from_stored(
            task_lifecycle(&task.get::<String, _>("state"))?,
            operational_status(&task.get::<String, _>("operational_status"))?,
        )? {
            Phase::Observing => {}
            Phase::Sleeping | Phase::Met | Phase::Stopped | Phase::Expired => {
                return Err(StoreError::ObservationClosed);
            }
        }
        let current = nonnegative(wake.get("generation"), "assignment generation")?;
        if request.generation != current {
            return Err(StoreError::StaleGeneration {
                recorded: request.generation,
                current,
            });
        }
        let observed_at: OffsetDateTime = sqlx::query_scalar("SELECT clock_timestamp()")
            .fetch_one(&mut *tx)
            .await?;
        if observed_at >= wake.get::<OffsetDateTime, _>("deadline_at") {
            return Err(StoreError::ObservationClosed);
        }

        let agent = compiled_agent(task.get("compiled_definition"))?;
        let Some(goal) = agent.goal.get(&request.condition) else {
            return Err(StoreError::AgentTransitionInvalid(format!(
                "`{}` is not a goal condition of this assignment",
                request.condition
            )));
        };
        let input = assignment_input(task.get("target"))?;
        let routes =
            current_context_routes(&mut tx, principal.as_str(), &goal.evidence_type, &input)
                .await?;
        let from_route = matches!(routes.as_slice(), [route]
            if route.connector_id == request.connector_id.as_str()
                && route.configuration_version == request.configuration_version
                && route.context_role_id == request.context_role_id);
        if !from_route {
            return Err(StoreError::AgentTransitionInvalid(format!(
                "the observation does not come from the current route of `{}`",
                request.condition
            )));
        }
        let limits = load_context_limits(
            &mut tx,
            principal,
            &request.connector_id,
            request.configuration_version,
        )
        .await?;
        let facts_bytes = crate::canonical_json(&request.facts)
            .map_err(|error| StoreError::InvalidUserTask(error.to_string()))?
            .len();
        if u64::try_from(facts_bytes).unwrap_or(u64::MAX) > limits.max_artifact_metadata_bytes {
            return Err(StoreError::AgentTransitionInvalid(
                "observation facts exceed the connector's artifact metadata limit".to_owned(),
            ));
        }
        load_context_definition(
            &mut tx,
            &request.connector_id,
            request.configuration_version,
            &request.context_role_id,
            &goal.evidence_type,
        )
        .await?
        .artifact_schema
        .validate(&request.facts)
        .map_err(|error| StoreError::AgentTransitionInvalid(error.to_string()))?;
        let duplicate: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM observations \
             WHERE task_id = $1 AND generation = $2 AND condition = $3)",
        )
        .bind(task_id.as_uuid())
        .bind(to_i64(current, "assignment generation")?)
        .bind(&request.condition)
        .fetch_one(&mut *tx)
        .await?;
        if duplicate {
            return Err(StoreError::IdempotencyConflict);
        }

        let observation_id = uuid::Uuid::now_v7();
        sqlx::query(
            "INSERT INTO observations \
             (id, task_id, generation, condition, evidence_type, connector_id, \
              configuration_version, context_role_id, verdict, facts, source_digest, \
              observed_at, idempotency_key, request_digest) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14)",
        )
        .bind(observation_id)
        .bind(task_id.as_uuid())
        .bind(to_i64(current, "assignment generation")?)
        .bind(&request.condition)
        .bind(&goal.evidence_type)
        .bind(request.connector_id.as_str())
        .bind(to_i64(
            request.configuration_version,
            "connector configuration version",
        )?)
        .bind(&request.context_role_id)
        .bind(request.verdict.as_str())
        .bind(&request.facts)
        .bind(&request.source_digest)
        .bind(observed_at)
        .bind(request.idempotency_key.as_str())
        .bind(&request_digest)
        .execute(&mut *tx)
        .await?;
        let task_revision = nonnegative(task.get("revision"), "user task revision")?;
        append_agent_task_event(
            &mut tx,
            task_id,
            AgentTaskEventKind::ObservationRecorded,
            json!({
                "observation_id": observation_id,
                "generation": current,
                "condition": request.condition,
                "verdict": request.verdict,
            }),
            task_revision,
            goal_revision,
        )
        .await?;

        judge_generation(
            &mut tx,
            Judged {
                task_id,
                generation: current,
                conditions: agent.goal.len(),
                definition_hash: task.get("definition_hash"),
                task_revision,
                goal_revision,
                max_spread,
            },
        )
        .await?;
        let view = self.assignment_view_in(&mut tx, principal, task_id).await?;
        tx.commit().await?;
        Ok(view)
    }

    /// The assignment as `tx` sees it, so a caller that just changed it returns what it stored.
    async fn assignment_view_in(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        principal: &PrincipalId,
        task_id: &UserTaskId,
    ) -> Result<AssignmentView, StoreError> {
        let row = agent_row_in(tx, task_id).await?;
        let execution = agent_execution_from_row(&row, self.agent_runtime_ceilings())?;
        if &execution.task.principal != principal {
            return Err(StoreError::PrincipalMismatch);
        }
        let wake = sqlx::query(
            "SELECT deadline_at, next_wake_at, generation FROM assignment_wakes WHERE task_id = $1",
        )
        .bind(task_id.as_uuid())
        .fetch_optional(&mut **tx)
        .await?
        .ok_or(StoreError::UserTaskNotFound)?;
        let agent = compiled_agent(row.get("compiled_definition"))?;
        let mut observations = sqlx::query(
            "SELECT DISTINCT ON (condition) id, condition, generation, verdict, facts, observed_at \
             FROM observations WHERE task_id = $1 \
             ORDER BY condition, generation DESC, observed_at DESC",
        )
        .bind(task_id.as_uuid())
        .fetch_all(&mut **tx)
        .await?
        .into_iter()
        .map(|row| {
            Ok((
                row.get::<String, _>("condition"),
                observation_from_row(&row)?,
            ))
        })
        .collect::<Result<std::collections::BTreeMap<_, _>, StoreError>>()?;
        let conditions = agent
            .goal
            .into_iter()
            .map(|(condition, goal)| ConditionView {
                last_observation: observations.remove(&condition),
                condition,
                evidence_type: goal.evidence_type,
            })
            .collect();
        Ok(AssignmentView {
            phase: Phase::from_stored(execution.lifecycle, execution.operational_status)?,
            execution,
            generation: nonnegative(wake.get("generation"), "assignment generation")?,
            next_wake_at: wake.get("next_wake_at"),
            deadline_at: wake.get("deadline_at"),
            conditions,
        })
    }
}

/// The generation an observation was just recorded in, with the revisions its locks hold.
struct Judged<'a> {
    task_id: &'a UserTaskId,
    generation: u64,
    conditions: usize,
    definition_hash: String,
    task_revision: u64,
    goal_revision: u64,
    max_spread: time::Duration,
}

/// Judges a generation once every condition has an observation in it; does nothing before.
/// Met needs every verdict satisfied and the first and last observed within `max_spread`.
/// Anything else puts the assignment to sleep, and the next wake asks for every condition.
async fn judge_generation(
    tx: &mut Transaction<'_, Postgres>,
    judged: Judged<'_>,
) -> Result<(), StoreError> {
    let rows = sqlx::query(
        "SELECT id, condition, verdict, observed_at FROM observations \
         WHERE task_id = $1 AND generation = $2 ORDER BY condition",
    )
    .bind(judged.task_id.as_uuid())
    .bind(to_i64(judged.generation, "assignment generation")?)
    .fetch_all(&mut **tx)
    .await?;
    if rows.len() < judged.conditions {
        return Ok(());
    }
    let mut ids = Vec::with_capacity(rows.len());
    let mut unsatisfied = Vec::new();
    let mut first: Option<OffsetDateTime> = None;
    let mut last: Option<OffsetDateTime> = None;
    for row in &rows {
        ids.push(row.get::<uuid::Uuid, _>("id"));
        match Verdict::parse(&row.get::<String, _>("verdict"))? {
            Verdict::Satisfied => {}
            Verdict::Unsatisfied => unsatisfied.push(row.get::<String, _>("condition")),
        }
        let at: OffsetDateTime = row.get("observed_at");
        first = Some(first.map_or(at, |first| first.min(at)));
        last = Some(last.map_or(at, |last| last.max(at)));
    }
    let spread = match (first, last) {
        (Some(first), Some(last)) => last - first,
        _ => {
            return Err(StoreError::InvalidData(
                "a judged generation has no observations".to_owned(),
            ));
        }
    };
    let task_revision = judged
        .task_revision
        .checked_add(1)
        .ok_or_else(|| StoreError::InvalidData("user task revision is malformed".into()))?;
    if unsatisfied.is_empty() && spread <= judged.max_spread {
        let goal_revision = judged
            .goal_revision
            .checked_add(1)
            .ok_or_else(|| StoreError::InvalidData("goal revision is malformed".into()))?;
        sqlx::query(
            "UPDATE user_tasks SET state = 'succeeded', operational_status = 'finished', \
             revision = $1, finished_at = CURRENT_TIMESTAMP, updated_at = CURRENT_TIMESTAMP \
             WHERE id = $2",
        )
        .bind(to_i64(task_revision, "user task revision")?)
        .bind(judged.task_id.as_uuid())
        .execute(&mut **tx)
        .await?;
        sqlx::query(
            "UPDATE goal_states SET phase = 'complete', revision = $1, \
             updated_at = CURRENT_TIMESTAMP WHERE task_id = $2",
        )
        .bind(to_i64(goal_revision, "goal revision")?)
        .bind(judged.task_id.as_uuid())
        .execute(&mut **tx)
        .await?;
        append_agent_task_event(
            tx,
            judged.task_id,
            AgentTaskEventKind::GoalCompleted,
            json!({
                "rule": ALL_CONDITIONS_SATISFIED,
                "definition_hash": judged.definition_hash,
                "generation": judged.generation,
                "observation_ids": ids,
            }),
            task_revision,
            goal_revision,
        )
        .await?;
        return Ok(());
    }
    sqlx::query(
        "UPDATE user_tasks SET operational_status = 'waiting_for_event', revision = $1, \
         updated_at = CURRENT_TIMESTAMP WHERE id = $2",
    )
    .bind(to_i64(task_revision, "user task revision")?)
    .bind(judged.task_id.as_uuid())
    .execute(&mut **tx)
    .await?;
    append_agent_task_event(
        tx,
        judged.task_id,
        AgentTaskEventKind::ControllerSlept,
        json!({
            "generation": judged.generation,
            "unsatisfied": unsatisfied,
            "spread_ms": spread.whole_milliseconds(),
            "max_spread_ms": judged.max_spread.whole_milliseconds(),
            "observation_ids": ids,
        }),
        task_revision,
        judged.goal_revision,
    )
    .await?;
    Ok(())
}

fn compiled_agent(value: Value) -> Result<CompiledAgent, StoreError> {
    serde_json::from_value(value).map_err(|error| StoreError::InvalidData(error.to_string()))
}

/// The assignment's whole input, which is the subject of every observation.
fn assignment_input(target: Value) -> Result<Value, StoreError> {
    match serde_json::from_value(target)
        .map_err(|error| StoreError::InvalidData(error.to_string()))?
    {
        TaskTarget::AgentInput { input } => Ok(input),
        TaskTarget::GithubPullRequest { .. } => Err(StoreError::InvalidData(
            "an assignment's target is not an agent input".to_owned(),
        )),
    }
}
