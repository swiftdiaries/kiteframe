use serde_json::{Value, json};
use sqlx::{PgConnection, Postgres, Row, Transaction};

use crate::controller::{
    AssignmentView, ConditionView, ListAssignments, ObservationView, Phase, StartAssignment,
    TickReport, Verdict, goal_contract, validate_input,
};
use crate::dsl::CompiledAgent;
use crate::{
    AcceptedUserTask, AgentLifecycleAction, AgentLifecycleAuthorizer, OperationalStatus,
    PolicyRevision, PrincipalId, PublishedDefinition, SessionId, TaskLifecycle, TaskPreferences,
    TaskTarget, UserTaskId,
};

use super::agent::{
    AGENT_ROW_SELECT, agent_execution_from_row, append_agent_task_event, operational_status,
    task_lifecycle, valid_reason_code,
};
use super::connector::current_context_routes;
use super::postgres::definition_from_row;
use super::{AgentTaskEventKind, PostgresStore, StoreError};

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
            return self.get_assignment(principal, &task_id).await;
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
            return self.get_assignment(principal, &task_id).await;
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
        self.get_assignment(principal, &candidate.id).await
    }

    /// Reads the principal's assignment by id alone, from any session or none. A stranger and
    /// an unknown id get the same `UserTaskNotFound`.
    pub(crate) async fn get_assignment(
        &self,
        principal: &PrincipalId,
        task_id: &UserTaskId,
    ) -> Result<AssignmentView, StoreError> {
        // One snapshot for every read: a tick that commits between two of them would otherwise
        // pair the task's phase with another generation's wake row.
        let mut tx = self.pool().begin().await?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
            .execute(&mut *tx)
            .await?;
        let view = self.read_assignment(&mut tx, principal, task_id).await?;
        tx.commit().await?;
        Ok(view)
    }

    /// One page of the principal's assignments, newest first. Every read runs in one
    /// repeatable-read snapshot, so the page never mixes states from before and after a tick.
    pub(crate) async fn list_assignments(
        &self,
        principal: &PrincipalId,
        request: &ListAssignments,
    ) -> Result<Vec<AssignmentView>, StoreError> {
        let (state, operational_status) = match request.phase.map(stored_phase) {
            Some((state, status)) => (Some(state), status),
            None => (None, None),
        };
        let mut tx = self.pool().begin().await?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
            .execute(&mut *tx)
            .await?;
        // Order by the stored start time, with the id breaking ties. Ids are minted before the
        // policy check, so they alone do not give start order. A `before` id that is not the
        // principal's assignment matches no row, so the page is empty.
        let task_ids: Vec<uuid::Uuid> = sqlx::query_scalar(
            "SELECT t.id FROM user_tasks t JOIN assignment_wakes w ON w.task_id = t.id \
             WHERE t.principal = $1 \
               AND ($2::UUID IS NULL OR (t.created_at, t.id) < \
                    (SELECT c.created_at, c.id FROM user_tasks c \
                     WHERE c.id = $2 AND c.principal = $1)) \
               AND ($3::TEXT IS NULL OR t.state = $3) \
               AND ($4::TEXT IS NULL OR t.operational_status = $4) \
             ORDER BY t.created_at DESC, t.id DESC LIMIT $5",
        )
        .bind(principal.as_str())
        .bind(request.before.as_ref().map(UserTaskId::as_uuid))
        .bind(state)
        .bind(operational_status)
        .bind(i64::from(request.limit))
        .fetch_all(&mut *tx)
        .await?;
        let mut page = Vec::with_capacity(task_ids.len());
        for task_id in task_ids {
            page.push(
                self.read_assignment(&mut tx, principal, &UserTaskId::new(task_id))
                    .await?,
            );
        }
        tx.commit().await?;
        Ok(page)
    }

    async fn read_assignment(
        &self,
        connection: &mut PgConnection,
        principal: &PrincipalId,
        task_id: &UserTaskId,
    ) -> Result<AssignmentView, StoreError> {
        // The principal is in the statement, so a stranger's read finds nothing to tell apart
        // from an unknown id.
        let row = sqlx::query(&format!(
            "{AGENT_ROW_SELECT} WHERE t.id = $1 AND t.principal = $2"
        ))
        .bind(task_id.as_uuid())
        .bind(principal.as_str())
        .fetch_optional(&mut *connection)
        .await?
        .ok_or(StoreError::UserTaskNotFound)?;
        let execution = agent_execution_from_row(&row, self.agent_runtime_ceilings())?;
        let wake = sqlx::query(
            "SELECT deadline_at, next_wake_at, generation FROM assignment_wakes WHERE task_id = $1",
        )
        .bind(task_id.as_uuid())
        .fetch_optional(&mut *connection)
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
        .fetch_all(&mut *connection)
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

    /// Claims due assignments in one transaction. Every time comes from the database clock.
    ///
    /// Statement order is the lock order: user tasks by id (skipping locked ones), their goal
    /// states, then their wake rows. The wake rows are read again, due condition included,
    /// after the locks are held: the first statement may have joined a wake row that another
    /// tick advanced and committed before this one locked the task, and without the re-read
    /// that wake would start a second generation.
    pub(crate) async fn tick_assignments(&self, limit: i64) -> Result<TickReport, StoreError> {
        if limit <= 0 {
            return Ok(TickReport::default());
        }
        let mut tx = self.pool().begin().await?;
        let task_ids: Vec<uuid::Uuid> = sqlx::query_scalar(
            "SELECT t.id FROM user_tasks t JOIN assignment_wakes w ON w.task_id = t.id \
             WHERE t.state = 'running' AND least(w.next_wake_at, w.deadline_at) <= now() \
             ORDER BY t.id LIMIT $1 FOR UPDATE OF t SKIP LOCKED",
        )
        .bind(limit)
        .fetch_all(&mut *tx)
        .await?;
        if task_ids.is_empty() {
            tx.commit().await?;
            return Ok(TickReport::default());
        }
        sqlx::query(
            "SELECT task_id FROM goal_states WHERE task_id = ANY($1) ORDER BY task_id FOR UPDATE",
        )
        .bind(&task_ids)
        .fetch_all(&mut *tx)
        .await?;
        let due = sqlx::query(
            "SELECT w.task_id, w.generation, w.deadline_at <= now() AS expired, \
                    t.operational_status, t.revision, g.revision AS goal_revision, \
                    (SELECT jsonb_array_length(c.success_criteria) FROM goal_contracts c \
                      WHERE c.task_id = w.task_id) \
                    - (SELECT count(*) FROM observations o \
                        WHERE o.task_id = w.task_id AND o.generation = w.generation) AS missing \
             FROM assignment_wakes w \
             JOIN user_tasks t ON t.id = w.task_id \
             LEFT JOIN goal_states g ON g.task_id = w.task_id \
             WHERE w.task_id = ANY($1) AND t.state = 'running' \
               AND least(w.next_wake_at, w.deadline_at) <= now() \
             ORDER BY w.task_id FOR UPDATE OF w",
        )
        .bind(&task_ids)
        .fetch_all(&mut *tx)
        .await?;

        // Each claim runs in its own savepoint. A malformed assignment rolls back only its own
        // claim and is reported after the others commit, so it cannot keep every assignment
        // in its batch from waking or expiring.
        let mut report = TickReport::default();
        let mut first_error = None;
        for row in &due {
            let mut claim = sqlx::Acquire::begin(&mut *tx).await?;
            match claim_due_assignment(&mut claim, row).await {
                Ok(Claimed::Woke) => {
                    claim.commit().await?;
                    report.woke += 1;
                }
                Ok(Claimed::Expired) => {
                    claim.commit().await?;
                    report.expired += 1;
                }
                Err(error) => {
                    claim.rollback().await?;
                    first_error.get_or_insert(error);
                }
            }
        }
        tx.commit().await?;
        match first_error {
            Some(error) => Err(error),
            None => Ok(report),
        }
    }

    /// Stops an assignment by id alone. The task row is locked without its session, so a stop
    /// never waits on session state; lock order is task, goal state, then wake row, as in the
    /// tick. A stranger and an unknown id get the same `UserTaskNotFound` and change nothing.
    pub(crate) async fn stop_assignment(
        &self,
        principal: &PrincipalId,
        task_id: &UserTaskId,
    ) -> Result<AssignmentView, StoreError> {
        let mut tx = self.pool().begin().await?;
        // The principal is in the locking statement, so a stranger's stop never locks, or waits
        // on, someone else's task.
        let task = sqlx::query(
            "SELECT state, revision FROM user_tasks \
             WHERE id = $1 AND principal = $2 FOR UPDATE",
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
        // A task without a wake row is not an assignment; this method does not reveal it.
        sqlx::query("SELECT task_id FROM assignment_wakes WHERE task_id = $1 FOR UPDATE")
            .bind(task_id.as_uuid())
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(StoreError::UserTaskNotFound)?;
        match task_lifecycle(&task.get::<String, _>("state"))? {
            TaskLifecycle::Accepted | TaskLifecycle::Running => {
                let task_revision = nonnegative(task.get("revision"), "user task revision")?
                    .checked_add(1)
                    .ok_or_else(|| {
                        StoreError::InvalidData("user task revision is malformed".into())
                    })?;
                sqlx::query(
                    "UPDATE user_tasks SET state = 'cancelled', operational_status = 'finished', \
                     revision = $1, cancellation_reason = $2, finished_at = CURRENT_TIMESTAMP, \
                     updated_at = CURRENT_TIMESTAMP WHERE id = $3",
                )
                .bind(to_i64(task_revision, "user task revision")?)
                .bind(ASSIGNMENT_STOPPED)
                .bind(task_id.as_uuid())
                .execute(&mut *tx)
                .await?;
                append_agent_task_event(
                    &mut tx,
                    task_id,
                    AgentTaskEventKind::TaskCancelled,
                    json!({"reason": ASSIGNMENT_STOPPED}),
                    task_revision,
                    nonnegative(goal_revision, "goal revision")?,
                )
                .await?;
            }
            TaskLifecycle::Succeeded | TaskLifecycle::Failed | TaskLifecycle::Cancelled => {}
        }
        tx.commit().await?;
        self.get_assignment(principal, task_id).await
    }
}

enum Claimed {
    Woke,
    Expired,
}

/// Wakes or expires one due assignment whose task, goal state and wake row this transaction
/// holds. A due deadline wins over a due wake.
async fn claim_due_assignment(
    tx: &mut Transaction<'_, Postgres>,
    row: &sqlx::postgres::PgRow,
) -> Result<Claimed, StoreError> {
    let task_id = UserTaskId::new(row.get("task_id"));
    let generation: i64 = row.get("generation");
    let task_revision = nonnegative(row.get("revision"), "user task revision")?
        .checked_add(1)
        .ok_or_else(|| StoreError::InvalidData("user task revision is malformed".into()))?;
    let goal_revision = nonnegative(
        row.get::<Option<i64>, _>("goal_revision")
            .ok_or_else(|| StoreError::InvalidData("goal state is absent".to_owned()))?,
        "goal revision",
    )?;
    // Only an Observing assignment has an open generation whose requests a wake or an
    // expiry abandons; a Sleeping one has judged or never opened its generation.
    let abandoned = match operational_status(&row.get::<String, _>("operational_status"))? {
        OperationalStatus::WaitingForContext => nonnegative(
            row.get::<Option<i64>, _>("missing")
                .ok_or_else(|| StoreError::InvalidData("goal contract is absent".to_owned()))?,
            "missing observation count",
        )?,
        OperationalStatus::WaitingForEvent => 0,
        OperationalStatus::NotStarted
        | OperationalStatus::Runnable
        | OperationalStatus::WaitingForHarness
        | OperationalStatus::WaitingForApproval
        | OperationalStatus::Paused
        | OperationalStatus::Blocked
        | OperationalStatus::Finished => {
            return Err(StoreError::InvalidData(
                "a running assignment is neither sleeping nor observing".to_owned(),
            ));
        }
    };
    if row.get::<bool, _>("expired") {
        sqlx::query(
            "UPDATE user_tasks SET state = 'failed', operational_status = 'finished', \
             revision = $1, failure = $2, finished_at = CURRENT_TIMESTAMP, \
             updated_at = CURRENT_TIMESTAMP WHERE id = $3",
        )
        .bind(to_i64(task_revision, "user task revision")?)
        .bind(json!({"code": ELAPSED_LIMIT_REACHED}))
        .bind(task_id.as_uuid())
        .execute(&mut **tx)
        .await?;
        append_agent_task_event(
            tx,
            &task_id,
            AgentTaskEventKind::AssignmentExpired,
            json!({
                "code": ELAPSED_LIMIT_REACHED,
                "generation": generation,
                "abandoned": abandoned,
            }),
            task_revision,
            goal_revision,
        )
        .await?;
        return Ok(Claimed::Expired);
    }
    let advanced: Option<i64> = sqlx::query_scalar(
        "UPDATE assignment_wakes SET generation = generation + 1, \
         next_wake_at = least(now() + every_seconds * interval '1 second', deadline_at) \
         WHERE task_id = $1 AND generation = $2 RETURNING generation",
    )
    .bind(task_id.as_uuid())
    .bind(generation)
    .fetch_optional(&mut **tx)
    .await?;
    // The wake row is locked and was just read, so a miss means the lock order broke.
    let Some(next_generation) = advanced else {
        return Err(StoreError::InvalidData(
            "assignment generation changed under its row lock".to_owned(),
        ));
    };
    sqlx::query(
        "UPDATE user_tasks SET operational_status = 'waiting_for_context', \
         revision = $1, updated_at = CURRENT_TIMESTAMP WHERE id = $2",
    )
    .bind(to_i64(task_revision, "user task revision")?)
    .bind(task_id.as_uuid())
    .execute(&mut **tx)
    .await?;
    append_agent_task_event(
        tx,
        &task_id,
        AgentTaskEventKind::ControllerWoke,
        json!({"generation": next_generation, "abandoned": abandoned}),
        task_revision,
        goal_revision,
    )
    .await?;
    Ok(Claimed::Woke)
}

/// Stored in `user_tasks.failure` and the `assignment.expired` event when the deadline passes.
const ELAPSED_LIMIT_REACHED: &str = "elapsed_limit_reached";
/// Stored in `user_tasks.cancellation_reason` and the `task.cancelled` event by a stop.
const ASSIGNMENT_STOPPED: &str = "assignment stopped";

/// The stored `user_tasks.state` and, for a running phase, `operational_status` of a phase:
/// the inverse of `Phase::from_stored`.
fn stored_phase(phase: Phase) -> (&'static str, Option<&'static str>) {
    match phase {
        Phase::Sleeping => ("running", Some("waiting_for_event")),
        Phase::Observing => ("running", Some("waiting_for_context")),
        Phase::Met => ("succeeded", None),
        Phase::Stopped => ("cancelled", None),
        Phase::Expired => ("failed", None),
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
