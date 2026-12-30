use std::sync::Arc;

use async_trait::async_trait;
use kiteframe::{
    AcceptedUserTask, AgentLifecycleAction, AgentLifecycleAuthorizer, AgentPolicyDecision,
    AgentSelector, Application, ApplicationCommand, ApplicationContext, ApplicationResult,
    AssignmentView, Controller, CreateSession, Engine, EngineConfig, IdempotencyKey,
    InProcessToolRegistry, OperationalStatus, PersistedAuthorizer, Phase, PostgresStore,
    PrincipalId, ProtocolAdapter, ProtocolError, PublishDefinition, SessionId, StartAssignment,
    StoreError, TaskLifecycle, TaskOwnerAuthorizer, TaskTarget, UserTaskId, V1Adapter, Verdict,
};
use kiteframe_ai::{ModelClient, ModelError, ModelRequest, ModelResponse};
use serde_json::{Value, json};
use sqlx::{PgPool, Row};
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

const CONDITIONS: [(&str, &str); 3] = [
    ("checks", "github.required_checks.v1"),
    ("merged", "github.pull_request_state.v1"),
    ("reviews", "github.unresolved_reviews.v1"),
];

struct UnusedModel;

#[async_trait]
impl ModelClient for UnusedModel {
    async fn respond(&self, _request: ModelRequest) -> Result<ModelResponse, ModelError> {
        Err(ModelError::Protocol(
            "assignments never call a model".to_owned(),
        ))
    }
}

struct DenyStart {
    store: Arc<PostgresStore>,
}

#[async_trait]
impl AgentLifecycleAuthorizer for DenyStart {
    async fn authorize(
        &self,
        _principal: &PrincipalId,
        task: &AcceptedUserTask,
        _action: AgentLifecycleAction,
    ) -> Result<AgentPolicyDecision, StoreError> {
        Ok(AgentPolicyDecision {
            allowed: false,
            policy_revision: self.store.policy_revision(task.session_id.clone()).await?,
            reason_code: "denied_by_test_policy".to_owned(),
        })
    }
}

/// Holds each start at authorization until two have arrived.
struct MeetAtAuthorization {
    barrier: tokio::sync::Barrier,
    inner: TaskOwnerAuthorizer,
}

#[async_trait]
impl AgentLifecycleAuthorizer for MeetAtAuthorization {
    async fn authorize(
        &self,
        principal: &PrincipalId,
        task: &AcceptedUserTask,
        action: AgentLifecycleAction,
    ) -> Result<AgentPolicyDecision, StoreError> {
        self.barrier.wait().await;
        self.inner.authorize(principal, task, action).await
    }
}

#[derive(Clone, Copy, Debug)]
enum Change {
    Policy,
    CloseSession,
}

/// Allows the start, then changes the session before the start can store anything.
struct ChangeDuringAuthorization {
    store: Arc<PostgresStore>,
    change: Change,
}

#[async_trait]
impl AgentLifecycleAuthorizer for ChangeDuringAuthorization {
    async fn authorize(
        &self,
        principal: &PrincipalId,
        task: &AcceptedUserTask,
        action: AgentLifecycleAction,
    ) -> Result<AgentPolicyDecision, StoreError> {
        let decision = TaskOwnerAuthorizer::new(self.store.clone())
            .authorize(principal, task, action)
            .await?;
        match self.change {
            Change::Policy => {
                sqlx::query(
                    "UPDATE sessions SET current_policy_revision = current_policy_revision + 1 \
                     WHERE id = $1",
                )
                .bind(task.session_id.as_uuid())
                .execute(self.store.pool())
                .await?;
            }
            Change::CloseSession => {
                self.store
                    .close_session_and_cancel_work(task.session_id.clone(), principal)
                    .await?;
            }
        }
        Ok(decision)
    }
}

struct World {
    store: Arc<PostgresStore>,
    application: Application,
}

impl World {
    async fn new() -> Self {
        let database_url =
            std::env::var("DATABASE_URL").expect("assignment tests need DATABASE_URL");
        let store = Arc::new(PostgresStore::connect(&database_url).await.expect("store"));
        let engine = Arc::new(Engine {
            store: store.clone(),
            model: Arc::new(UnusedModel),
            tools: Arc::new(InProcessToolRegistry::new()),
            authorizer: Arc::new(PersistedAuthorizer::new(store.clone())),
            config: EngineConfig::default(),
        });
        let application = Application::new(store.clone(), engine);
        Self { store, application }
    }

    fn pool(&self) -> &PgPool {
        self.store.pool()
    }

    async fn person(&self, label: &str) -> ApplicationContext {
        let principal = PrincipalId::new(format!("{label}-{}", Uuid::now_v7())).unwrap();
        let session = self
            .store
            .create_session(CreateSession {
                principal: principal.clone(),
                working_directory: "/assignment-start".to_owned(),
                retention_until: OffsetDateTime::now_utc() + Duration::days(1),
            })
            .await
            .expect("session");
        ApplicationContext {
            connection_principal: principal,
            session_id: Some(session.id),
        }
    }

    async fn call(
        &self,
        context: &ApplicationContext,
        method: &str,
        params: Value,
    ) -> Result<ApplicationResult, ProtocolError> {
        let command = V1Adapter::decode_extension(method, params)?;
        self.application.dispatch(context, command).await
    }

    async fn publish(&self, context: &ApplicationContext, source: String) -> u32 {
        let result = self
            .application
            .dispatch(
                context,
                ApplicationCommand::Publish(PublishDefinition {
                    expected_kind: None,
                    source,
                }),
            )
            .await
            .expect("publish");
        let ApplicationResult::Published(definition) = result else {
            panic!("expected a published definition");
        };
        definition.version
    }

    /// Registers one connector owned by the caller that can observe each evidence type.
    async fn register_routes(&self, context: &ApplicationContext, evidence_types: &[&str]) {
        self.register_subject_routes(
            context,
            evidence_types,
            json!({
                "pull_request": {"type": "integer"},
                "repository": {"type": "string"}
            }),
        )
        .await;
    }

    async fn register_subject_routes(
        &self,
        context: &ApplicationContext,
        evidence_types: &[&str],
        subject_properties: Value,
    ) {
        let required = subject_properties
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect::<Vec<_>>();
        let definitions = evidence_types
            .iter()
            .map(|evidence_type| {
                json!({
                    "evidenceType": evidence_type,
                    "subjectSchema": {
                        "type": "object",
                        "additionalProperties": false,
                        "required": required,
                        "properties": subject_properties
                    },
                    "artifactSchema": {
                        "type": "object",
                        "additionalProperties": false,
                        "required": ["state"],
                        "properties": {"state": {"type": "string"}}
                    }
                })
            })
            .collect::<Vec<_>>();
        self.call(
            context,
            "_kiteframe/connector/register",
            json!({
                "connectorId": format!("github-reader-{}", Uuid::now_v7().simple()),
                "idempotencyKey": "register",
                "configuration": {
                    "schemaVersion": 1,
                    "limits": {
                        "maxNormalizedEventBytes": 65536,
                        "maxRejectedMetadataBytes": 4096,
                        "maxContextRequestBytes": 16384,
                        "maxArtifactMetadataBytes": 16384,
                        "maxContextBundleBytes": 65536
                    },
                    "roles": [{
                        "kind": "context",
                        "roleId": "github-context",
                        "contextDefinitions": definitions
                    }],
                    "bindings": []
                }
            }),
        )
        .await
        .expect("register connector");
    }

    async fn start(
        &self,
        context: &ApplicationContext,
        agent: &str,
        input: Value,
        key: &str,
    ) -> Result<AssignmentView, ProtocolError> {
        self.call(
            context,
            "_kiteframe/assignment/start",
            json!({
                "sessionId": session(context).as_uuid(),
                "agent": {"name": agent},
                "input": input,
                "idempotencyKey": key,
            }),
        )
        .await
        .map(assignment)
    }

    async fn get(
        &self,
        context: &ApplicationContext,
        task_id: &UserTaskId,
    ) -> Result<AssignmentView, ProtocolError> {
        self.call(
            context,
            "_kiteframe/assignment/get",
            json!({"taskId": task_id.as_uuid()}),
        )
        .await
        .map(assignment)
    }

    /// Rows that a start writes, scoped to one session.
    async fn stored_rows(&self, context: &ApplicationContext) -> [i64; 5] {
        let row = sqlx::query(
            "SELECT \
               (SELECT count(*) FROM user_tasks WHERE session_id = $1) AS tasks, \
               (SELECT count(*) FROM goal_contracts g JOIN user_tasks t ON t.id = g.task_id \
                 WHERE t.session_id = $1) AS contracts, \
               (SELECT count(*) FROM goal_states g JOIN user_tasks t ON t.id = g.task_id \
                 WHERE t.session_id = $1) AS goals, \
               (SELECT count(*) FROM assignment_wakes w JOIN user_tasks t ON t.id = w.task_id \
                 WHERE t.session_id = $1) AS wakes, \
               (SELECT count(*) FROM agent_task_events e JOIN user_tasks t ON t.id = e.task_id \
                 WHERE t.session_id = $1) AS events",
        )
        .bind(session(context).as_uuid())
        .fetch_one(self.pool())
        .await
        .unwrap();
        ["tasks", "contracts", "goals", "wakes", "events"].map(|name| row.get(name))
    }
}

fn start_request(context: &ApplicationContext, agent: &str, key: &str) -> StartAssignment {
    StartAssignment {
        session_id: session(context).clone(),
        agent: AgentSelector {
            name: agent.to_owned(),
            version: None,
        },
        input: pull_request(),
        idempotency_key: IdempotencyKey::new(key).unwrap(),
    }
}

fn session(context: &ApplicationContext) -> &SessionId {
    context.session_id.as_ref().unwrap()
}

fn assignment(result: ApplicationResult) -> AssignmentView {
    let ApplicationResult::Assignment(view) = result else {
        panic!("expected an assignment view");
    };
    view
}

fn stable_code(error: &ProtocolError) -> &'static str {
    match error {
        ProtocolError::StableApplication { code, .. } => code,
        other => panic!("expected a stable application error, got {other:?}"),
    }
}

fn watch_pr(name: &str) -> String {
    std::fs::read_to_string("examples/watch_pr.kite")
        .unwrap()
        .replacen("agent watch_pr(", &format!("agent {name}("), 1)
}

fn unique_name(prefix: &str) -> String {
    format!("{prefix}_{}", Uuid::now_v7().simple())
}

fn pull_request() -> Value {
    json!({"repository": "acme/payments", "pull_request": 142})
}

async fn routed_owner(world: &World) -> (ApplicationContext, String) {
    let owner = world.person("assignment-owner").await;
    let agent = unique_name("watch_pr");
    world.publish(&owner, watch_pr(&agent)).await;
    world
        .register_routes(&owner, &CONDITIONS.map(|(_, evidence_type)| evidence_type))
        .await;
    (owner, agent)
}

#[tokio::test]
async fn start_sleeps_with_a_due_wake_and_a_deadline_at_start_plus_elapsed() {
    let world = World::new().await;
    let (owner, agent) = routed_owner(&world).await;

    let view = world
        .start(&owner, &agent, pull_request(), "start")
        .await
        .expect("start");
    let database_now: OffsetDateTime = sqlx::query_scalar("SELECT now()")
        .fetch_one(world.pool())
        .await
        .unwrap();
    let started_at: OffsetDateTime =
        sqlx::query_scalar("SELECT started_at FROM user_tasks WHERE id = $1")
            .bind(view.execution.task.id.as_uuid())
            .fetch_one(world.pool())
            .await
            .unwrap();

    assert_eq!(view.phase, Phase::Sleeping);
    assert_eq!(view.generation, 0);
    assert_eq!(view.execution.lifecycle, TaskLifecycle::Running);
    assert_eq!(
        view.execution.operational_status,
        OperationalStatus::WaitingForEvent
    );
    assert!(
        view.next_wake_at <= database_now,
        "first wake is due at start"
    );
    assert_eq!(view.next_wake_at, started_at);
    assert_eq!(view.deadline_at - started_at, Duration::days(7));
    assert_eq!(view.execution.task.created_at, started_at);
    assert_eq!(
        view.execution.task.target,
        TaskTarget::AgentInput {
            input: pull_request()
        }
    );
    assert_eq!(
        view.execution.runtime, None,
        "an assignment has no snapshot"
    );
    assert_eq!(
        view.conditions
            .iter()
            .map(|condition| (
                condition.condition.as_str(),
                condition.evidence_type.as_str()
            ))
            .collect::<Vec<_>>(),
        CONDITIONS.to_vec()
    );
    assert!(
        view.conditions
            .iter()
            .all(|condition| condition.last_observation.is_none())
    );

    let goal = &view.execution.task.goal;
    assert_eq!(
        goal.objective,
        format!("Every goal condition of `{agent}` is satisfied.")
    );
    assert_eq!(
        goal.success
            .iter()
            .map(|criterion| (
                criterion.id.as_str(),
                criterion.statement.as_str(),
                criterion.evidence.as_str()
            ))
            .collect::<Vec<_>>(),
        vec![
            (
                "checks",
                "`checks` is satisfied, according to `github.required_checks.v1`.",
                "github.required_checks.v1"
            ),
            (
                "merged",
                "`merged` is satisfied, according to `github.pull_request_state.v1`.",
                "github.pull_request_state.v1"
            ),
            (
                "reviews",
                "`reviews` is satisfied, according to `github.unresolved_reviews.v1`.",
                "github.unresolved_reviews.v1"
            ),
        ]
    );

    let read = world
        .get(&owner, &view.execution.task.id)
        .await
        .expect("owner reads the assignment");
    assert_eq!(read, view);

    let ApplicationResult::AgentEvents(events) = world
        .call(
            &owner,
            "_kiteframe/task/events",
            json!({
                "sessionId": session(&owner).as_uuid(),
                "taskId": view.execution.task.id.as_uuid(),
                "after": 0,
                "limit": 10,
            }),
        )
        .await
        .expect("events")
    else {
        panic!("expected events");
    };
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].kind.as_str(), "agent.started");
    assert_eq!(
        events[0].metadata["reason_code"],
        json!("authenticated_task_owner")
    );
    assert_eq!(events[0].metadata["policy_revision"], json!(0));
}

#[tokio::test]
async fn the_client_cannot_supply_a_goal() {
    let error = V1Adapter::decode_extension(
        "_kiteframe/assignment/start",
        json!({
            "sessionId": Uuid::now_v7(),
            "agent": {"name": "watch_pr"},
            "input": pull_request(),
            "goal": {"version": 1, "objective": "x", "success": [], "constraints": [], "blockedWhen": []},
            "idempotencyKey": "start",
        }),
    )
    .expect_err("a goal is derived, never supplied");
    assert!(matches!(error, ProtocolError::InvalidPayload(_)));
}

#[tokio::test]
async fn a_condition_without_exactly_one_route_fails_and_names_it() {
    let world = World::new().await;
    let owner = world.person("assignment-routes").await;
    let agent = unique_name("watch_pr");
    world.publish(&owner, watch_pr(&agent)).await;
    world
        .register_routes(
            &owner,
            &["github.required_checks.v1", "github.unresolved_reviews.v1"],
        )
        .await;

    let missing = world
        .start(&owner, &agent, pull_request(), "missing")
        .await
        .expect_err("`merged` has no route");
    assert_eq!(stable_code(&missing), "condition_route_missing");
    assert!(missing.to_string().contains("`merged`"), "{missing}");
    assert_eq!(world.stored_rows(&owner).await, [0; 5]);

    world
        .register_routes(
            &owner,
            &["github.required_checks.v1", "github.pull_request_state.v1"],
        )
        .await;
    let ambiguous = world
        .start(&owner, &agent, pull_request(), "ambiguous")
        .await
        .expect_err("`checks` has two routes");
    assert_eq!(stable_code(&ambiguous), "condition_route_ambiguous");
    assert!(ambiguous.to_string().contains("`checks`"), "{ambiguous}");
    assert_eq!(world.stored_rows(&owner).await, [0; 5]);

    let stranger = world.person("assignment-routes-stranger").await;
    world
        .register_routes(
            &stranger,
            &CONDITIONS.map(|(_, evidence_type)| evidence_type),
        )
        .await;
    let foreign = world
        .start(&stranger, &agent, pull_request(), "foreign")
        .await
        .expect("a stranger's own connector routes its own assignment");
    assert_eq!(foreign.phase, Phase::Sleeping);
    assert_eq!(world.stored_rows(&owner).await, [0; 5]);
}

#[tokio::test]
async fn a_route_must_accept_the_whole_input() {
    let world = World::new().await;
    let owner = world.person("assignment-subject").await;
    let agent = unique_name("watch_pr");
    world
        .publish(
            &owner,
            watch_pr(&agent).replacen(
                "pull_request: integer)",
                "pull_request: integer, label: string?)",
                1,
            ),
        )
        .await;
    world
        .register_routes(&owner, &CONDITIONS.map(|(_, evidence_type)| evidence_type))
        .await;

    let extra = json!({"repository": "acme/payments", "pull_request": 142, "label": "x"});
    let error = world
        .start(&owner, &agent, extra, "extra")
        .await
        .expect_err("no subject schema accepts `label`");
    assert_eq!(stable_code(&error), "condition_route_missing");

    let wrong_type = world
        .start(
            &owner,
            &agent,
            json!({"repository": "acme/payments", "pull_request": "142"}),
            "wrong-type",
        )
        .await
        .expect_err("input types are checked");
    assert!(matches!(wrong_type, ProtocolError::InvalidPayload(_)));
    assert_eq!(world.stored_rows(&owner).await, [0; 5]);

    world
        .start(&owner, &agent, pull_request(), "optional-omitted")
        .await
        .expect("an optional input may be omitted");
}

#[tokio::test]
async fn an_exact_replay_returns_the_same_assignment_and_a_changed_replay_conflicts() {
    let world = World::new().await;
    let (owner, agent) = routed_owner(&world).await;

    let first = world
        .start(&owner, &agent, pull_request(), "replay")
        .await
        .expect("start");
    let replay = world
        .start(&owner, &agent, pull_request(), "replay")
        .await
        .expect("exact replay");
    assert_eq!(replay, first);

    let pinned = world
        .call(
            &owner,
            "_kiteframe/assignment/start",
            json!({
                "sessionId": session(&owner).as_uuid(),
                "agent": {"name": agent, "version": first.execution.task.definition.version},
                "input": pull_request(),
                "idempotencyKey": "replay",
            }),
        )
        .await
        .map(assignment)
        .expect("naming the resolved version is the same request");
    assert_eq!(pinned, first);

    let changed = world
        .start(
            &owner,
            &agent,
            json!({"repository": "acme/payments", "pull_request": 143}),
            "replay",
        )
        .await
        .expect_err("a changed replay conflicts");
    assert_eq!(stable_code(&changed), "idempotency_conflict");
    assert_eq!(world.stored_rows(&owner).await, [1, 1, 1, 1, 1]);
}

#[tokio::test]
async fn simultaneous_identical_starts_create_one_assignment() {
    let world = World::new().await;
    let (owner, agent) = routed_owner(&world).await;
    // Both starts pass the first transaction before either reaches the second.
    let controller = Controller::new(
        world.store.clone(),
        Arc::new(MeetAtAuthorization {
            barrier: tokio::sync::Barrier::new(2),
            inner: TaskOwnerAuthorizer::new(world.store.clone()),
        }),
    );
    let start = || {
        controller.start(
            &owner.connection_principal,
            start_request(&owner, &agent, "simultaneous"),
        )
    };
    let (left, right) = tokio::time::timeout(std::time::Duration::from_secs(30), async {
        tokio::join!(start(), start())
    })
    .await
    .expect("both starts reach authorization");
    let (left, right) = (left.expect("left start"), right.expect("right start"));
    assert_eq!(left, right);
    assert_eq!(world.stored_rows(&owner).await, [1, 1, 1, 1, 1]);
}

#[tokio::test]
async fn a_change_during_authorization_stores_nothing() {
    for change in [Change::Policy, Change::CloseSession] {
        let world = World::new().await;
        let (owner, agent) = routed_owner(&world).await;
        let controller = Controller::new(
            world.store.clone(),
            Arc::new(ChangeDuringAuthorization {
                store: world.store.clone(),
                change,
            }),
        );
        let error = controller
            .start(
                &owner.connection_principal,
                start_request(&owner, &agent, "changed"),
            )
            .await
            .expect_err("the second transaction sees the change");
        match change {
            Change::Policy => assert!(
                matches!(error, StoreError::PolicyRevisionConflict),
                "{error:?}"
            ),
            Change::CloseSession => {
                assert!(matches!(error, StoreError::SessionClosed), "{error:?}");
            }
        }
        assert_eq!(world.stored_rows(&owner).await, [0; 5], "{change:?}");
    }
}

#[tokio::test]
async fn a_stranger_cannot_read_an_assignment() {
    let world = World::new().await;
    let (owner, agent) = routed_owner(&world).await;
    let view = world
        .start(&owner, &agent, pull_request(), "private")
        .await
        .expect("start");
    let task_id = &view.execution.task.id;
    let stranger = world.person("assignment-stranger").await;

    let own_session = world
        .get(&stranger, task_id)
        .await
        .expect_err("the task is not the stranger's");
    assert_eq!(stable_code(&own_session), "user_task_not_found");

    let borrowed_session = ApplicationContext {
        connection_principal: stranger.connection_principal.clone(),
        session_id: owner.session_id.clone(),
    };
    let borrowed = world
        .get(&borrowed_session, task_id)
        .await
        .expect_err("naming the owner's session does not make the task the stranger's");
    assert_eq!(stable_code(&borrowed), "user_task_not_found");

    let controller = Controller::new(
        world.store.clone(),
        Arc::new(TaskOwnerAuthorizer::new(world.store.clone())),
    );
    assert!(matches!(
        controller
            .get(&stranger.connection_principal, task_id.clone())
            .await,
        Err(StoreError::UserTaskNotFound)
    ));
}

#[tokio::test]
async fn a_version_two_agent_is_refused_and_stores_nothing() {
    let world = World::new().await;
    let owner = world.person("assignment-scripted").await;
    let agent = unique_name("babysit");
    world
        .publish(
            &owner,
            format!(
                r#"agent {agent}(repository: string, pull_request: integer) -> string {{
  entry inspect(repository = repository)
  events ["github.pull_request.changed.v1"]
  limits {{ steps: 20 active_execution_seconds: 30 elapsed_seconds: 60 }}
  task inspect(repository: string) -> string {{
    model reasoning
    prompt """Inspect the pull request."""
    tools []
    on finished(summary: string) {{ done summary }}
  }}
}}"#
            ),
        )
        .await;
    world
        .register_routes(&owner, &CONDITIONS.map(|(_, evidence_type)| evidence_type))
        .await;

    let error = world
        .start(&owner, &agent, pull_request(), "scripted")
        .await
        .expect_err("assignment/start refuses an agent declared with `->`");
    assert_eq!(stable_code(&error), "persistent_agent_required");
    assert_eq!(world.stored_rows(&owner).await, [0; 5]);
}

#[tokio::test]
async fn an_unauthorized_start_stores_nothing() {
    let world = World::new().await;
    let (owner, agent) = routed_owner(&world).await;

    let denied = Application::new(
        world.store.clone(),
        Arc::new(Engine {
            store: world.store.clone(),
            model: Arc::new(UnusedModel),
            tools: Arc::new(InProcessToolRegistry::new()),
            authorizer: Arc::new(PersistedAuthorizer::new(world.store.clone())),
            config: EngineConfig::default(),
        }),
    )
    .with_controller(Arc::new(Controller::new(
        world.store.clone(),
        Arc::new(DenyStart {
            store: world.store.clone(),
        }),
    )));
    let command = V1Adapter::decode_extension(
        "_kiteframe/assignment/start",
        json!({
            "sessionId": session(&owner).as_uuid(),
            "agent": {"name": agent},
            "input": pull_request(),
            "idempotencyKey": "denied",
        }),
    )
    .unwrap();
    let error = denied
        .dispatch(&owner, command)
        .await
        .expect_err("policy denies the start");
    assert_eq!(stable_code(&error), "agent_transition_invalid");
    assert_eq!(world.stored_rows(&owner).await, [0; 5]);

    let stranger = world.person("assignment-intruder").await;
    let borrowed_session = ApplicationContext {
        connection_principal: stranger.connection_principal,
        session_id: owner.session_id.clone(),
    };
    world
        .start(&borrowed_session, &agent, pull_request(), "intruder")
        .await
        .expect_err("a stranger cannot start in the owner's session");
    assert_eq!(world.stored_rows(&owner).await, [0; 5]);
}

#[tokio::test]
async fn task_submit_refuses_an_agent_input_target() {
    let world = World::new().await;
    let (owner, agent) = routed_owner(&world).await;
    let error = world
        .call(
            &owner,
            "_kiteframe/task/submit",
            json!({
                "sessionId": session(&owner).as_uuid(),
                "agent": {"name": agent},
                "target": {"type": "agent_input", "input": pull_request()},
                "preferences": {},
                "goal": {
                    "version": 1,
                    "objective": "Watch the pull request",
                    "success": [{"id": "merged", "statement": "Merged", "evidence": "github.pull_request_state.v1"}],
                    "constraints": [],
                    "blockedWhen": []
                },
                "idempotencyKey": "submit",
            }),
        )
        .await
        .expect_err("only assignment/start creates an agent_input target");
    assert!(matches!(error, ProtocolError::InvalidPayload(_)));
    assert_eq!(world.stored_rows(&owner).await, [0; 5]);
}

#[tokio::test]
async fn observation_rows_cannot_be_updated_or_deleted() {
    let world = World::new().await;
    let (owner, agent) = routed_owner(&world).await;
    let view = world
        .start(&owner, &agent, pull_request(), "observe")
        .await
        .expect("start");
    let route = sqlx::query(
        "SELECT d.connector_id, d.configuration_version, d.role_id \
         FROM context_definitions d \
         JOIN connector_configurations c ON c.connector_id = d.connector_id \
         WHERE c.owner_principal = $1 AND d.evidence_type = 'github.pull_request_state.v1'",
    )
    .bind(owner.connection_principal.as_str())
    .fetch_one(world.pool())
    .await
    .unwrap();
    let observation_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO observations \
         (id, task_id, generation, condition, evidence_type, connector_id, \
          configuration_version, context_role_id, verdict, facts, source_digest, \
          idempotency_key, request_digest) \
         VALUES ($1, $2, 1, 'merged', 'github.pull_request_state.v1', $3, $4, $5, \
                 'unsatisfied', '{\"state\": \"open\"}', 'sha256:source', 'observe-1', 'sha256:request')",
    )
    .bind(observation_id)
    .bind(view.execution.task.id.as_uuid())
    .bind(route.get::<String, _>("connector_id"))
    .bind(route.get::<i64, _>("configuration_version"))
    .bind(route.get::<String, _>("role_id"))
    .execute(world.pool())
    .await
    .expect("observations accept inserts");

    for statement in [
        "UPDATE observations SET verdict = 'satisfied' WHERE id = $1",
        "DELETE FROM observations WHERE id = $1",
    ] {
        let error = sqlx::query(statement)
            .bind(observation_id)
            .execute(world.pool())
            .await
            .expect_err(statement);
        let database_error = error.as_database_error().expect("database error");
        assert_eq!(
            database_error.code().as_deref(),
            Some("55000"),
            "{statement}"
        );
        assert!(
            database_error
                .message()
                .contains("observations are immutable")
        );
    }

    let read = world
        .get(&owner, &view.execution.task.id)
        .await
        .expect("get");
    let merged = read
        .conditions
        .iter()
        .find(|condition| condition.condition == "merged")
        .unwrap();
    let observation = merged.last_observation.as_ref().expect("the stored row");
    assert_eq!(observation.id, observation_id);
    assert_eq!(observation.generation, 1);
    assert_eq!(observation.verdict, Verdict::Unsatisfied);
    assert_eq!(observation.facts, json!({"state": "open"}));
}

#[tokio::test]
async fn a_number_input_reads_back_after_postgres_normalizes_it() {
    let world = World::new().await;
    let owner = world.person("assignment-number").await;
    let agent = unique_name("watch_ratio");
    world
        .publish(
            &owner,
            format!(
                "agent {agent}(ratio: number) {{\n  goal {{ healthy: \"service.slo.burn_rate.v1\" }}\n  wake every 10m\n  limits {{ elapsed: 1d }}\n}}\n"
            ),
        )
        .await;
    world
        .register_subject_routes(
            &owner,
            &["service.slo.burn_rate.v1"],
            json!({"ratio": {"type": "number"}}),
        )
        .await;

    for (key, raw) in [
        ("large", "1e19"),
        ("negative-zero", "-0.0"),
        ("scaled", "1.50"),
        ("exponent", "1E2"),
        ("beyond-u64", "123456789012345678901234567890"),
    ] {
        let input = json!({"ratio": serde_json::from_str::<Value>(raw).unwrap()});
        let started = world
            .start(&owner, &agent, input.clone(), key)
            .await
            .unwrap_or_else(|error| panic!("{raw}: {error}"));
        let read = world
            .get(&owner, &started.execution.task.id)
            .await
            .unwrap_or_else(|error| panic!("{raw}: {error}"));
        assert_eq!(read, started, "{raw}");
        let replay = world
            .start(&owner, &agent, input, key)
            .await
            .unwrap_or_else(|error| panic!("{raw} replay: {error}"));
        assert_eq!(replay.execution.task.id, started.execution.task.id, "{raw}");
    }
}

#[tokio::test]
async fn existing_task_methods_treat_an_assignment_safely() {
    let world = World::new().await;
    let (owner, agent) = routed_owner(&world).await;
    let view = world
        .start(&owner, &agent, pull_request(), "existing")
        .await
        .expect("start");
    let task_id = view.execution.task.id.clone();
    let ids = json!({"sessionId": session(&owner).as_uuid(), "taskId": task_id.as_uuid()});
    let mut revisions = ids.clone();
    revisions["expectedTaskRevision"] = json!(view.execution.task_revision);
    revisions["expectedGoalRevision"] = json!(view.execution.goal_revision);
    revisions["idempotencyKey"] = json!("existing");
    let mut pause = revisions.clone();
    pause["reason"] = json!("hold");

    for (method, params, code) in [
        ("_kiteframe/task/pause", pause, "agent_transition_invalid"),
        (
            "_kiteframe/task/resume",
            revisions.clone(),
            "agent_transition_invalid",
        ),
        (
            "_kiteframe/agent/start",
            revisions.clone(),
            "persistent_agent_unsupported",
        ),
    ] {
        let error = world.call(&owner, method, params).await.expect_err(method);
        assert_eq!(stable_code(&error), code, "{method}");
        assert_eq!(
            world.get(&owner, &task_id).await.expect("get"),
            view,
            "{method} changed the assignment"
        );
    }

    let ApplicationResult::AgentExecution(execution) = world
        .call(&owner, "_kiteframe/agent/get", ids)
        .await
        .expect("agent/get")
    else {
        panic!("expected an agent execution");
    };
    assert_eq!(execution, view.execution);

    let ApplicationResult::AgentExecution(cancelled) = world
        .call(&owner, "_kiteframe/task/cancel", revisions)
        .await
        .expect("task/cancel tolerates the missing snapshot")
    else {
        panic!("expected an agent execution");
    };
    assert_eq!(cancelled.lifecycle, TaskLifecycle::Cancelled);
    assert_eq!(
        world.get(&owner, &task_id).await.expect("get").phase,
        Phase::Stopped
    );
}

#[tokio::test]
async fn assignment_get_encodes_the_view() {
    let world = World::new().await;
    let (owner, agent) = routed_owner(&world).await;
    let view = world
        .start(&owner, &agent, pull_request(), "encode")
        .await
        .expect("start");
    let encoded = V1Adapter
        .encode_extension_result(
            "_kiteframe/assignment/get",
            ApplicationResult::Assignment(view.clone()),
        )
        .expect("encode");

    assert_eq!(encoded["phase"], json!("sleeping"));
    assert_eq!(encoded["generation"], json!(0));
    assert_eq!(encoded["nextWakeAt"], json!(view.next_wake_at.to_string()));
    assert_eq!(encoded["deadlineAt"], json!(view.deadline_at.to_string()));
    assert_eq!(
        encoded["execution"]["id"],
        json!(view.execution.task.id.as_uuid())
    );
    assert_eq!(
        encoded["execution"]["target"],
        json!({"type": "agent_input", "input": pull_request()})
    );
    assert_eq!(encoded["execution"]["runtime"], Value::Null);
    assert_eq!(
        encoded["conditions"],
        json!(
            CONDITIONS
                .map(|(condition, evidence_type)| json!({
                    "condition": condition,
                    "evidenceType": evidence_type,
                    "lastObservation": null,
                }))
                .to_vec()
        )
    );
}

#[tokio::test]
async fn a_version_beyond_any_stored_one_is_not_found() {
    let world = World::new().await;
    let (owner, agent) = routed_owner(&world).await;
    let error = world
        .call(
            &owner,
            "_kiteframe/assignment/start",
            json!({
                "sessionId": session(&owner).as_uuid(),
                "agent": {"name": agent, "version": u32::MAX},
                "input": pull_request(),
                "idempotencyKey": "beyond",
            }),
        )
        .await
        .expect_err("no stored version is that large");
    assert_eq!(stable_code(&error), "definition_not_found");
    assert_eq!(world.stored_rows(&owner).await, [0; 5]);
}

// Headless watch ticket 2, ac-6: a start still needs an active session of its principal, and a
// refused start stores nothing.
#[tokio::test]
async fn a_start_without_an_active_session_of_the_principal_stores_nothing() {
    let world = World::new().await;
    let (owner, agent) = routed_owner(&world).await;
    let stranger = world.person("assignment-start-stranger").await;
    let request = |key: &str| {
        json!({
            "sessionId": session(&owner).as_uuid(),
            "agent": {"name": agent},
            "input": pull_request(),
            "idempotencyKey": key,
        })
    };
    let start = |context: ApplicationContext, key: &'static str| {
        let world = &world;
        let params = request(key);
        async move {
            world
                .call(&context, "_kiteframe/assignment/start", params)
                .await
                .expect_err(key)
        }
    };

    let sessionless = ApplicationContext {
        connection_principal: owner.connection_principal.clone(),
        session_id: None,
    };
    assert!(matches!(
        start(sessionless.clone(), "no-session").await,
        ProtocolError::MissingSession
    ));
    assert!(matches!(
        start(stranger.clone(), "strangers-session").await,
        ProtocolError::SessionMismatch
    ));
    let borrowed = ApplicationContext {
        connection_principal: stranger.connection_principal.clone(),
        session_id: owner.session_id.clone(),
    };
    start(borrowed, "borrowed-session").await;
    let controller = Controller::new(
        world.store.clone(),
        Arc::new(TaskOwnerAuthorizer::new(world.store.clone())),
    );
    let error = controller
        .start(
            &stranger.connection_principal,
            start_request(&owner, &agent, "stranger-store"),
        )
        .await
        .expect_err("the store refuses another principal's session");
    assert!(matches!(error, StoreError::PrincipalMismatch), "{error:?}");
    assert_eq!(world.stored_rows(&owner).await, [0; 5]);

    world
        .store
        .close_session_and_cancel_work(session(&owner).clone(), &owner.connection_principal)
        .await
        .expect("close session");
    start(owner.clone(), "closed-session").await;
    let error = controller
        .start(
            &owner.connection_principal,
            start_request(&owner, &agent, "closed-store"),
        )
        .await
        .expect_err("the store refuses a closed session");
    assert!(matches!(error, StoreError::SessionClosed), "{error:?}");
    assert_eq!(world.stored_rows(&owner).await, [0; 5]);
    let principal_tasks: i64 =
        sqlx::query_scalar("SELECT count(*) FROM user_tasks WHERE principal = $1")
            .bind(owner.connection_principal.as_str())
            .fetch_one(world.pool())
            .await
            .unwrap();
    assert_eq!(principal_tasks, 0);
}
