#![cfg(feature = "test-support")]

use std::collections::BTreeMap;
use std::sync::Arc;

use kiteframe::dsl::{CompiledDefinition, Limits, compile};
use kiteframe::{
    AgentKernel, AgentRuntime, AgentRuntimeError, AgentSelector, CancelUserTask, CatalogTool,
    ChannelRole, ClosedSchema, ConnectorBinding, ConnectorConfiguration, ConnectorEventReceipt,
    ConnectorId, ConnectorLimits, ConnectorRole, CreateSession, EffectKind, EventDefinition,
    EventWaitDispatcher, EventWaitDispatcherTestBarrier, EventWaitDispatcherTestBarrierPoint,
    EventWaitDispatcherTestFault, EventWaitDispatcherTestFaultPoint, GoalContract, IdempotencyKey,
    KernelCommand, KernelCommandPayload, PostgresStore, PrincipalId, ReceiveConnectorEvent,
    RecoverySupport, RegisterConnectorConfiguration, RuntimeCeilings, RuntimeCommandKey,
    RuntimeDisposition, RuntimeEvent, RuntimeHandle, RuntimeStart, RuntimeStateSnapshot,
    RuntimeTransition, StartAgent, StoreError, SuccessCriterion, TaskOwnerAuthorizer,
    TaskPreferences, TaskTarget, ToolCatalogSnapshot, WaitForEvent,
};
use serde_json::json;
use sqlx::Row;
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

struct EventWaitFixture {
    store: Arc<PostgresStore>,
    database_url: String,
    owner: PrincipalId,
    connector: PrincipalId,
    connector_id: ConnectorId,
    event_type: String,
    session_id: kiteframe::SessionId,
    task_id: kiteframe::UserTaskId,
    kernel: Arc<AgentKernel>,
    dispatcher: EventWaitDispatcher,
}

impl EventWaitFixture {
    async fn started_after_historical_event() -> Option<Self> {
        let database_url = std::env::var("DATABASE_URL").ok()?;
        let store = Arc::new(PostgresStore::connect(&database_url).await.unwrap());
        let owner = PrincipalId::new(format!("event-wait-owner-{}", Uuid::now_v7())).unwrap();
        let connector =
            PrincipalId::new(format!("event-wait-connector-{}", Uuid::now_v7())).unwrap();
        let connector_id =
            ConnectorId::new(format!("review-events-{}", Uuid::now_v7().simple())).unwrap();
        let event_type = format!("review.waitw{}.v1", Uuid::now_v7().simple());
        store
            .register_connector_configuration(
                &connector,
                &registration(connector_id.clone(), &event_type),
            )
            .await
            .unwrap();

        let kernel = Arc::new(AgentKernel::with_test_runtime(
            store.clone(),
            Arc::new(EventWaitRuntime {
                event_type: event_type.clone(),
            }),
            Arc::new(TaskOwnerAuthorizer::new(store.clone())),
        ));
        let dispatcher = EventWaitDispatcher::new(kernel.clone());
        let historical = dispatcher
            .receive(
                &connector,
                &event(
                    connector_id.clone(),
                    &event_type,
                    "historical-delivery",
                    "acme/widgets#142",
                ),
            )
            .await
            .unwrap();
        assert!(
            matches!(historical, ConnectorEventReceipt::Accepted(receipt) if receipt.cursor == 1)
        );

        let session = store
            .create_session(CreateSession {
                principal: owner.clone(),
                working_directory: "/event-waits".to_owned(),
                retention_until: OffsetDateTime::now_utc() + Duration::days(1),
            })
            .await
            .unwrap();
        let catalog = ToolCatalogSnapshot::new(
            session.id.clone(),
            Uuid::now_v7(),
            [CatalogTool::new(
                "docs/search",
                "docs",
                "Search docs.",
                ClosedSchema::object("input", Default::default()),
                ClosedSchema::object("output", Default::default()),
                Default::default(),
                EffectKind::ReadOnly,
                RecoverySupport::NotRequired,
            )
            .unwrap()],
        )
        .unwrap();
        store.append_catalog_epoch(&catalog).await.unwrap();
        let definition = compiled_agent(&catalog, &event_type);
        let published = store
            .publish(session.id.clone(), &definition, &definition.source)
            .await
            .unwrap();
        let task = store
            .submit_user_task(
                &owner,
                kiteframe::SubmitUserTask {
                    session_id: session.id.clone(),
                    agent: AgentSelector {
                        name: published.name,
                        version: Some(published.version),
                    },
                    target: TaskTarget::GithubPullRequest {
                        repository: "acme/widgets".to_owned(),
                        number: 142,
                    },
                    preferences: TaskPreferences { harness_role: None },
                    goal: GoalContract {
                        version: 1,
                        objective: "Wait for the required review event".to_owned(),
                        success: vec![SuccessCriterion {
                            id: "reviewed".to_owned(),
                            statement: "A matching review event arrives".to_owned(),
                            evidence: event_type.clone(),
                        }],
                        constraints: vec![],
                        blocked_when: vec![],
                    },
                    idempotency_key: IdempotencyKey::new(format!("task-{}", Uuid::now_v7()))
                        .unwrap(),
                },
            )
            .await
            .unwrap();
        kernel
            .start_agent(
                &owner,
                StartAgent {
                    session_id: session.id.clone(),
                    task_id: task.id.clone(),
                    expected_task_revision: 0,
                    expected_goal_revision: 0,
                    idempotency_key: IdempotencyKey::new(format!("start-{}", Uuid::now_v7()))
                        .unwrap(),
                },
            )
            .await
            .unwrap();
        Some(Self {
            store,
            database_url,
            owner,
            connector,
            connector_id,
            event_type,
            session_id: session.id,
            task_id: task.id,
            kernel,
            dispatcher,
        })
    }

    async fn restarted_dispatcher(&self) -> EventWaitDispatcher {
        let store = Arc::new(PostgresStore::connect(&self.database_url).await.unwrap());
        let kernel = Arc::new(AgentKernel::with_test_runtime(
            store.clone(),
            Arc::new(EventWaitRuntime {
                event_type: self.event_type.clone(),
            }),
            Arc::new(TaskOwnerAuthorizer::new(store)),
        ));
        EventWaitDispatcher::new(kernel)
    }
}

#[test]
fn durable_event_wait_migration_pins_configuration_cursor_and_one_task_command() {
    let migration = std::fs::read_to_string("migrations/0023_durable_event_waits.sql")
        .expect("durable event-wait migration exists");
    for required in [
        "CREATE TABLE durable_event_waits",
        "configuration_version BIGINT NOT NULL",
        "after_cursor BIGINT NOT NULL",
        "expected_task_revision BIGINT NOT NULL",
        "expected_command_revision BIGINT NOT NULL",
        "UNIQUE (task_id, command_id)",
        "state IN ('active', 'matched')",
        "matched_event_cursor",
    ] {
        assert!(
            migration.contains(required),
            "missing durable-wait guard: {required}"
        );
    }
}

#[tokio::test]
async fn durable_wait_ignores_history_then_resumes_its_expected_task_revision_once() {
    let Some(fixture) = EventWaitFixture::started_after_historical_event().await else {
        eprintln!("SKIP event_waits: DATABASE_URL is not set");
        return;
    };

    let wait = sqlx::query(
        "SELECT configuration_version, after_cursor, expected_task_revision, \
                expected_command_revision, state \
         FROM durable_event_waits WHERE task_id = $1",
    )
    .bind(fixture.task_id.as_uuid())
    .fetch_one(fixture.store.pool())
    .await
    .expect("starting the task durably registers its event wait before acknowledgement");
    assert_eq!(wait.get::<i64, _>("configuration_version"), 1);
    assert_eq!(wait.get::<i64, _>("after_cursor"), 1);
    assert_eq!(wait.get::<i64, _>("expected_task_revision"), 1);
    assert_eq!(wait.get::<i64, _>("expected_command_revision"), 0);
    assert_eq!(wait.get::<String, _>("state"), "active");

    let accepted = fixture
        .dispatcher
        .receive(
            &fixture.connector,
            &event(
                fixture.connector_id.clone(),
                &fixture.event_type,
                "later-matching-delivery",
                "acme/widgets#142",
            ),
        )
        .await
        .unwrap();
    assert!(matches!(accepted, ConnectorEventReceipt::Accepted(receipt) if receipt.cursor == 2));

    let execution = fixture
        .store
        .get_agent_execution(fixture.session_id.clone(), fixture.task_id.clone())
        .await
        .unwrap();
    assert_eq!(
        execution.task_revision, 2,
        "only the registered revision advances"
    );
    assert_eq!(execution.lifecycle, kiteframe::TaskLifecycle::Succeeded);
    let matched = sqlx::query(
        "SELECT state, matched_event_cursor FROM durable_event_waits WHERE task_id = $1",
    )
    .bind(fixture.task_id.as_uuid())
    .fetch_one(fixture.store.pool())
    .await
    .unwrap();
    assert_eq!(matched.get::<String, _>("state"), "matched");
    assert_eq!(matched.get::<i64, _>("matched_event_cursor"), 2);

    let duplicate = fixture
        .dispatcher
        .receive(
            &fixture.connector,
            &event(
                fixture.connector_id.clone(),
                &fixture.event_type,
                "later-matching-delivery",
                "acme/widgets#142",
            ),
        )
        .await
        .unwrap();
    assert!(
        matches!(duplicate, ConnectorEventReceipt::Accepted(receipt) if receipt.cursor == 2),
        "the persisted receipt is idempotently acknowledged"
    );
    let execution_after_duplicate = fixture
        .store
        .get_agent_execution(fixture.session_id.clone(), fixture.task_id.clone())
        .await
        .unwrap();
    assert_eq!(execution_after_duplicate.task_revision, 2);
}

#[tokio::test]
async fn duplicate_delivery_loser_preserves_one_accepted_audit_and_one_task_transition() {
    let Some(fixture) = EventWaitFixture::started_after_historical_event().await else {
        eprintln!("SKIP event_waits: DATABASE_URL is not set");
        return;
    };
    let barrier = Arc::new(EventWaitDispatcherTestBarrier::new(
        EventWaitDispatcherTestBarrierPoint::AfterReservation,
    ));
    let first_dispatcher = fixture
        .dispatcher
        .clone()
        .with_test_barrier(barrier.clone());
    let request = event(
        fixture.connector_id.clone(),
        &fixture.event_type,
        "duplicate-race-delivery",
        "acme/widgets#142",
    );
    let first_connector = fixture.connector.clone();
    let first_request = request.clone();
    let first = tokio::spawn(async move {
        first_dispatcher
            .receive(&first_connector, &first_request)
            .await
    });
    barrier.wait_until_entered().await;

    let duplicate = fixture
        .dispatcher
        .receive(&fixture.connector, &request)
        .await
        .unwrap();
    assert!(matches!(duplicate, ConnectorEventReceipt::Accepted(receipt) if receipt.cursor == 2));
    assert_eq!(
        fixture
            .store
            .get_agent_execution(fixture.session_id.clone(), fixture.task_id.clone())
            .await
            .unwrap()
            .task_revision,
        1,
        "the duplicate delivery loses the reservation compare-and-set"
    );

    barrier.release();
    assert!(matches!(
        first.await.unwrap().unwrap(),
        ConnectorEventReceipt::Accepted(receipt) if receipt.cursor == 2
    ));
    assert_eq!(
        fixture
            .store
            .get_agent_execution(fixture.session_id.clone(), fixture.task_id.clone())
            .await
            .unwrap()
            .task_revision,
        2
    );
    let delivery_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM semantic_event_deliveries \
         WHERE connector_id = $1 AND binding_id = $2 AND provider_delivery_id = $3",
    )
    .bind(fixture.connector_id.as_str())
    .bind("review-changed")
    .bind("duplicate-race-delivery")
    .fetch_one(fixture.store.pool())
    .await
    .unwrap();
    assert_eq!(
        delivery_count, 1,
        "the accepted receipt is immutable audit evidence"
    );
    let transitions: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM agent_task_events \
         WHERE task_id = $1 AND kind = 'runtime.transition_committed' AND task_revision = 2",
    )
    .bind(fixture.task_id.as_uuid())
    .fetch_one(fixture.store.pool())
    .await
    .unwrap();
    assert_eq!(transitions, 1);
}

#[tokio::test]
async fn conflicting_delivery_reuse_remains_an_audit_conflict_without_another_transition() {
    let Some(fixture) = EventWaitFixture::started_after_historical_event().await else {
        eprintln!("SKIP event_waits: DATABASE_URL is not set");
        return;
    };
    let accepted = event(
        fixture.connector_id.clone(),
        &fixture.event_type,
        "conflicting-reuse-delivery",
        "acme/widgets#142",
    );
    fixture
        .dispatcher
        .receive(&fixture.connector, &accepted)
        .await
        .unwrap();
    let mut conflicting = accepted;
    conflicting.data = json!({"subject": "acme/widgets#142", "value": 2});
    assert!(matches!(
        fixture
            .dispatcher
            .receive(&fixture.connector, &conflicting)
            .await,
        Err(StoreError::IdempotencyConflict)
    ));
    assert_eq!(
        fixture
            .store
            .get_agent_execution(fixture.session_id.clone(), fixture.task_id.clone())
            .await
            .unwrap()
            .task_revision,
        2
    );
}

#[tokio::test]
async fn restart_after_each_durable_event_boundary_recovers_one_existing_match_without_replay() {
    for point in [
        EventWaitDispatcherTestFaultPoint::AfterReservation,
        EventWaitDispatcherTestFaultPoint::AfterClaim,
    ] {
        let Some(fixture) = EventWaitFixture::started_after_historical_event().await else {
            eprintln!("SKIP event_waits: DATABASE_URL is not set");
            return;
        };
        let fault = Arc::new(EventWaitDispatcherTestFault::new(point));
        let crashing = fixture.dispatcher.clone().with_test_fault(fault.clone());
        let request = event(
            fixture.connector_id.clone(),
            &fixture.event_type,
            &format!("restart-{point:?}-delivery"),
            "acme/widgets#142",
        );
        assert!(matches!(
            crashing.receive(&fixture.connector, &request).await,
            Err(StoreError::InvalidData(_))
        ));
        assert!(fault.fired(point));
        assert_eq!(
            fixture
                .store
                .get_agent_execution(fixture.session_id.clone(), fixture.task_id.clone())
                .await
                .unwrap()
                .task_revision,
            1
        );

        let restarted = fixture.restarted_dispatcher().await;
        assert_eq!(restarted.recover(8).await.unwrap().resumed, 1);
        assert_eq!(restarted.recover(8).await.unwrap().resumed, 0);
        assert_eq!(
            fixture
                .store
                .get_agent_execution(fixture.session_id.clone(), fixture.task_id.clone())
                .await
                .unwrap()
                .task_revision,
            2
        );
        assert!(matches!(
            restarted.receive(&fixture.connector, &request).await.unwrap(),
            ConnectorEventReceipt::Accepted(receipt) if receipt.cursor == 2
        ));
        let wait = sqlx::query(
            "SELECT configuration_version, after_cursor, matched_event_cursor \
             FROM durable_event_waits WHERE task_id = $1",
        )
        .bind(fixture.task_id.as_uuid())
        .fetch_one(fixture.store.pool())
        .await
        .unwrap();
        assert_eq!(wait.get::<i64, _>("configuration_version"), 1);
        assert_eq!(wait.get::<i64, _>("after_cursor"), 1);
        assert_eq!(wait.get::<i64, _>("matched_event_cursor"), 2);
    }
}

#[tokio::test]
async fn cancellation_after_reservation_wins_without_task_advancement_and_audits_late_event() {
    let Some(fixture) = EventWaitFixture::started_after_historical_event().await else {
        eprintln!("SKIP event_waits: DATABASE_URL is not set");
        return;
    };
    let barrier = Arc::new(EventWaitDispatcherTestBarrier::new(
        EventWaitDispatcherTestBarrierPoint::AfterReservation,
    ));
    let dispatching = fixture
        .dispatcher
        .clone()
        .with_test_barrier(barrier.clone());
    let request = event(
        fixture.connector_id.clone(),
        &fixture.event_type,
        "cancellation-race-delivery",
        "acme/widgets#142",
    );
    let connector = fixture.connector.clone();
    let dispatch_request = request.clone();
    let delivery =
        tokio::spawn(async move { dispatching.receive(&connector, &dispatch_request).await });
    barrier.wait_until_entered().await;

    let cancelled = fixture
        .kernel
        .cancel_task(
            &fixture.owner,
            CancelUserTask {
                session_id: fixture.session_id.clone(),
                task_id: fixture.task_id.clone(),
                expected_task_revision: 1,
                expected_goal_revision: 0,
                reason: Some("operator cancellation wins the race".to_owned()),
                idempotency_key: IdempotencyKey::new(format!("cancel-{}", Uuid::now_v7())).unwrap(),
            },
        )
        .await
        .unwrap();
    assert_eq!(cancelled.lifecycle, kiteframe::TaskLifecycle::Cancelled);
    assert_eq!(cancelled.task_revision, 2);

    barrier.release();
    assert!(matches!(
        delivery.await.unwrap().unwrap(),
        ConnectorEventReceipt::Accepted(receipt) if receipt.cursor == 2
    ));
    let command = sqlx::query(
        "SELECT state, revision, completion_idempotency_key, result \
         FROM agent_commands WHERE task_id = $1 AND command_kind = 'wait_for_event'",
    )
    .bind(fixture.task_id.as_uuid())
    .fetch_one(fixture.store.pool())
    .await
    .unwrap();
    assert_eq!(command.get::<String, _>("state"), "cancelled");
    assert!(
        command
            .get::<Option<String>, _>("completion_idempotency_key")
            .is_some()
    );
    assert!(
        command
            .get::<Option<serde_json::Value>, _>("result")
            .is_some()
    );
    assert_eq!(
        fixture
            .store
            .get_agent_execution(fixture.session_id.clone(), fixture.task_id.clone())
            .await
            .unwrap()
            .task_revision,
        2
    );
}

fn registration(connector_id: ConnectorId, event_type: &str) -> RegisterConnectorConfiguration {
    RegisterConnectorConfiguration {
        connector_id,
        idempotency_key: IdempotencyKey::new("register-event-wait-role").unwrap(),
        configuration: ConnectorConfiguration {
            schema_version: 1,
            limits: ConnectorLimits {
                max_normalized_event_bytes: 1_024,
                max_rejected_metadata_bytes: 1_024,
                max_context_request_bytes: 1_024,
                max_artifact_metadata_bytes: 1_024,
                max_context_bundle_bytes: 1_024,
            },
            roles: vec![ConnectorRole::Channel(ChannelRole {
                role_id: "review-events".to_owned(),
                event_definitions: vec![EventDefinition {
                    event_type: event_type.to_owned(),
                    data_schema: ClosedSchema::object(
                        "review event",
                        BTreeMap::from([
                            ("subject".to_owned(), ClosedSchema::string()),
                            ("value".to_owned(), ClosedSchema::integer()),
                        ]),
                    ),
                    max_normalized_bytes: 1_024,
                }],
            })],
            bindings: vec![ConnectorBinding {
                binding_id: "review-changed".to_owned(),
                channel_role_id: "review-events".to_owned(),
                event_type: event_type.to_owned(),
                correlation_paths: vec!["/subject".to_owned(), "/value".to_owned()],
                task_start: kiteframe::TaskStart::Disabled,
            }],
        },
    }
}

fn event(
    connector_id: ConnectorId,
    event_type: &str,
    delivery_id: &str,
    subject: &str,
) -> ReceiveConnectorEvent {
    ReceiveConnectorEvent {
        connector_id,
        configuration_version: 1,
        binding_id: "review-changed".to_owned(),
        provider_delivery_id: delivery_id.to_owned(),
        event_type: event_type.to_owned(),
        data: json!({"subject": subject, "value": 1}),
    }
}

#[derive(Clone)]
struct EventWaitRuntime {
    event_type: String,
}

impl AgentRuntime for EventWaitRuntime {
    fn validate_agent(&self, _definition: &CompiledDefinition) -> Result<(), AgentRuntimeError> {
        Ok(())
    }

    fn start(&self, input: RuntimeStart<'_>) -> Result<RuntimeTransition, AgentRuntimeError> {
        Ok(RuntimeTransition {
            idempotency_key: "event-wait-start".to_owned(),
            expected_task_revision: input.execution.task_revision,
            expected_goal_revision: input.execution.goal_revision,
            snapshot: RuntimeStateSnapshot::new(
                RuntimeDisposition::Running,
                json!({"waiting": "event"}),
                &RuntimeCeilings::default(),
            )?,
            commands: vec![KernelCommand {
                schema_version: 1,
                key: RuntimeCommandKey::new("review-event")?,
                payload: KernelCommandPayload::WaitForEvent(WaitForEvent {
                    event_type: self.event_type.clone(),
                    correlation: json!(["acme/widgets#142", 1]),
                }),
            }],
        })
    }

    fn handle(&self, input: RuntimeHandle<'_>) -> Result<RuntimeTransition, AgentRuntimeError> {
        let RuntimeEvent::SemanticEvent {
            event_type, data, ..
        } = input.event
        else {
            return Err(AgentRuntimeError::InvalidTransition(
                "event wait accepts only semantic events".to_owned(),
            ));
        };
        if event_type != &self.event_type
            || data != &json!({"subject": "acme/widgets#142", "value": 1})
        {
            return Err(AgentRuntimeError::InvalidTransition(
                "event wait received the wrong semantic event".to_owned(),
            ));
        }
        Ok(RuntimeTransition {
            idempotency_key: format!("event:{}", input.event.event_id()),
            expected_task_revision: input.execution.task_revision,
            expected_goal_revision: input.execution.goal_revision,
            snapshot: RuntimeStateSnapshot::new(
                RuntimeDisposition::Returned,
                json!({"complete": true}),
                &RuntimeCeilings::default(),
            )?,
            commands: vec![],
        })
    }
}

fn compiled_agent(catalog: &ToolCatalogSnapshot, event_type: &str) -> CompiledDefinition {
    let name = format!("event_wait_agent_{}", Uuid::now_v7().simple());
    compile(
        &format!(
            r#"agent {name}(repository: string, pull_request: integer) -> string {{
  entry inspect(repository = repository, pull_request = pull_request)
  events ["{event_type}"]
  limits {{ steps: 20 active_execution_seconds: 30 elapsed_seconds: 60 }}
  task inspect(repository: string, pull_request: integer) -> string {{
    model reasoning
    prompt """Inspect the pull request."""
    tools [search]
    on finished(summary: string) {{ done summary }}
  }}
}}"#
        ),
        catalog,
        &Limits::default(),
    )
    .unwrap()
}
