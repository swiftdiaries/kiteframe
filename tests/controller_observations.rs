//! Observation requests, records and the controller's judgement. Every test needs
//! `DATABASE_URL` and fails without it.
//!
//! The tick claims every due assignment in the database, so every test takes `serial()`, as in
//! `tests/controller_wakes.rs`. Records go through `Application::dispatch`, like a connector
//! host's; SQL only moves the wake clock and reads durable state.

use std::sync::Arc;
use std::time::Duration as StdDuration;

use async_trait::async_trait;
use kiteframe::{
    Application, ApplicationCommand, ApplicationContext, ApplicationResult, AssignmentView,
    Controller, CreateSession, Engine, EngineConfig, GoalPhase, InProcessToolRegistry,
    ObservationRequest, PersistedAuthorizer, Phase, PostgresStore, PrincipalId, ProtocolError,
    PublishDefinition, TaskLifecycle, TaskOwnerAuthorizer, UserTaskId, V1Adapter,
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
/// The goal conditions of `examples/watch_pr.kite`, in name order.
const CONDITIONS: [&str; 3] = ["checks", "merged", "reviews"];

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

/// A person who published `watch_pr` under a fresh name and registered a connector that routes
/// its three conditions.
struct Owner {
    context: ApplicationContext,
    agent: String,
}

impl World {
    async fn new() -> Self {
        Self::with_spread(None).await
    }

    /// `spread` replaces the default maximum observation spread when it is set.
    async fn with_spread(spread: Option<Duration>) -> Self {
        let database_url =
            std::env::var("DATABASE_URL").expect("controller observation tests need DATABASE_URL");
        let application_name = format!("observations_{}", Uuid::now_v7().simple());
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
        let mut application = Application::new(store.clone(), engine);
        if let Some(spread) = spread {
            application = application.with_controller(Arc::new(
                Controller::new(
                    store.clone(),
                    Arc::new(TaskOwnerAuthorizer::new(store.clone())),
                )
                .with_max_observation_spread(spread),
            ));
        }
        Self {
            store,
            application,
            application_name,
        }
    }

    fn pool(&self) -> &PgPool {
        self.store.pool()
    }

    /// Ticks until nothing in the database is due.
    async fn tick_until_idle(&self) {
        let controller = self.application.controller();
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
                working_directory: "/controller-observations".to_owned(),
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

    async fn owner(&self) -> Owner {
        self.owner_with_metadata_limit(16384).await
    }

    async fn owner_with_metadata_limit(&self, max_artifact_metadata_bytes: u64) -> Owner {
        let context = self.person("observation-owner").await;
        let agent = format!("watch_pr_{}", Uuid::now_v7().simple());
        let source = std::fs::read_to_string("examples/watch_pr.kite")
            .unwrap()
            .replacen("agent watch_pr(", &format!("agent {agent}("), 1);
        self.application
            .dispatch(
                &context,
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
            &context,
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
                        "maxArtifactMetadataBytes": max_artifact_metadata_bytes,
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
        Owner { context, agent }
    }

    async fn start(&self, owner: &Owner, pull_request: u64) -> UserTaskId {
        let view = assignment(
            self.call(
                &owner.context,
                "_kiteframe/assignment/start",
                json!({
                    "sessionId": owner.context.session_id.as_ref().unwrap().as_uuid(),
                    "agent": {"name": owner.agent},
                    "input": {"repository": "acme/payments", "pull_request": pull_request},
                    "idempotencyKey": format!("start-{pull_request}"),
                }),
            )
            .await
            .expect("start"),
        );
        assert_eq!((view.phase, view.generation), (Phase::Sleeping, 0));
        view.execution.task.id
    }

    /// Starts an assignment and wakes it into generation 1.
    async fn observing(&self, owner: &Owner) -> UserTaskId {
        let task_id = self.start(owner, 142).await;
        self.tick_until_idle().await;
        task_id
    }

    async fn list(&self, context: &ApplicationContext) -> Vec<ObservationRequest> {
        match self
            .call(context, "_kiteframe/observation/list", json!({}))
            .await
            .expect("observation list")
        {
            ApplicationResult::ObservationRequests(requests) => requests,
            _ => panic!("expected observation requests"),
        }
    }

    /// The open request for one condition of one task.
    async fn request(
        &self,
        owner: &Owner,
        task_id: &UserTaskId,
        condition: &str,
    ) -> ObservationRequest {
        self.list(&owner.context)
            .await
            .into_iter()
            .find(|request| &request.task_id == task_id && request.condition == condition)
            .unwrap_or_else(|| panic!("no open request for {condition}"))
    }

    async fn record(
        &self,
        context: &ApplicationContext,
        params: Value,
    ) -> Result<AssignmentView, ProtocolError> {
        self.call(context, "_kiteframe/observation/record", params)
            .await
            .map(assignment)
    }

    /// Records `verdict` for every open condition of `task_id`, in name order.
    async fn record_all(
        &self,
        owner: &Owner,
        task_id: &UserTaskId,
        verdicts: [&str; 3],
    ) -> Vec<AssignmentView> {
        let mut views = Vec::new();
        for (condition, verdict) in CONDITIONS.iter().zip(verdicts) {
            let request = self.request(owner, task_id, condition).await;
            views.push(
                self.record(
                    &owner.context,
                    record_params(&request, verdict, json!({"state": "open"}), condition),
                )
                .await
                .unwrap_or_else(|error| panic!("record {condition}: {error:?}")),
            );
        }
        views
    }

    async fn set_wake(&self, task_id: &UserTaskId, sql: &str) {
        sqlx::query(&format!(
            "UPDATE assignment_wakes SET {sql} WHERE task_id = $1"
        ))
        .bind(task_id.as_uuid())
        .execute(self.pool())
        .await
        .expect("move the wake");
    }

    async fn events(&self, task_id: &UserTaskId) -> Vec<(String, Value)> {
        sqlx::query(
            "SELECT kind, metadata FROM agent_task_events WHERE task_id = $1 ORDER BY sequence",
        )
        .bind(task_id.as_uuid())
        .fetch_all(self.pool())
        .await
        .unwrap()
        .into_iter()
        .map(|row| (row.get("kind"), row.get("metadata")))
        .collect()
    }

    /// Every row a record may write for one assignment.
    async fn durable_state(&self, task_id: &UserTaskId) -> Value {
        sqlx::query_scalar(
            "SELECT jsonb_build_object( \
               'task', (SELECT to_jsonb(t) FROM user_tasks t WHERE t.id = $1), \
               'goal', (SELECT to_jsonb(g) FROM goal_states g WHERE g.task_id = $1), \
               'wake', (SELECT to_jsonb(w) FROM assignment_wakes w WHERE w.task_id = $1), \
               'events', (SELECT count(*) FROM agent_task_events e WHERE e.task_id = $1), \
               'observations', (SELECT count(*) FROM observations o WHERE o.task_id = $1))",
        )
        .bind(task_id.as_uuid())
        .fetch_one(self.pool())
        .await
        .unwrap()
    }

    async fn observation_count(&self, task_id: &UserTaskId) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM observations WHERE task_id = $1")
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

fn record_params(request: &ObservationRequest, verdict: &str, facts: Value, key: &str) -> Value {
    json!({
        "taskId": request.task_id.as_uuid(),
        "generation": request.generation,
        "condition": request.condition,
        "connectorId": request.connector_id.as_str(),
        "configurationVersion": request.configuration_version,
        "contextRoleId": request.context_role_id,
        "verdict": verdict,
        "facts": facts,
        "sourceDigest": format!("sha256:{}", request.condition),
        "idempotencyKey": key,
    })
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

fn kinds(events: &[(String, Value)]) -> Vec<&str> {
    events.iter().map(|(kind, _)| kind.as_str()).collect()
}

// ac-1
#[tokio::test]
async fn after_a_wake_the_list_asks_for_every_condition_with_the_input_as_subject() {
    let _serial = serial().await;
    let world = World::new().await;
    let owner = world.owner().await;
    let first = world.start(&owner, 7).await;
    let second = world.start(&owner, 8).await;
    assert!(
        world.list(&owner.context).await.is_empty(),
        "a sleeping assignment has no open requests"
    );

    world.tick_until_idle().await;

    let requests = world.list(&owner.context).await;
    let mut expected_order = [
        (first.as_uuid().to_owned(), 7),
        (second.as_uuid().to_owned(), 8),
    ];
    expected_order.sort();
    let expected = expected_order
        .iter()
        .flat_map(|(task_id, pull_request)| {
            CONDITIONS.iter().map(move |condition| {
                (
                    *task_id,
                    1,
                    (*condition).to_owned(),
                    json!({"repository": "acme/payments", "pull_request": pull_request}),
                )
            })
        })
        .collect::<Vec<_>>();
    let listed = requests
        .iter()
        .map(|request| {
            (
                *request.task_id.as_uuid(),
                request.generation,
                request.condition.clone(),
                request.subject.clone(),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(listed, expected);
    for request in &requests {
        let evidence_type = match request.condition.as_str() {
            "checks" => "github.required_checks.v1",
            "merged" => "github.pull_request_state.v1",
            "reviews" => "github.unresolved_reviews.v1",
            other => panic!("unexpected condition {other}"),
        };
        assert_eq!(request.evidence_type, evidence_type);
        assert_eq!(request.context_role_id, "github-context");
        assert_eq!(request.configuration_version, 1);
    }

    // A recorded condition is no longer open; the others still are.
    let merged = world.request(&owner, &first, "merged").await;
    world
        .record(
            &owner.context,
            record_params(&merged, "unsatisfied", json!({"state": "open"}), "m"),
        )
        .await
        .expect("record");
    let open_for_first = world
        .list(&owner.context)
        .await
        .into_iter()
        .filter(|request| request.task_id == first)
        .map(|request| request.condition)
        .collect::<Vec<_>>();
    assert_eq!(open_for_first, ["checks", "reviews"]);
}

// ac-2
#[tokio::test]
async fn satisfied_records_for_every_condition_meet_the_goal() {
    let _serial = serial().await;
    let world = World::new().await;
    let owner = world.owner().await;
    let task_id = world.observing(&owner).await;

    let views = world
        .record_all(&owner, &task_id, ["satisfied", "satisfied", "satisfied"])
        .await;
    assert_eq!(views[0].phase, Phase::Observing);
    assert_eq!(views[1].phase, Phase::Observing);
    let met = &views[2];
    assert_eq!((met.phase, met.generation), (Phase::Met, 1));
    assert_eq!(met.execution.lifecycle, TaskLifecycle::Succeeded);
    assert_eq!(met.execution.goal_phase, GoalPhase::Complete);
    // The returned view is the state the judgement stored, not an earlier read.
    let observation_ids = met
        .conditions
        .iter()
        .map(|condition| {
            let observation = condition.last_observation.as_ref().expect("observed");
            assert_eq!(observation.generation, 1);
            observation.id
        })
        .collect::<Vec<_>>();
    assert_eq!(observation_ids.len(), 3);

    let stored: (String, String) = sqlx::query_as(
        "SELECT t.state, g.phase FROM user_tasks t JOIN goal_states g ON g.task_id = t.id \
         WHERE t.id = $1",
    )
    .bind(task_id.as_uuid())
    .fetch_one(world.pool())
    .await
    .unwrap();
    assert_eq!(stored, ("succeeded".to_owned(), "complete".to_owned()));
    let events = world.events(&task_id).await;
    let (kind, completed) = events.last().unwrap();
    assert_eq!(kind, "goal.completed");
    assert_eq!(
        completed,
        &json!({
            "rule": "all_conditions_satisfied",
            "definition_hash": met.execution.task.definition.definition_hash,
            "generation": 1,
            "observation_ids": observation_ids,
        })
    );
    assert!(world.list(&owner.context).await.is_empty());
}

// ac-3, unsatisfied
#[tokio::test]
async fn one_unsatisfied_record_sleeps_and_the_next_wake_asks_for_every_condition() {
    let _serial = serial().await;
    let world = World::new().await;
    let owner = world.owner().await;
    let task_id = world.observing(&owner).await;

    let views = world
        .record_all(&owner, &task_id, ["satisfied", "unsatisfied", "satisfied"])
        .await;
    let slept = &views[2];
    assert_eq!((slept.phase, slept.generation), (Phase::Sleeping, 1));
    assert_eq!(slept.execution.lifecycle, TaskLifecycle::Running);
    assert_eq!(slept.execution.goal_phase, GoalPhase::Active);
    let events = world.events(&task_id).await;
    let (kind, metadata) = events.last().unwrap();
    assert_eq!(kind, "controller.slept");
    assert_eq!(metadata["unsatisfied"], json!(["merged"]));
    assert!(world.list(&owner.context).await.is_empty());

    world.set_wake(&task_id, "next_wake_at = now()").await;
    world.tick_until_idle().await;
    let reopened = world
        .list(&owner.context)
        .await
        .into_iter()
        .map(|request| (request.generation, request.condition))
        .collect::<Vec<_>>();
    assert_eq!(
        reopened,
        CONDITIONS.map(|condition| (2, condition.to_owned()))
    );
}

// ac-3, spread. The same limit lets records made in quick succession meet the goal.
#[tokio::test]
async fn records_spread_wider_than_the_limit_sleep() {
    let _serial = serial().await;
    let world = World::with_spread(Some(Duration::milliseconds(500))).await;
    let owner = world.owner().await;
    let quick = world.observing(&owner).await;
    let views = world
        .record_all(&owner, &quick, ["satisfied", "satisfied", "satisfied"])
        .await;
    assert_eq!(
        views[2].phase,
        Phase::Met,
        "three quick records are within 500 ms"
    );

    let owner = world.owner().await;
    let slow = world.observing(&owner).await;
    for condition in ["checks", "merged"] {
        let request = world.request(&owner, &slow, condition).await;
        world
            .record(
                &owner.context,
                record_params(&request, "satisfied", json!({"state": "open"}), condition),
            )
            .await
            .expect("record");
    }
    // A gap in observation time, not a readiness wait.
    tokio::time::sleep(StdDuration::from_millis(600)).await;
    let request = world.request(&owner, &slow, "reviews").await;
    let view = world
        .record(
            &owner.context,
            record_params(&request, "satisfied", json!({"state": "open"}), "reviews"),
        )
        .await
        .expect("record");
    assert_eq!((view.phase, view.generation), (Phase::Sleeping, 1));
    let events = world.events(&slow).await;
    let (kind, metadata) = events.last().unwrap();
    assert_eq!(kind, "controller.slept");
    assert_eq!(metadata["unsatisfied"], json!([]));
    assert!(metadata["spread_ms"].as_i64().unwrap() >= 600, "{metadata}");
    assert_eq!(metadata["max_spread_ms"], json!(500));
}

// ac-3, default spread
#[test]
fn the_default_spread_is_sixty_seconds() {
    assert_eq!(
        kiteframe::DEFAULT_MAX_OBSERVATION_SPREAD,
        Duration::seconds(60)
    );
}

// ac-4
#[tokio::test]
async fn records_for_a_stale_generation_an_ended_task_or_the_deadline_change_nothing() {
    let _serial = serial().await;
    let world = World::new().await;
    let owner = world.owner().await;

    // Stale generation: generation 2 superseded the request for generation 1.
    let stale = world.observing(&owner).await;
    let old = world.request(&owner, &stale, "merged").await;
    world.set_wake(&stale, "next_wake_at = now()").await;
    world.tick_until_idle().await;
    let before = world.durable_state(&stale).await;
    let error = world
        .record(
            &owner.context,
            record_params(&old, "satisfied", json!({"state": "open"}), "old"),
        )
        .await
        .unwrap_err();
    assert_eq!(stable_code(&error), "stale_generation");
    assert_eq!(world.durable_state(&stale).await, before);

    // Not running: a stopped assignment.
    let owner = world.owner().await;
    let stopped = world.observing(&owner).await;
    let request = world.request(&owner, &stopped, "merged").await;
    world
        .call(
            &owner.context,
            "_kiteframe/assignment/stop",
            json!({"taskId": stopped.as_uuid()}),
        )
        .await
        .expect("stop");
    let before = world.durable_state(&stopped).await;
    let error = world
        .record(
            &owner.context,
            record_params(&request, "satisfied", json!({"state": "open"}), "late"),
        )
        .await
        .unwrap_err();
    assert_eq!(stable_code(&error), "observation_closed");
    assert_eq!(world.durable_state(&stopped).await, before);

    // At the deadline, before any tick has expired the assignment.
    let owner = world.owner().await;
    let due = world.observing(&owner).await;
    let request = world.request(&owner, &due, "merged").await;
    world.set_wake(&due, "deadline_at = now()").await;
    assert!(
        world.list(&owner.context).await.is_empty(),
        "an assignment at its deadline lists nothing"
    );
    let before = world.durable_state(&due).await;
    let error = world
        .record(
            &owner.context,
            record_params(&request, "satisfied", json!({"state": "open"}), "due"),
        )
        .await
        .unwrap_err();
    assert_eq!(stable_code(&error), "observation_closed");
    assert_eq!(world.durable_state(&due).await, before);
    assert_eq!(before["task"]["state"], json!("running"));
}

// ac-5
#[tokio::test]
async fn facts_that_break_the_schema_the_byte_limit_or_hold_a_secret_change_nothing() {
    let _serial = serial().await;
    let world = World::new().await;
    let owner = world.owner_with_metadata_limit(64).await;
    let task_id = world.observing(&owner).await;
    let request = world.request(&owner, &task_id, "merged").await;
    let before = world.durable_state(&task_id).await;

    for (facts, label) in [
        (json!({"state": 1}), "wrong type"),
        (json!({"state": "open", "url": "x"}), "unknown field"),
        (json!({}), "missing field"),
        (json!({"state": "x".repeat(80)}), "over the 64-byte limit"),
    ] {
        let error = world
            .record(
                &owner.context,
                record_params(&request, "satisfied", facts, label),
            )
            .await
            .unwrap_err();
        assert_eq!(stable_code(&error), "agent_transition_invalid", "{label}");
        assert_eq!(world.durable_state(&task_id).await, before, "{label}");
    }
    for facts in [
        json!({"state": "open", "token": "x"}),
        json!({"state": "open", "nested": [{"Authorization": "x"}]}),
    ] {
        let error = world
            .record(
                &owner.context,
                record_params(&request, "satisfied", facts.clone(), "secret"),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(error, ProtocolError::InvalidPayload(_)),
            "a sensitive key is refused before the schema sees it: {facts} {error:?}"
        );
        assert_eq!(world.durable_state(&task_id).await, before);
    }

    // Control: facts that fit the schema and the limit are recorded.
    world
        .record(
            &owner.context,
            record_params(&request, "satisfied", json!({"state": "merged"}), "fits"),
        )
        .await
        .expect("record");
    assert_eq!(world.observation_count(&task_id).await, 1);
}

// ac-6
#[tokio::test]
async fn another_principal_gets_principal_mismatch_and_an_empty_list() {
    let _serial = serial().await;
    let world = World::new().await;
    let owner = world.owner().await;
    let task_id = world.observing(&owner).await;
    // The stranger has its own connector for the same evidence types.
    let stranger = world.owner().await;
    let request = world.request(&owner, &task_id, "merged").await;

    assert!(world.list(&stranger.context).await.is_empty());
    let before = world.durable_state(&task_id).await;
    let error = world
        .record(
            &stranger.context,
            record_params(&request, "satisfied", json!({"state": "open"}), "foreign"),
        )
        .await
        .unwrap_err();
    assert_eq!(stable_code(&error), "principal_mismatch");
    assert_eq!(world.durable_state(&task_id).await, before);
    assert_eq!(world.list(&owner.context).await.len(), 3);
}

// ac-7
#[tokio::test]
async fn a_retry_returns_the_stored_view_and_a_changed_retry_conflicts() {
    let _serial = serial().await;
    let world = World::new().await;
    let owner = world.owner().await;
    let task_id = world.observing(&owner).await;
    let request = world.request(&owner, &task_id, "merged").await;
    let params = record_params(&request, "satisfied", json!({"state": "open"}), "merged-1");

    let first = world.record(&owner.context, params.clone()).await.unwrap();
    let before = world.durable_state(&task_id).await;
    let retried = world.record(&owner.context, params.clone()).await.unwrap();
    assert_eq!(retried, first);
    assert_eq!(world.durable_state(&task_id).await, before);

    let mut changed = params.clone();
    changed["verdict"] = json!("unsatisfied");
    let error = world.record(&owner.context, changed).await.unwrap_err();
    assert_eq!(stable_code(&error), "idempotency_conflict");
    let mut second_row = params.clone();
    second_row["idempotencyKey"] = json!("merged-2");
    let error = world.record(&owner.context, second_row).await.unwrap_err();
    assert_eq!(stable_code(&error), "idempotency_conflict");
    assert_eq!(world.durable_state(&task_id).await, before);

    // A retry after its generation was judged still returns the current view.
    for condition in ["checks", "reviews"] {
        let request = world.request(&owner, &task_id, condition).await;
        world
            .record(
                &owner.context,
                record_params(&request, "satisfied", json!({"state": "open"}), condition),
            )
            .await
            .unwrap();
    }
    let after_met = world.record(&owner.context, params).await.unwrap();
    assert_eq!(after_met.phase, Phase::Met);
    assert_eq!(world.observation_count(&task_id).await, 3);
}

// ac-8, forced interleaving: the last record starts before the deadline, waits on the task
// lock until the deadline has passed, and must lose to the expiry.
#[tokio::test]
async fn a_record_that_waits_past_the_deadline_loses_to_the_expiry() {
    let _serial = serial().await;
    let world = Arc::new(World::new().await);
    let observer = World::new().await;
    let owner = world.owner().await;
    let task_id = world.observing(&owner).await;
    for condition in ["checks", "merged"] {
        let request = world.request(&owner, &task_id, condition).await;
        world
            .record(
                &owner.context,
                record_params(&request, "satisfied", json!({"state": "open"}), condition),
            )
            .await
            .unwrap();
    }
    let last = world.request(&owner, &task_id, "reviews").await;
    world
        .set_wake(
            &task_id,
            "deadline_at = clock_timestamp() + interval '300 milliseconds'",
        )
        .await;

    let mut lock = observer.pool().begin().await.unwrap();
    sqlx::query("SELECT 1 FROM user_tasks WHERE id = $1 FOR UPDATE")
        .bind(task_id.as_uuid())
        .execute(&mut *lock)
        .await
        .unwrap();
    let recording = tokio::spawn({
        let world = world.clone();
        let context = owner.context.clone();
        let params = record_params(&last, "satisfied", json!({"state": "open"}), "reviews");
        async move { world.record(&context, params).await }
    });
    world.wait_until_blocked(&observer).await;
    // A gap in database time, not a readiness wait: the deadline passes under the lock.
    tokio::time::sleep(StdDuration::from_millis(400)).await;
    lock.commit().await.unwrap();

    let error = recording.await.unwrap().unwrap_err();
    assert_eq!(stable_code(&error), "observation_closed");
    world.tick_until_idle().await;
    let events = world.events(&task_id).await;
    assert_eq!(events.last().unwrap().0, "assignment.expired");
    assert!(!kinds(&events).contains(&"goal.completed"));
}

// ac-8, free race: the last record and the tick run together around the deadline.
#[tokio::test]
async fn a_completion_and_an_expiry_at_the_deadline_cannot_both_win() {
    let _serial = serial().await;
    let world = World::new().await;
    let ticker = World::new().await;
    let mut outcomes = (0, 0);
    for attempt in 0..12_u64 {
        let owner = world.owner().await;
        let task_id = world.observing(&owner).await;
        for condition in ["checks", "merged"] {
            let request = world.request(&owner, &task_id, condition).await;
            world
                .record(
                    &owner.context,
                    record_params(&request, "satisfied", json!({"state": "open"}), condition),
                )
                .await
                .unwrap();
        }
        let last = world.request(&owner, &task_id, "reviews").await;
        world
            .set_wake(
                &task_id,
                "deadline_at = clock_timestamp() + interval '40 milliseconds'",
            )
            .await;
        let delay = StdDuration::from_millis(attempt * 7 % 80);
        let record = async {
            tokio::time::sleep(delay).await;
            world
                .record(
                    &owner.context,
                    record_params(&last, "satisfied", json!({"state": "open"}), "reviews"),
                )
                .await
        };
        let tick = async {
            for _ in 0..20 {
                ticker.tick_until_idle().await;
                tokio::time::sleep(StdDuration::from_millis(5)).await;
            }
        };
        let (recorded, ()) = tokio::join!(record, tick);
        ticker.tick_until_idle().await;

        let events = world.events(&task_id).await;
        let completed = kinds(&events).contains(&"goal.completed");
        let expired = kinds(&events).contains(&"assignment.expired");
        assert!(
            completed != expired,
            "attempt {attempt}: {:?}",
            kinds(&events)
        );
        let state = world.durable_state(&task_id).await;
        if completed {
            outcomes.0 += 1;
            assert_eq!(recorded.unwrap().phase, Phase::Met);
            assert_eq!(state["task"]["state"], json!("succeeded"));
            let late: bool = sqlx::query_scalar(
                "SELECT bool_or(o.observed_at >= w.deadline_at) FROM observations o \
                 JOIN assignment_wakes w ON w.task_id = o.task_id WHERE o.task_id = $1",
            )
            .bind(task_id.as_uuid())
            .fetch_one(world.pool())
            .await
            .unwrap();
            assert!(
                !late,
                "attempt {attempt}: an observation at the deadline counted"
            );
        } else {
            outcomes.1 += 1;
            assert_eq!(stable_code(&recorded.unwrap_err()), "observation_closed");
            assert_eq!(state["task"]["state"], json!("failed"));
            assert_eq!(state["goal"]["phase"], json!("active"));
        }
    }
    // Both sides must win sometimes, or the race was not exercised.
    assert!(outcomes.0 > 0 && outcomes.1 > 0, "{outcomes:?}");
}

// ac-9
#[tokio::test]
async fn task_events_returns_the_controller_and_observation_kinds() {
    let _serial = serial().await;
    let world = World::new().await;
    let owner = world.owner().await;
    let task_id = world.observing(&owner).await;
    world
        .record_all(&owner, &task_id, ["unsatisfied", "satisfied", "satisfied"])
        .await;
    world.set_wake(&task_id, "next_wake_at = now()").await;
    world.tick_until_idle().await;
    world.set_wake(&task_id, "deadline_at = now()").await;
    world.tick_until_idle().await;

    let ApplicationResult::AgentEvents(events) = world
        .call(
            &owner.context,
            "_kiteframe/task/events",
            json!({
                "sessionId": owner.context.session_id.as_ref().unwrap().as_uuid(),
                "taskId": task_id.as_uuid(),
                "after": 0,
                "limit": 100,
            }),
        )
        .await
        .expect("task events")
    else {
        panic!("expected agent events");
    };
    let kinds = events
        .iter()
        .map(|event| event.kind.as_str())
        .collect::<Vec<_>>();
    assert_eq!(
        kinds,
        [
            "agent.started",
            "controller.woke",
            "observation.recorded",
            "observation.recorded",
            "observation.recorded",
            "controller.slept",
            "controller.woke",
            "assignment.expired",
        ]
    );
    assert_eq!(events[2].metadata["condition"], json!("checks"));
    assert_eq!(events[2].metadata["verdict"], json!("unsatisfied"));
    assert_eq!(events[5].metadata["unsatisfied"], json!(["checks"]));
}
