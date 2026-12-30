//! Wakes, expiry and stop for assignments. Every test needs `DATABASE_URL` and fails without it.
//!
//! The tick claims every due assignment in the database, not only this test's, so every test
//! takes `serial()`: a neighbour's tick would otherwise claim an assignment that a race test
//! is holding. Assertions read durable state rather than a tick's report.

use std::sync::Arc;
use std::time::Duration as StdDuration;

use async_trait::async_trait;
use kiteframe::{
    AcceptedUserTask, AgentLifecycleAction, AgentLifecycleAuthorizer, AgentPolicyDecision,
    AgentSelector, Application, ApplicationCommand, ApplicationContext, ApplicationResult,
    AssignmentView, CloseSession, Controller, CreateSession, Engine, EngineConfig, IdempotencyKey,
    InProcessToolRegistry, ListAssignments, OperationalStatus, PersistedAuthorizer, Phase,
    PostgresStore, PrincipalId, ProtocolError, PublishDefinition, StartAssignment, TaskLifecycle,
    TaskOwnerAuthorizer, UserTaskId, V1Adapter,
};
use kiteframe_ai::{ModelClient, ModelError, ModelRequest, ModelResponse};
use serde_json::{Value, json};
use sqlx::{PgPool, Row};
use time::{Duration, OffsetDateTime};
use tokio::sync::{Mutex, MutexGuard};
use uuid::Uuid;

const EVIDENCE_TYPES: [&str; 3] = [
    "github.required_checks.v1",
    "github.pull_request_state.v1",
    "github.unresolved_reviews.v1",
];

static SERIAL: Mutex<()> = Mutex::const_new(());

async fn serial() -> MutexGuard<'static, ()> {
    SERIAL.lock().await
}

struct UnusedModel;

#[async_trait]
impl ModelClient for UnusedModel {
    async fn respond(&self, _request: ModelRequest) -> Result<ModelResponse, ModelError> {
        Err(ModelError::Protocol(
            "assignments never call a model".to_owned(),
        ))
    }
}

struct World {
    store: Arc<PostgresStore>,
    application: Application,
    application_name: String,
}

impl World {
    /// A new store and Application. Each has its own pool, tagged with a unique
    /// `application_name` so a test can wait until this world's connection is blocked.
    async fn new() -> Self {
        let database_url =
            std::env::var("DATABASE_URL").expect("controller wake tests need DATABASE_URL");
        let application_name = format!("wakes_{}", Uuid::now_v7().simple());
        let separator = if database_url.contains('?') { '&' } else { '?' };
        let store = Arc::new(
            PostgresStore::connect(&format!(
                "{database_url}{separator}application_name={application_name}"
            ))
            .await
            .expect("store"),
        );
        let engine = Arc::new(Engine {
            store: store.clone(),
            model: Arc::new(UnusedModel),
            tools: Arc::new(InProcessToolRegistry::new()),
            authorizer: Arc::new(PersistedAuthorizer::new(store.clone())),
            config: EngineConfig::default(),
        });
        let application = Application::new(store.clone(), engine);
        Self {
            store,
            application,
            application_name,
        }
    }

    fn pool(&self) -> &PgPool {
        self.store.pool()
    }

    fn controller(&self) -> Arc<Controller> {
        self.application.controller()
    }

    /// Ticks until nothing in the database is due, so this test's assignment is claimed even
    /// when earlier runs left other due assignments behind. Every claim moves a wake past now
    /// or ends the assignment, so a tick that keeps finding work is a bug.
    async fn tick_until_idle(&self) {
        let controller = self.controller();
        for _ in 0..100 {
            let report = controller.tick(256).await.expect("tick");
            if report.woke + report.expired == 0 {
                return;
            }
        }
        panic!("ticks kept claiming due assignments");
    }

    async fn person(&self, label: &str) -> ApplicationContext {
        let principal = PrincipalId::new(format!("{label}-{}", Uuid::now_v7())).unwrap();
        let session = self
            .store
            .create_session(CreateSession {
                principal: principal.clone(),
                working_directory: "/controller-wakes".to_owned(),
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

    /// Publishes `watch_pr` under a fresh name, routes its three conditions to a connector the
    /// owner registers, and starts it. The first wake is due at start.
    async fn started(&self) -> (ApplicationContext, AssignmentView) {
        let owner = self.person("wake-owner").await;
        let agent = self.routed(&owner).await;
        let view = self.start(&owner, &agent, "start").await;
        assert_eq!(view.phase, Phase::Sleeping);
        assert_eq!(view.generation, 0);
        (owner, view)
    }

    /// Publishes `watch_pr` under a fresh name and routes its three conditions to a connector
    /// the owner registers. Returns the agent's name.
    async fn routed(&self, owner: &ApplicationContext) -> String {
        let agent = format!("watch_pr_{}", Uuid::now_v7().simple());
        let source = std::fs::read_to_string("examples/watch_pr.kite")
            .unwrap()
            .replacen("agent watch_pr(", &format!("agent {agent}("), 1);
        self.application
            .dispatch(
                owner,
                ApplicationCommand::Publish(PublishDefinition {
                    expected_kind: None,
                    source,
                }),
            )
            .await
            .expect("publish");
        let definitions = EVIDENCE_TYPES
            .iter()
            .map(|evidence_type| {
                json!({
                    "evidenceType": evidence_type,
                    "subjectSchema": {
                        "type": "object",
                        "additionalProperties": false,
                        "required": ["pull_request", "repository"],
                        "properties": {
                            "pull_request": {"type": "integer"},
                            "repository": {"type": "string"}
                        }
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
            owner,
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
        agent
    }

    async fn start(&self, owner: &ApplicationContext, agent: &str, key: &str) -> AssignmentView {
        assignment(
            self.call(
                owner,
                "_kiteframe/assignment/start",
                json!({
                    "sessionId": owner.session_id.as_ref().unwrap().as_uuid(),
                    "agent": {"name": agent},
                    "input": {"repository": "acme/payments", "pull_request": 142},
                    "idempotencyKey": key,
                }),
            )
            .await
            .expect("start"),
        )
    }

    async fn get(&self, owner: &ApplicationContext, task_id: &UserTaskId) -> AssignmentView {
        self.read(owner, task_id).await.expect("get")
    }

    /// Sends the assignment id alone: `assignment/get` takes no session.
    async fn read(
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

    async fn list(
        &self,
        context: &ApplicationContext,
        params: Value,
    ) -> Result<Vec<AssignmentView>, ProtocolError> {
        match self
            .call(context, "_kiteframe/assignment/list", params)
            .await?
        {
            ApplicationResult::Assignments(views) => Ok(views),
            _ => panic!("expected a list of assignments"),
        }
    }

    /// A new session of the same principal.
    async fn another_session(&self, owner: &ApplicationContext) -> ApplicationContext {
        let session = self
            .store
            .create_session(CreateSession {
                principal: owner.connection_principal.clone(),
                working_directory: "/controller-wakes".to_owned(),
                retention_until: OffsetDateTime::now_utc() + Duration::days(1),
            })
            .await
            .expect("session");
        ApplicationContext {
            connection_principal: owner.connection_principal.clone(),
            session_id: Some(session.id),
        }
    }

    async fn close(&self, context: &ApplicationContext) {
        let result = self
            .application
            .dispatch(
                context,
                ApplicationCommand::CloseSession(CloseSession {
                    session_id: context.session_id.clone().unwrap(),
                }),
            )
            .await
            .expect("close session");
        assert!(matches!(result, ApplicationResult::Closed));
    }

    async fn stop(
        &self,
        context: &ApplicationContext,
        task_id: &UserTaskId,
    ) -> Result<AssignmentView, ProtocolError> {
        self.call(
            context,
            "_kiteframe/assignment/stop",
            json!({"taskId": task_id.as_uuid()}),
        )
        .await
        .map(assignment)
    }

    /// Runs `sql` against one assignment's wake row with the database clock.
    async fn set_wake(&self, task_id: &UserTaskId, sql: &str) {
        sqlx::query(&format!(
            "UPDATE assignment_wakes SET {sql} WHERE task_id = $1"
        ))
        .bind(task_id.as_uuid())
        .execute(self.pool())
        .await
        .expect("move the wake");
    }

    async fn events(&self, task_id: &UserTaskId) -> Vec<Event> {
        sqlx::query(
            "SELECT kind, metadata, created_at FROM agent_task_events \
             WHERE task_id = $1 ORDER BY sequence",
        )
        .bind(task_id.as_uuid())
        .fetch_all(self.pool())
        .await
        .unwrap()
        .into_iter()
        .map(|row| Event {
            kind: row.get("kind"),
            metadata: row.get("metadata"),
            created_at: row.get("created_at"),
        })
        .collect()
    }

    async fn generation(&self, task_id: &UserTaskId) -> i64 {
        sqlx::query_scalar("SELECT generation FROM assignment_wakes WHERE task_id = $1")
            .bind(task_id.as_uuid())
            .fetch_one(self.pool())
            .await
            .unwrap()
    }

    /// Every row a tick or a stop may write for one assignment.
    async fn durable_state(&self, task_id: &UserTaskId) -> Value {
        sqlx::query_scalar(
            "SELECT jsonb_build_object( \
               'task', (SELECT to_jsonb(t) FROM user_tasks t WHERE t.id = $1), \
               'goal', (SELECT to_jsonb(g) FROM goal_states g WHERE g.task_id = $1), \
               'wake', (SELECT to_jsonb(w) FROM assignment_wakes w WHERE w.task_id = $1), \
               'events', (SELECT count(*) FROM agent_task_events e WHERE e.task_id = $1))",
        )
        .bind(task_id.as_uuid())
        .fetch_one(self.pool())
        .await
        .unwrap()
    }

    /// Waits until a connection of this world is waiting on a row lock.
    async fn wait_until_blocked(&self, observer: &World) {
        tokio::time::timeout(StdDuration::from_secs(5), async {
            loop {
                let blocked: i64 = sqlx::query_scalar(
                    "SELECT count(*) FROM pg_stat_activity \
                     WHERE datname = current_database() AND application_name = $1 \
                       AND wait_event_type = 'Lock' AND cardinality(pg_blocking_pids(pid)) > 0",
                )
                .bind(&self.application_name)
                .fetch_one(observer.pool())
                .await
                .unwrap();
                if blocked > 0 {
                    return;
                }
                tokio::time::sleep(StdDuration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{} never waited on a row lock", self.application_name));
    }
}

#[derive(Debug)]
struct Event {
    kind: String,
    metadata: Value,
    created_at: OffsetDateTime,
}

fn kinds(events: &[Event]) -> Vec<&str> {
    events.iter().map(|event| event.kind.as_str()).collect()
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

// ac-1
#[tokio::test]
async fn two_concurrent_ticks_start_exactly_one_generation() {
    let _serial = serial().await;
    let world = World::new().await;
    let other = World::new().await;
    for _ in 0..5 {
        let (owner, view) = world.started().await;
        let task_id = &view.execution.task.id;

        let (left, right) = tokio::join!(world.tick_until_idle(), other.tick_until_idle());
        let ((), ()) = (left, right);

        let read = world.get(&owner, task_id).await;
        assert_eq!(read.phase, Phase::Observing);
        assert_eq!(read.generation, 1);
        assert_eq!(
            read.execution.operational_status,
            OperationalStatus::WaitingForContext
        );
        let events = world.events(task_id).await;
        assert_eq!(kinds(&events), ["agent.started", "controller.woke"]);
        assert_eq!(events[1].metadata, json!({"generation": 1, "abandoned": 0}));
    }
}

// ac-1, forced interleaving: the second tick runs while the first holds the assignment.
#[tokio::test]
async fn a_tick_skips_an_assignment_another_tick_holds() {
    let _serial = serial().await;
    let world = World::new().await;
    let first = World::new().await;
    let (owner, view) = world.started().await;
    let task_id = view.execution.task.id.clone();

    let mut hold = world.pool().begin().await.unwrap();
    sqlx::query("SELECT 1 FROM assignment_wakes WHERE task_id = $1 FOR UPDATE")
        .bind(task_id.as_uuid())
        .execute(&mut *hold)
        .await
        .unwrap();
    let first_controller = first.controller();
    let first_tick = tokio::spawn(async move { first_controller.tick(256).await });
    first.wait_until_blocked(&world).await;

    tokio::time::timeout(StdDuration::from_secs(5), world.tick_until_idle())
        .await
        .expect("the second tick must not wait for the held assignment");
    assert_eq!(
        world.generation(&task_id).await,
        0,
        "the second tick must skip the held assignment, not wait for it"
    );

    hold.rollback().await.unwrap();
    first_tick.await.unwrap().expect("first tick");
    world.tick_until_idle().await;
    let read = world.get(&owner, &task_id).await;
    assert_eq!((read.phase, read.generation), (Phase::Observing, 1));
    assert_eq!(
        kinds(&world.events(&task_id).await),
        ["agent.started", "controller.woke"]
    );
}

// ac-2
#[tokio::test]
async fn a_wake_100_intervals_late_starts_one_generation() {
    let _serial = serial().await;
    let world = World::new().await;
    let (owner, view) = world.started().await;
    let task_id = &view.execution.task.id;
    world
        .set_wake(
            task_id,
            "next_wake_at = now() - 100 * interval '15 minutes'",
        )
        .await;

    world.tick_until_idle().await;
    world.tick_until_idle().await;

    let read = world.get(&owner, task_id).await;
    assert_eq!((read.phase, read.generation), (Phase::Observing, 1));
    let events = world.events(task_id).await;
    assert_eq!(kinds(&events), ["agent.started", "controller.woke"]);
    // The event is written in the claiming transaction, so its time is that tick's now().
    assert_eq!(
        read.next_wake_at,
        events[1].created_at + Duration::minutes(15)
    );
    assert_eq!(
        read.deadline_at, view.deadline_at,
        "a wake never moves the deadline"
    );
}

// ac-2, the other side of least(now + every, deadline_at).
#[tokio::test]
async fn a_wake_never_schedules_past_the_deadline() {
    let _serial = serial().await;
    let world = World::new().await;
    let (owner, view) = world.started().await;
    let task_id = &view.execution.task.id;
    world
        .set_wake(
            task_id,
            "next_wake_at = now() - interval '1 hour', deadline_at = now() + interval '5 minutes'",
        )
        .await;
    let deadline_at: OffsetDateTime =
        sqlx::query_scalar("SELECT deadline_at FROM assignment_wakes WHERE task_id = $1")
            .bind(task_id.as_uuid())
            .fetch_one(world.pool())
            .await
            .unwrap();

    world.tick_until_idle().await;

    let read = world.get(&owner, task_id).await;
    assert_eq!((read.phase, read.generation), (Phase::Observing, 1));
    assert_eq!(read.next_wake_at, deadline_at);
    assert_eq!(read.deadline_at, deadline_at);
}

// ac-3
#[tokio::test]
async fn a_due_wake_supersedes_an_open_generation_and_counts_abandoned_requests() {
    let _serial = serial().await;
    let world = World::new().await;
    let (owner, view) = world.started().await;
    let task_id = &view.execution.task.id;
    world.tick_until_idle().await;

    // One of three conditions answered generation 1; two requests are still open.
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
    sqlx::query(
        "INSERT INTO observations \
         (id, task_id, generation, condition, evidence_type, connector_id, \
          configuration_version, context_role_id, verdict, facts, source_digest, \
          idempotency_key, request_digest) \
         VALUES ($1, $2, 1, 'merged', 'github.pull_request_state.v1', $3, $4, $5, \
                 'unsatisfied', '{\"state\": \"open\"}', 'sha256:source', 'merged-1', 'sha256:request')",
    )
    .bind(Uuid::now_v7())
    .bind(task_id.as_uuid())
    .bind(route.get::<String, _>("connector_id"))
    .bind(route.get::<i64, _>("configuration_version"))
    .bind(route.get::<String, _>("role_id"))
    .execute(world.pool())
    .await
    .unwrap();

    world.set_wake(task_id, "next_wake_at = now()").await;
    world.tick_until_idle().await;
    world.set_wake(task_id, "next_wake_at = now()").await;
    world.tick_until_idle().await;

    let read = world.get(&owner, task_id).await;
    assert_eq!((read.phase, read.generation), (Phase::Observing, 3));
    let woke = world
        .events(task_id)
        .await
        .into_iter()
        .filter(|event| event.kind == "controller.woke")
        .map(|event| event.metadata)
        .collect::<Vec<_>>();
    assert_eq!(
        woke,
        [
            json!({"generation": 1, "abandoned": 0}),
            json!({"generation": 2, "abandoned": 2}),
            json!({"generation": 3, "abandoned": 3}),
        ]
    );
}

// ac-4
#[tokio::test]
async fn an_assignment_past_its_deadline_expires_while_observations_are_missing() {
    let _serial = serial().await;
    let world = World::new().await;
    let (owner, view) = world.started().await;
    let task_id = &view.execution.task.id;
    world.tick_until_idle().await;
    // The wake is due too: the deadline wins and no generation starts.
    world
        .set_wake(
            task_id,
            "next_wake_at = now() - interval '1 minute', deadline_at = now() - interval '1 second'",
        )
        .await;

    world.tick_until_idle().await;

    let read = world.get(&owner, task_id).await;
    assert_eq!(read.phase, Phase::Expired);
    assert_eq!(read.generation, 1);
    assert_eq!(read.execution.lifecycle, TaskLifecycle::Failed);
    assert_eq!(
        read.execution.operational_status,
        OperationalStatus::Finished
    );
    assert!(
        read.conditions
            .iter()
            .all(|condition| condition.last_observation.is_none())
    );
    let stored = sqlx::query(
        "SELECT t.failure, t.finished_at IS NOT NULL AS finished, g.phase \
         FROM user_tasks t JOIN goal_states g ON g.task_id = t.id WHERE t.id = $1",
    )
    .bind(task_id.as_uuid())
    .fetch_one(world.pool())
    .await
    .unwrap();
    assert_eq!(
        stored.get::<Value, _>("failure"),
        json!({"code": "elapsed_limit_reached"})
    );
    assert!(stored.get::<bool, _>("finished"));
    assert_eq!(stored.get::<String, _>("phase"), "active");
    let events = world.events(task_id).await;
    assert_eq!(
        kinds(&events),
        ["agent.started", "controller.woke", "assignment.expired"]
    );
    assert_eq!(
        events[2].metadata,
        json!({"code": "elapsed_limit_reached", "generation": 1, "abandoned": 3})
    );
}

// ac-5, the tick holds the assignment first and the stop waits for it.
#[tokio::test]
async fn a_stop_that_waits_for_a_tick_ends_stopped() {
    let _serial = serial().await;
    let world = World::new().await;
    let ticker = World::new().await;
    let stopper = Arc::new(World::new().await);
    let (owner, view) = world.started().await;
    let task_id = view.execution.task.id.clone();

    let mut hold = world.pool().begin().await.unwrap();
    sqlx::query("SELECT 1 FROM assignment_wakes WHERE task_id = $1 FOR UPDATE")
        .bind(task_id.as_uuid())
        .execute(&mut *hold)
        .await
        .unwrap();
    let controller = ticker.controller();
    let tick = tokio::spawn(async move { controller.tick(256).await });
    ticker.wait_until_blocked(&world).await;
    let stop = {
        let stopper = stopper.clone();
        let owner = owner.clone();
        let task_id = task_id.clone();
        tokio::spawn(async move { stopper.stop(&owner, &task_id).await })
    };
    stopper.wait_until_blocked(&world).await;

    hold.rollback().await.unwrap();
    tick.await.unwrap().expect("tick");
    let stopped = stop.await.unwrap().expect("stop");

    assert_eq!(stopped.phase, Phase::Stopped);
    assert_eq!(stopped.generation, 1, "the tick committed before the stop");
    assert_eq!(
        kinds(&world.events(&task_id).await),
        ["agent.started", "controller.woke", "task.cancelled"]
    );
    world.tick_until_idle().await;
    assert_eq!(world.get(&owner, &task_id).await, stopped);
}

// ac-5, the stop holds the assignment first and the tick skips it.
#[tokio::test]
async fn a_tick_that_meets_a_stop_skips_and_the_stop_ends_stopped() {
    let _serial = serial().await;
    let world = World::new().await;
    let stopper = Arc::new(World::new().await);
    let (owner, view) = world.started().await;
    let task_id = view.execution.task.id.clone();

    let mut hold = world.pool().begin().await.unwrap();
    sqlx::query("SELECT 1 FROM goal_states WHERE task_id = $1 FOR UPDATE")
        .bind(task_id.as_uuid())
        .execute(&mut *hold)
        .await
        .unwrap();
    let stop = {
        let stopper = stopper.clone();
        let owner = owner.clone();
        let task_id = task_id.clone();
        tokio::spawn(async move { stopper.stop(&owner, &task_id).await })
    };
    stopper.wait_until_blocked(&world).await;

    tokio::time::timeout(StdDuration::from_secs(5), world.tick_until_idle())
        .await
        .expect("the tick must not wait for the stop");
    assert_eq!(world.generation(&task_id).await, 0);

    hold.rollback().await.unwrap();
    let stopped = stop.await.unwrap().expect("stop");
    assert_eq!((stopped.phase, stopped.generation), (Phase::Stopped, 0));
    world.tick_until_idle().await;
    assert_eq!(world.get(&owner, &task_id).await, stopped);
    assert_eq!(
        kinds(&world.events(&task_id).await),
        ["agent.started", "task.cancelled"]
    );
}

// ac-5, unforced races, a repeated stop, and the request shape.
#[tokio::test]
async fn a_stop_racing_a_tick_always_ends_stopped_and_takes_no_revision() {
    let _serial = serial().await;
    let world = World::new().await;
    let ticker = World::new().await;
    for _ in 0..10 {
        let (owner, view) = world.started().await;
        let task_id = &view.execution.task.id;
        let (stopped, ()) = tokio::join!(world.stop(&owner, task_id), ticker.tick_until_idle());
        let stopped = stopped.expect("stop");
        assert_eq!(stopped.phase, Phase::Stopped);
        ticker.tick_until_idle().await;
        assert_eq!(world.get(&owner, task_id).await, stopped);
    }

    let (owner, view) = world.started().await;
    let task_id = &view.execution.task.id;
    let error = world
        .call(
            &owner,
            "_kiteframe/assignment/stop",
            json!({
                "taskId": task_id.as_uuid(),
                "expectedTaskRevision": view.execution.task_revision,
            }),
        )
        .await
        .expect_err("stop takes no revision");
    assert!(
        matches!(error, ProtocolError::InvalidPayload(_)),
        "{error:?}"
    );

    // A stop needs no session: it authorizes the connection's principal.
    let sessionless = ApplicationContext {
        connection_principal: owner.connection_principal.clone(),
        session_id: None,
    };
    let stopped = world.stop(&sessionless, task_id).await.expect("stop");
    assert_eq!(stopped.phase, Phase::Stopped);
    assert_eq!(stopped.execution.lifecycle, TaskLifecycle::Cancelled);
    let state = world.durable_state(task_id).await;
    // The reason is stored, so its literal value is a contract.
    assert_eq!(
        state["task"]["cancellation_reason"],
        json!("assignment stopped")
    );
    let events = world.events(task_id).await;
    assert_eq!(events.last().unwrap().kind, "task.cancelled");
    assert_eq!(
        events.last().unwrap().metadata,
        json!({"reason": "assignment stopped"})
    );
    let again = world.stop(&owner, task_id).await.expect("stop again");
    assert_eq!(
        again, stopped,
        "stopping an ended assignment returns its view"
    );
    assert_eq!(world.durable_state(task_id).await, state);
}

// ac-6
#[tokio::test]
async fn later_ticks_leave_stopped_expired_and_met_assignments_unchanged() {
    let _serial = serial().await;
    let world = World::new().await;
    let (stopped_owner, stopped) = world.started().await;
    world
        .stop(&stopped_owner, &stopped.execution.task.id)
        .await
        .expect("stop");
    let (_, expired) = world.started().await;
    world
        .set_wake(&expired.execution.task.id, "deadline_at = now()")
        .await;
    world.tick_until_idle().await;
    let (_, met) = world.started().await;
    // Judging belongs to a later ticket; write Met as it will be stored.
    sqlx::query(
        "UPDATE user_tasks SET state = 'succeeded', operational_status = 'finished', \
         revision = revision + 1, finished_at = now() WHERE id = $1",
    )
    .bind(met.execution.task.id.as_uuid())
    .execute(world.pool())
    .await
    .unwrap();
    sqlx::query(
        "UPDATE goal_states SET phase = 'complete', revision = revision + 1 WHERE task_id = $1",
    )
    .bind(met.execution.task.id.as_uuid())
    .execute(world.pool())
    .await
    .unwrap();

    let ended = [
        (Phase::Stopped, stopped.execution.task.id),
        (Phase::Expired, expired.execution.task.id),
        (Phase::Met, met.execution.task.id),
    ];
    let mut before = Vec::new();
    for (_, task_id) in &ended {
        // Due in every sense, so only the lifecycle keeps the tick away.
        world
            .set_wake(
                task_id,
                "next_wake_at = now() - interval '1 day', deadline_at = now() - interval '1 hour'",
            )
            .await;
        before.push(world.durable_state(task_id).await);
    }
    world.tick_until_idle().await;
    world.tick_until_idle().await;

    for ((phase, task_id), before) in ended.iter().zip(before) {
        assert_eq!(world.durable_state(task_id).await, before, "{phase:?}");
        let lifecycle = world.durable_state(task_id).await["task"]["state"].clone();
        let expected = match phase {
            Phase::Stopped => "cancelled",
            Phase::Expired => "failed",
            Phase::Met => "succeeded",
            Phase::Sleeping | Phase::Observing => unreachable!("only ended phases are listed"),
        };
        assert_eq!(lifecycle, json!(expected), "{phase:?}");
    }
}

// A malformed running assignment fails its own claim, not the claims of the others in its batch.
#[tokio::test]
async fn a_malformed_assignment_does_not_stop_others_from_waking() {
    let _serial = serial().await;
    let world = World::new().await;
    let (_, malformed) = world.started().await;
    let (owner, healthy) = world.started().await;
    let malformed_id = malformed.execution.task.id.clone();
    sqlx::query("UPDATE user_tasks SET operational_status = 'paused' WHERE id = $1")
        .bind(malformed_id.as_uuid())
        .execute(world.pool())
        .await
        .unwrap();

    // Earlier runs may leave due assignments behind, so tick until the healthy one is claimed.
    let mut results = Vec::new();
    for _ in 0..100 {
        results.push(world.controller().tick(256).await);
        if world.generation(&healthy.execution.task.id).await > 0 {
            break;
        }
    }
    // Leave nothing that would fail the ticks of later tests.
    sqlx::query(
        "UPDATE user_tasks SET state = 'cancelled', operational_status = 'finished' WHERE id = $1",
    )
    .bind(malformed_id.as_uuid())
    .execute(world.pool())
    .await
    .unwrap();

    assert!(
        results
            .iter()
            .all(|result| matches!(result, Err(kiteframe::StoreError::InvalidData(_)))),
        "every tick reports the malformed assignment: {results:?}"
    );
    let read = world.get(&owner, &healthy.execution.task.id).await;
    assert_eq!((read.phase, read.generation), (Phase::Observing, 1));
    assert_eq!(world.generation(&malformed_id).await, 0);
}

// A view is one snapshot: every tick bumps the task revision and the generation together, so a
// read that pairs the task row and the wake row from different ticks breaks the invariant.
#[tokio::test]
async fn a_view_read_during_ticks_is_one_snapshot() {
    let _serial = serial().await;
    let world = World::new().await;
    let ticker = World::new().await;
    let (owner, view) = world.started().await;
    let task_id = view.execution.task.id.clone();
    let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let writer = {
        let done = done.clone();
        let task_id = task_id.clone();
        tokio::spawn(async move {
            let controller = ticker.controller();
            while !done.load(std::sync::atomic::Ordering::Relaxed) {
                ticker.set_wake(&task_id, "next_wake_at = now()").await;
                controller.tick(256).await.expect("tick");
            }
        })
    };

    let mut checked = 0;
    while checked < 1_000 {
        let read = world.get(&owner, &task_id).await;
        assert_eq!(
            read.execution.task_revision,
            read.generation + 1,
            "the task row and the wake row come from different ticks: {:?} at generation {}",
            read.phase,
            read.generation
        );
        assert_eq!(read.phase == Phase::Observing, read.generation > 0);
        checked += 1;
    }
    done.store(true, std::sync::atomic::Ordering::Relaxed);
    writer.await.unwrap();
    assert!(
        world.generation(&task_id).await > 10,
        "the writer must tick while the reads run"
    );
}

// ac-7
#[tokio::test]
async fn a_strangers_stop_is_refused_like_an_unknown_assignment() {
    let _serial = serial().await;
    let world = World::new().await;
    let (owner, view) = world.started().await;
    let task_id = &view.execution.task.id;
    let stranger = world.person("wake-stranger").await;
    let before = world.durable_state(task_id).await;

    let foreign = world
        .stop(&stranger, task_id)
        .await
        .expect_err("a stranger cannot stop the assignment");
    let unknown = world
        .stop(&stranger, &UserTaskId::new(Uuid::now_v7()))
        .await
        .expect_err("an unknown assignment cannot be stopped");

    assert_eq!(stable_code(&foreign), "user_task_not_found");
    assert_eq!(stable_code(&foreign), stable_code(&unknown));
    assert_eq!(world.durable_state(task_id).await, before);
    assert_eq!(world.get(&owner, task_id).await, view);

    // While the owner's side holds the task, a stranger's stop neither waits nor locks it.
    let mut hold = world.pool().begin().await.unwrap();
    sqlx::query("SELECT 1 FROM user_tasks WHERE id = $1 FOR UPDATE")
        .bind(task_id.as_uuid())
        .execute(&mut *hold)
        .await
        .unwrap();
    let held = tokio::time::timeout(StdDuration::from_secs(5), world.stop(&stranger, task_id))
        .await
        .expect("a stranger's stop must not wait on the owner's task")
        .expect_err("a stranger cannot stop the assignment");
    assert_eq!(stable_code(&held), "user_task_not_found");
    hold.rollback().await.unwrap();
}

// ac-8
#[tokio::test]
async fn a_new_application_keeps_waking_an_assignment_an_earlier_one_started() {
    let _serial = serial().await;
    let earlier = World::new().await;
    let (owner, view) = earlier.started().await;
    let task_id = view.execution.task.id.clone();
    earlier.store.pool().close().await;
    drop(earlier);

    let later = World::new().await;
    later.tick_until_idle().await;
    let read = later.get(&owner, &task_id).await;
    assert_eq!((read.phase, read.generation), (Phase::Observing, 1));

    later.set_wake(&task_id, "next_wake_at = now()").await;
    later.tick_until_idle().await;
    assert_eq!(later.get(&owner, &task_id).await.generation, 2);
}

// Ticket 2: an assignment belongs to its principal, not to the session that started it.

// ticket 2, ac-1
#[tokio::test]
async fn closing_the_starting_session_leaves_the_assignment_running_and_waking() {
    let _serial = serial().await;
    let world = World::new().await;
    let (owner, view) = world.started().await;
    let task_id = &view.execution.task.id;
    let before = world.durable_state(task_id).await;

    world.close(&owner).await;

    assert_eq!(world.durable_state(task_id).await, before);
    assert_eq!(kinds(&world.events(task_id).await), ["agent.started"]);
    let later = world.another_session(&owner).await;
    assert_eq!(world.get(&later, task_id).await, view);

    world.tick_until_idle().await;
    let read = world.get(&later, task_id).await;
    assert_eq!((read.phase, read.generation), (Phase::Observing, 1));
    world.set_wake(task_id, "next_wake_at = now()").await;
    world.tick_until_idle().await;
    assert_eq!(world.get(&later, task_id).await.generation, 2);
    assert_eq!(
        kinds(&world.events(task_id).await),
        ["agent.started", "controller.woke", "controller.woke"]
    );
}

// ticket 2, ac-2: the same close still cancels the session's old-form task.
#[tokio::test]
async fn closing_a_session_cancels_its_old_form_task_and_spares_its_assignment() {
    let _serial = serial().await;
    let world = World::new().await;
    let (owner, view) = world.started().await;
    let task_id = &view.execution.task.id;
    let babysit = format!("babysit_pr_{}", Uuid::now_v7().simple());
    world
        .application
        .dispatch(
            &owner,
            ApplicationCommand::Publish(PublishDefinition {
                expected_kind: None,
                source: format!(
                    r#"agent {babysit}(repository: string, pull_request: integer) -> string {{
  entry inspect(repository = repository, pull_request = pull_request)
  limits {{
    steps: 100
    model_turns_per_task: 10
    tool_calls_per_response: 4
    parallel_branches: 4
    response_item_bytes: 16384
    active_execution_seconds: 60
    elapsed_seconds: 600
  }}
  task inspect(repository: string, pull_request: integer) -> string {{
    model reasoning
    prompt """Inspect the pull request."""
    tools []
    on ok(answer: string) {{ done answer }}
  }}
}}"#
                ),
            }),
        )
        .await
        .expect("publish babysit_pr");
    let mut submit: Value =
        serde_json::from_str(include_str!("fixtures/task/babysit_pr.submit.json")).unwrap();
    submit["sessionId"] = json!(owner.session_id.as_ref().unwrap().as_uuid());
    submit["agent"] = json!({"name": babysit});
    let ApplicationResult::Task(old_form) = world
        .call(&owner, "_kiteframe/task/submit", submit)
        .await
        .expect("submit an old-form task")
    else {
        panic!("expected an accepted task");
    };
    let before = world.durable_state(task_id).await;

    world.close(&owner).await;

    let old_state = world.durable_state(&old_form.id).await;
    assert_eq!(old_state["task"]["state"], json!("cancelled"));
    assert_eq!(
        old_state["task"]["cancellation_reason"],
        json!("session closed")
    );
    let old_events = world.events(&old_form.id).await;
    assert_eq!(
        kinds(&old_events).last(),
        Some(&"task.cancelled"),
        "{old_events:?}"
    );
    assert_eq!(
        old_events.last().unwrap().metadata,
        json!({"reason": "session closed"})
    );
    assert_eq!(world.durable_state(task_id).await, before);
}

// ticket 2, ac-3
#[tokio::test]
async fn get_and_stop_reach_an_assignment_after_its_session_closes_and_expires() {
    let _serial = serial().await;
    let world = World::new().await;
    let (owner, view) = world.started().await;
    let task_id = &view.execution.task.id;
    let other = world.another_session(&owner).await;
    let sessionless = ApplicationContext {
        connection_principal: owner.connection_principal.clone(),
        session_id: None,
    };
    assert_eq!(world.get(&other, task_id).await, view);
    assert_eq!(world.get(&sessionless, task_id).await, view);

    world.close(&owner).await;
    assert_eq!(world.get(&owner, task_id).await, view);
    assert_eq!(world.get(&other, task_id).await, view);

    sqlx::query("UPDATE sessions SET retention_until = now() - interval '1 day' WHERE id = $1")
        .bind(owner.session_id.as_ref().unwrap().as_uuid())
        .execute(world.pool())
        .await
        .unwrap();
    // The starting session no longer binds any session-scoped method.
    world
        .call(
            &owner,
            "_kiteframe/agent/get",
            json!({
                "sessionId": owner.session_id.as_ref().unwrap().as_uuid(),
                "taskId": task_id.as_uuid(),
            }),
        )
        .await
        .expect_err("a closed, expired session binds nothing");
    assert_eq!(world.get(&owner, task_id).await, view);
    assert_eq!(world.get(&sessionless, task_id).await, view);

    let stopped = world.stop(&owner, task_id).await.expect("stop");
    assert_eq!(stopped.phase, Phase::Stopped);
    assert_eq!(world.get(&sessionless, task_id).await, stopped);
    assert_eq!(world.get(&other, task_id).await, stopped);
}

// ticket 2, ac-4
#[tokio::test]
async fn list_pages_the_principals_assignments_newest_first_by_phase() {
    let _serial = serial().await;
    let world = World::new().await;
    let owner = world.person("list-owner").await;
    let agent = world.routed(&owner).await;
    let mut started = Vec::new();
    for key in ["met", "stopped", "expired", "observing"] {
        started.push(world.start(&owner, &agent, key).await.execution.task.id);
    }
    let [met, stopped, expired, observing] = <[UserTaskId; 4]>::try_from(started).unwrap();
    world.tick_until_idle().await;
    world.stop(&owner, &stopped).await.expect("stop");
    world.set_wake(&expired, "deadline_at = now()").await;
    world.tick_until_idle().await;
    // Judging belongs to a later ticket; write Met as it will be stored.
    sqlx::query(
        "UPDATE user_tasks SET state = 'succeeded', operational_status = 'finished', \
         revision = revision + 1, finished_at = now() WHERE id = $1",
    )
    .bind(met.as_uuid())
    .execute(world.pool())
    .await
    .unwrap();
    let sleeping = world
        .start(&owner, &agent, "sleeping")
        .await
        .execution
        .task
        .id;
    let newest_first = [&sleeping, &observing, &expired, &stopped, &met];
    let ids = |views: &[AssignmentView]| {
        views
            .iter()
            .map(|view| view.execution.task.id.clone())
            .collect::<Vec<_>>()
    };

    let all = world
        .list(&owner, json!({"limit": 100}))
        .await
        .expect("list");
    assert_eq!(ids(&all), newest_first.map(Clone::clone));
    for view in &all {
        assert_eq!(
            &world.get(&owner, &view.execution.task.id).await,
            view,
            "a listed assignment reads back as get returns it"
        );
    }
    for (phase, name, task_id) in [
        (Phase::Sleeping, "sleeping", &sleeping),
        (Phase::Observing, "observing", &observing),
        (Phase::Met, "met", &met),
        (Phase::Stopped, "stopped", &stopped),
        (Phase::Expired, "expired", &expired),
    ] {
        let page = world
            .list(&owner, json!({"phase": name, "limit": 100}))
            .await
            .expect("list a phase");
        assert_eq!(ids(&page), std::slice::from_ref(task_id), "{name}");
        assert_eq!(page[0].phase, phase, "{name}");
    }

    let mut pages = Vec::new();
    let mut before = None::<UserTaskId>;
    loop {
        let mut params = json!({"limit": 2});
        if let Some(before) = &before {
            params["before"] = json!(before.as_uuid());
        }
        let page = ids(&world.list(&owner, params).await.expect("page"));
        if page.is_empty() {
            break;
        }
        assert!(page.len() <= 2);
        before = page.last().cloned();
        pages.push(page);
    }
    assert_eq!(
        pages,
        [
            vec![sleeping.clone(), observing.clone()],
            vec![expired.clone(), stopped.clone()],
            vec![met.clone()],
        ]
    );

    let sessionless = ApplicationContext {
        connection_principal: owner.connection_principal.clone(),
        session_id: None,
    };
    world.close(&owner).await;
    let later = world.list(&sessionless, json!({"limit": 100})).await;
    assert_eq!(ids(&later.expect("list without a session")).len(), 5);
    for limit in [0, ListAssignments::MAX_LIMIT + 1] {
        let error = world
            .list(&sessionless, json!({"limit": limit}))
            .await
            .expect_err("the page size is bounded");
        assert!(
            matches!(error, ProtocolError::InvalidPayload(_)),
            "{error:?}"
        );
    }
    let error = world
        .list(&sessionless, json!({"phase": "running", "limit": 1}))
        .await
        .expect_err("an unknown phase is refused");
    assert!(
        matches!(error, ProtocolError::InvalidPayload(_)),
        "{error:?}"
    );
}

// ticket 2, ac-5
#[tokio::test]
async fn a_stranger_lists_nothing_and_reads_like_an_unknown_assignment() {
    let _serial = serial().await;
    let world = World::new().await;
    let (owner, view) = world.started().await;
    let task_id = &view.execution.task.id;
    let stranger = world.person("list-stranger").await;
    let borrowed = ApplicationContext {
        connection_principal: stranger.connection_principal.clone(),
        session_id: owner.session_id.clone(),
    };

    for context in [&stranger, &borrowed] {
        assert_eq!(
            world.list(context, json!({"limit": 100})).await.unwrap(),
            []
        );
        let before_newer = json!({"limit": 100, "before": Uuid::now_v7()});
        assert_eq!(world.list(context, before_newer).await.unwrap(), []);
        let foreign = world
            .read(context, task_id)
            .await
            .expect_err("a stranger cannot read the assignment");
        let unknown = world
            .read(context, &UserTaskId::new(Uuid::now_v7()))
            .await
            .expect_err("an unknown assignment cannot be read");
        assert_eq!(stable_code(&foreign), "user_task_not_found");
        assert_eq!(stable_code(&foreign), stable_code(&unknown));
    }
    assert_eq!(world.get(&owner, task_id).await, view);
}

/// Holds a start inside its policy check until the test lets it go.
struct HeldAuthorizer {
    inner: TaskOwnerAuthorizer,
    held: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}

#[async_trait]
impl AgentLifecycleAuthorizer for HeldAuthorizer {
    async fn authorize(
        &self,
        principal: &PrincipalId,
        task: &AcceptedUserTask,
        action: AgentLifecycleAction,
    ) -> Result<AgentPolicyDecision, kiteframe::StoreError> {
        self.held.notify_one();
        self.release.notified().await;
        self.inner.authorize(principal, task, action).await
    }
}

// ticket 2, ac-4: an assignment's id is minted before its policy check, so a start that waits
// there holds a smaller id than a start that finishes first. The list follows start order.
#[tokio::test]
async fn list_follows_start_order_when_ids_do_not() {
    let _serial = serial().await;
    let world = World::new().await;
    let owner = world.person("list-order").await;
    let agent = world.routed(&owner).await;
    let held = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let slow = Controller::new(
        world.store.clone(),
        Arc::new(HeldAuthorizer {
            inner: TaskOwnerAuthorizer::new(world.store.clone()),
            held: held.clone(),
            release: release.clone(),
        }),
    );
    let request = |key: &str| StartAssignment {
        session_id: owner.session_id.clone().unwrap(),
        agent: AgentSelector {
            name: agent.clone(),
            version: None,
        },
        input: json!({"repository": "acme/payments", "pull_request": 142}),
        idempotency_key: IdempotencyKey::new(key).unwrap(),
    };
    let principal = owner.connection_principal.clone();
    let slow_request = request("slow");
    let slow_start = async move { slow.start(&principal, slow_request).await };
    let fast_start = async {
        held.notified().await;
        let fast = world.start(&owner, &agent, "fast").await;
        release.notify_one();
        fast
    };
    let (slow, fast) = tokio::join!(slow_start, fast_start);
    let slow = slow.expect("held start").execution.task.id;
    let fast = fast.execution.task.id;
    assert!(
        slow.as_uuid() < fast.as_uuid(),
        "the held start minted its id first"
    );

    let listed = world
        .list(&owner, json!({"limit": 100}))
        .await
        .expect("list")
        .into_iter()
        .map(|view| view.execution.task.id)
        .collect::<Vec<_>>();
    assert_eq!(listed, [slow.clone(), fast.clone()]);
    let after_slow = world
        .list(&owner, json!({"limit": 100, "before": slow.as_uuid()}))
        .await
        .expect("page after the newest");
    assert_eq!(after_slow.len(), 1);
    assert_eq!(after_slow[0].execution.task.id, fast);
}
