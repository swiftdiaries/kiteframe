use serde_json::{Value, json};
use sqlx::{Postgres, Row, Transaction};

use crate::controller::{
    AssignmentView, ConditionView, ObservationView, Phase, StartAssignment, Verdict, goal_contract,
    validate_input,
};
use crate::dsl::CompiledAgent;
use crate::{
    AcceptedUserTask, AgentLifecycleAction, AgentLifecycleAuthorizer, PolicyRevision, PrincipalId,
    PublishedDefinition, SessionId, TaskPreferences, TaskTarget, UserTaskId,
};

use super::agent::{agent_execution_from_row, append_agent_task_event, valid_reason_code};
use super::connector::current_context_routes;
use super::postgres::definition_from_row;
use super::{PostgresStore, StoreError};
use crate::AgentTaskEventKind;

impl PostgresStore {
    /// Starts an assignment. The session row lock serializes starts in a session, so
    /// simultaneous identical starts create one assignment.
    pub(crate) async fn start_assignment(
        &self,
        principal: &PrincipalId,
        request: &StartAssignment,
        authorizer: &dyn AgentLifecycleAuthorizer,
    ) -> Result<AssignmentView, StoreError> {
        let mut tx = self.pool().begin().await?;
        lock_active_session(&mut tx, &request.session_id, principal).await?;
        if let Some(task_id) = replayed_assignment(&mut tx, request).await? {
            tx.commit().await?;
            return self
                .get_assignment(principal, &request.session_id, &task_id)
                .await;
        }
        let (definition, agent) = resolve_assignment_agent(&mut tx, &request.agent).await?;
        tx.commit().await?;

        validate_input(&agent, &request.input)
            .map_err(|error| StoreError::InvalidUserTask(error.to_string()))?;
        let goal = goal_contract(&agent);
        goal.validate()
            .map_err(|error| StoreError::InvalidUserTask(error.to_string()))?;
        let goal_digest = goal
            .digest()
            .map_err(|error| StoreError::InvalidUserTask(error.to_string()))?;
        let mut accepted_request = request.clone();
        accepted_request.agent.version = Some(definition.version);
        let request_digest = accepted_request
            .request_digest()
            .map_err(|error| StoreError::InvalidUserTask(error.to_string()))?;

        let candidate = AcceptedUserTask {
            id: UserTaskId::new(uuid::Uuid::now_v7()),
            session_id: request.session_id.clone(),
            principal: principal.clone(),
            definition,
            target: TaskTarget::AgentInput {
                input: request.input.clone(),
            },
            preferences: TaskPreferences { harness_role: None },
            goal,
            goal_digest,
            revision: 0,
            // Seen only by the authorizer. The stored times come from the database clock.
            created_at: time::OffsetDateTime::now_utc(),
        };
        // No transaction is open here: the authorizer may take its own pooled connection.
        let policy = authorizer
            .authorize(principal, &candidate, AgentLifecycleAction::Start)
            .await?;
        if !policy.allowed {
            return Err(StoreError::AgentTransitionInvalid(
                "current policy denied assignment start".to_owned(),
            ));
        }
        if !valid_reason_code(&policy.reason_code) {
            return Err(StoreError::AgentTransitionInvalid(
                "policy reason code is invalid".to_owned(),
            ));
        }

        let mut tx = self.pool().begin().await?;
        let session_policy_revision =
            lock_active_session(&mut tx, &request.session_id, principal).await?;
        if let Some(task_id) = replayed_assignment(&mut tx, request).await? {
            tx.commit().await?;
            return self
                .get_assignment(principal, &request.session_id, &task_id)
                .await;
        }
        if policy.policy_revision != session_policy_revision {
            return Err(StoreError::PolicyRevisionConflict);
        }

        for (condition, goal) in &agent.goal {
            let routes = current_context_routes(
                &mut tx,
                principal.as_str(),
                &goal.evidence_type,
                &request.input,
            )
            .await?;
            match routes.len() {
                0 => return Err(StoreError::ConditionRouteMissing(condition.clone())),
                1 => {}
                _ => return Err(StoreError::ConditionRouteAmbiguous(condition.clone())),
            }
        }

        insert_assignment(
            &mut tx,
            &candidate,
            &agent,
            &request_digest,
            &request.idempotency_key,
        )
        .await?;
        append_agent_task_event(
            &mut tx,
            &candidate.id,
            AgentTaskEventKind::AgentStarted,
            json!({
                "definition_id": candidate.definition.id,
                "definition_hash": candidate.definition.definition_hash,
                "policy_revision": policy.policy_revision.get(),
                "reason_code": policy.reason_code,
            }),
            1,
            0,
        )
        .await?;
        tx.commit().await?;
        self.get_assignment(principal, &request.session_id, &candidate.id)
            .await
    }

    pub(crate) async fn get_assignment(
        &self,
        principal: &PrincipalId,
        session_id: &SessionId,
        task_id: &UserTaskId,
    ) -> Result<AssignmentView, StoreError> {
        let row = self.agent_row(session_id, task_id).await?;
        let execution = agent_execution_from_row(&row, self.agent_runtime_ceilings())?;
        if &execution.task.principal != principal {
            return Err(StoreError::PrincipalMismatch);
        }
        let wake = sqlx::query(
            "SELECT deadline_at, next_wake_at, generation FROM assignment_wakes WHERE task_id = $1",
        )
        .bind(task_id.as_uuid())
        .fetch_optional(self.pool())
        .await?
        .ok_or(StoreError::UserTaskNotFound)?;
        let agent: CompiledAgent = serde_json::from_value(row.get("compiled_definition"))
            .map_err(|error| StoreError::InvalidData(error.to_string()))?;
        let mut observations = sqlx::query(
            "SELECT DISTINCT ON (condition) id, condition, generation, verdict, facts, observed_at \
             FROM observations WHERE task_id = $1 \
             ORDER BY condition, generation DESC, observed_at DESC",
        )
        .bind(task_id.as_uuid())
        .fetch_all(self.pool())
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

async fn lock_active_session(
    tx: &mut Transaction<'_, Postgres>,
    session_id: &SessionId,
    principal: &PrincipalId,
) -> Result<PolicyRevision, StoreError> {
    let session = sqlx::query(
        "SELECT principal, state, current_policy_revision FROM sessions WHERE id = $1 FOR UPDATE",
    )
    .bind(session_id.as_uuid())
    .fetch_optional(&mut **tx)
    .await?
    .ok_or(StoreError::SessionNotFound)?;
    if session.get::<String, _>("principal") != principal.as_str() {
        return Err(StoreError::PrincipalMismatch);
    }
    if session.get::<String, _>("state") != "active" {
        return Err(StoreError::SessionClosed);
    }
    Ok(PolicyRevision::new(nonnegative(
        session.get("current_policy_revision"),
        "policy revision",
    )?))
}

/// The stored assignment for this idempotency key, or a conflict when the request differs.
async fn replayed_assignment(
    tx: &mut Transaction<'_, Postgres>,
    request: &StartAssignment,
) -> Result<Option<UserTaskId>, StoreError> {
    let Some(row) = sqlx::query(
        "SELECT t.id, t.request_digest, d.version \
         FROM user_tasks t JOIN workflow_definitions d ON d.id = t.definition_id \
         WHERE t.session_id = $1 AND t.submission_idempotency_key = $2",
    )
    .bind(request.session_id.as_uuid())
    .bind(request.idempotency_key.as_str())
    .fetch_optional(&mut **tx)
    .await?
    else {
        return Ok(None);
    };
    let mut replay = request.clone();
    if replay.agent.version.is_none() {
        replay.agent.version =
            Some(u32::try_from(row.get::<i32, _>("version")).map_err(|_| {
                StoreError::InvalidData("definition version is malformed".to_owned())
            })?);
    }
    let digest = replay
        .request_digest()
        .map_err(|error| StoreError::InvalidUserTask(error.to_string()))?;
    if digest != row.get::<String, _>("request_digest") {
        return Err(StoreError::IdempotencyConflict);
    }
    Ok(Some(UserTaskId::new(row.get("id"))))
}

/// Resolves the selected agent and refuses any agent declared with `->`.
async fn resolve_assignment_agent(
    tx: &mut Transaction<'_, Postgres>,
    selector: &crate::AgentSelector,
) -> Result<(PublishedDefinition, CompiledAgent), StoreError> {
    let row = sqlx::query(
        "SELECT id, definition_kind, name, version, definition_hash, compiled_definition \
         FROM workflow_definitions \
         WHERE name = $1 AND definition_kind = 'agent' AND ($2::BIGINT IS NULL OR version = $2) \
         ORDER BY version DESC LIMIT 1",
    )
    .bind(&selector.name)
    .bind(selector.version.map(i64::from))
    .fetch_optional(&mut **tx)
    .await?;
    let Some(row) = row else {
        let other_kind_exists: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM workflow_definitions \
             WHERE name = $1 AND ($2::BIGINT IS NULL OR version = $2))",
        )
        .bind(&selector.name)
        .bind(selector.version.map(i64::from))
        .fetch_one(&mut **tx)
        .await?;
        return Err(if other_kind_exists {
            StoreError::AgentDefinitionRequired
        } else {
            StoreError::DefinitionNotFound
        });
    };
    let compiled: Value = row.get("compiled_definition");
    match compiled.get("dsl_version").and_then(Value::as_u64) {
        Some(version) if version == u64::from(CompiledAgent::DSL_VERSION) => {}
        Some(2) => return Err(StoreError::ScriptedAgentUnsupported),
        _ => {
            return Err(StoreError::InvalidData(
                "stored agent definition is malformed".to_owned(),
            ));
        }
    }
    let agent = serde_json::from_value(compiled)
        .map_err(|error| StoreError::InvalidData(error.to_string()))?;
    Ok((definition_from_row(&row)?, agent))
}

async fn insert_assignment(
    tx: &mut Transaction<'_, Postgres>,
    task: &AcceptedUserTask,
    agent: &CompiledAgent,
    request_digest: &str,
    idempotency_key: &crate::IdempotencyKey,
) -> Result<(), StoreError> {
    let to_json = |value: Result<Value, serde_json::Error>| {
        value.map_err(|error| StoreError::InvalidUserTask(error.to_string()))
    };
    sqlx::query(
        "INSERT INTO user_tasks \
         (id, session_id, principal, definition_id, submission_idempotency_key, \
          request_digest, target, preferences, state, operational_status, revision, started_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, 'running', 'waiting_for_event', 1, now())",
    )
    .bind(task.id.as_uuid())
    .bind(task.session_id.as_uuid())
    .bind(task.principal.as_str())
    .bind(task.definition.id)
    .bind(idempotency_key.as_str())
    .bind(request_digest)
    .bind(to_json(serde_json::to_value(&task.target))?)
    .bind(to_json(serde_json::to_value(&task.preferences))?)
    .execute(&mut **tx)
    .await?;
    sqlx::query(
        "INSERT INTO goal_contracts \
         (id, task_id, contract_version, objective, success_criteria, constraints, \
          blocked_when, contract_digest) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
    )
    .bind(uuid::Uuid::now_v7())
    .bind(task.id.as_uuid())
    .bind(i32::from(task.goal.version))
    .bind(&task.goal.objective)
    .bind(to_json(serde_json::to_value(&task.goal.success))?)
    .bind(to_json(serde_json::to_value(&task.goal.constraints))?)
    .bind(to_json(serde_json::to_value(&task.goal.blocked_when))?)
    .bind(&task.goal_digest)
    .execute(&mut **tx)
    .await?;
    sqlx::query("INSERT INTO goal_states (task_id, phase, revision) VALUES ($1, 'active', 0)")
        .bind(task.id.as_uuid())
        .execute(&mut **tx)
        .await?;
    sqlx::query(
        "INSERT INTO assignment_wakes (task_id, every_seconds, deadline_at, next_wake_at) \
         VALUES ($1, $2, now() + make_interval(secs => $3), now())",
    )
    .bind(task.id.as_uuid())
    .bind(to_i64(agent.wake_every_seconds, "wake interval")?)
    .bind(to_i64(agent.elapsed_seconds, "elapsed limit")? as f64)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

fn observation_from_row(row: &sqlx::postgres::PgRow) -> Result<ObservationView, StoreError> {
    let verdict = match row.get::<String, _>("verdict").as_str() {
        "satisfied" => Verdict::Satisfied,
        "unsatisfied" => Verdict::Unsatisfied,
        _ => {
            return Err(StoreError::InvalidData(
                "observation verdict is malformed".to_owned(),
            ));
        }
    };
    Ok(ObservationView {
        id: row.get("id"),
        generation: nonnegative(row.get("generation"), "observation generation")?,
        verdict,
        facts: row.get("facts"),
        observed_at: row.get("observed_at"),
    })
}

fn nonnegative(value: i64, what: &str) -> Result<u64, StoreError> {
    u64::try_from(value).map_err(|_| StoreError::InvalidData(format!("{what} is malformed")))
}

fn to_i64(value: u64, what: &str) -> Result<i64, StoreError> {
    i64::try_from(value).map_err(|_| StoreError::InvalidData(format!("{what} is malformed")))
}
