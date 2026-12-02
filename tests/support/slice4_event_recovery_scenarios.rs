#![cfg(feature = "test-support")]

use std::collections::BTreeMap;
use std::{
    sync::{Arc, OnceLock},
    time::Duration as StdDuration,
};

use kiteframe::dsl::{CompiledDefinition, Limits, compile};
use kiteframe::{
    AgentKernel, AgentRuntime, AgentRuntimeError, AgentSelector, CancelUserTask, CatalogTool,
    ChannelRole, ClosedSchema, ConnectorBinding, ConnectorConfiguration, ConnectorEventReceipt,
    ConnectorId, ConnectorLimits, ConnectorRole, CreateSession, EffectKind, EventDefinition,
    EventWaitDispatcher, EventWaitDispatcherTestBarrier, EventWaitDispatcherTestBarrierPoint,
    EventWaitDispatcherTestFault, EventWaitDispatcherTestFaultPoint, GoalContract, IdempotencyKey,
    KernelCommand, KernelCommandPayload, PauseUserTask, PostgresStore, PrincipalId,
    ReceiveConnectorEvent, RecoverySupport, RegisterConnectorConfiguration, ResumeUserTask,
    RuntimeCeilings, RuntimeCommandKey, RuntimeDisposition, RuntimeEvent, RuntimeHandle,
    RuntimeStart, RuntimeStateSnapshot, RuntimeTransition, StartAgent, StoreError,
    SuccessCriterion, TaskOwnerAuthorizer, TaskPreferences, TaskTarget, ToolCatalogSnapshot,
    WaitForEvent,
};
use serde_json::json;
use sqlx::Row;
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

fn recovery_test_guard() -> &'static tokio::sync::Mutex<()> {
    static GUARD: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    GUARD.get_or_init(|| tokio::sync::Mutex::new(()))
}

struct EventWaitFixture {
    store: Arc<PostgresStore>,
    database_url: String,
    owner: PrincipalId,
    connector: PrincipalId,
    connector_id: ConnectorId,
    event_type: String,
    session_id: kiteframe::SessionId,
    task_id: kiteframe::UserTaskId,
    agent: AgentSelector,
    kernel: Arc<AgentKernel>,
    dispatcher: EventWaitDispatcher,
}

/// Stable handles for the one revision-fenced recovery row that the release
/// gate fingerprints after exercising all event recovery boundaries.
#[allow(dead_code)] // The focused wrappers ignore the gate-only durable handles.
#[derive(Clone, Debug)]
pub(crate) struct EventRecoveryScenarioFacts {
    pub task_id: Uuid,
    pub connector_id: String,
    pub configuration_version: u64,
    pub binding_id: String,
    pub provider_delivery_id: String,
    pub event_digest: String,
}

impl EventWaitFixture {
    async fn started_after_historical_event() -> Option<Self> {
        let database_url = std::env::var("DATABASE_URL").ok()?;
        Some(Self::started_after_historical_event_on(&database_url).await)
    }

    async fn started_after_historical_event_on(database_url: &str) -> Self {
        let store = Arc::new(PostgresStore::connect(database_url).await.unwrap());
        let owner = PrincipalId::new(format!("event-wait-owner-{}", Uuid::now_v7())).unwrap();
        let connector = owner.clone();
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
        let agent = AgentSelector {
            name: published.name,
            version: Some(published.version),
        };
        let task = store
            .submit_user_task(
                &owner,
                kiteframe::SubmitUserTask {
                    session_id: session.id.clone(),
                    agent: agent.clone(),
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
        Self {
            store,
            database_url: database_url.to_owned(),
            owner,
            connector,
            connector_id,
            event_type,
            session_id: session.id,
            task_id: task.id,
            agent,
            kernel,
            dispatcher,
        }
    }

    async fn close_session(&self) {
        self.store
            .close_session_and_cancel_work(self.session_id.clone(), &self.owner)
            .await
            .unwrap();
    }

    fn delivery(&self, delivery_id: &str) -> ReceiveConnectorEvent {
        event(
            self.connector_id.clone(),
            &self.event_type,
            delivery_id,
            "acme/widgets#142",
        )
    }

    /// Stops after the match commits and before the kernel consumes it.
    async fn reserve_without_resuming(&self, delivery_id: &str) {
        self.dispatcher
            .clone()
            .with_test_fault(Arc::new(EventWaitDispatcherTestFault::new(
                EventWaitDispatcherTestFaultPoint::AfterReservation,
            )))
            .receive(&self.connector, &self.delivery(delivery_id))
            .await
            .expect_err("the injected fault stops after the reservation");
        assert_eq!(self.dispatch_state(delivery_id).await, "reserved");
    }

    async fn dispatch_state(&self, delivery_id: &str) -> String {
        sqlx::query_scalar(
            "SELECT state FROM semantic_event_dispatches \
             WHERE connector_id = $1 AND provider_delivery_id = $2",
        )
        .bind(self.connector_id.as_str())
        .bind(delivery_id)
        .fetch_one(self.store.pool())
        .await
        .unwrap()
    }

    async fn task_revision(&self) -> u64 {
        self.store
            .get_agent_execution(self.session_id.clone(), self.task_id.clone())
            .await
            .unwrap()
            .task_revision
    }

    /// State, revision, and late-audit key of the task's event-wait command.
    async fn wait_command(&self) -> (String, i64, Option<String>) {
        let row = sqlx::query(
            "SELECT state, revision, completion_idempotency_key FROM agent_commands \
             WHERE task_id = $1 AND command_kind = 'wait_for_event'",
        )
        .bind(self.task_id.as_uuid())
        .fetch_one(self.store.pool())
        .await
        .unwrap();
        (
            row.get("state"),
            row.get("revision"),
            row.get("completion_idempotency_key"),
        )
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

    async fn recover(
        &self,
        dispatcher: &EventWaitDispatcher,
        limit: i64,
    ) -> kiteframe::EventWaitRecoveryReport {
        dispatcher
            .recover_for_connector(&self.connector_id, 1, limit)
            .await
            .unwrap()
    }

    async fn start_another_waiting_task(&self) -> kiteframe::UserTaskId {
        let (task_id, started) = self.try_start_another_waiting_task().await;
        started.unwrap();
        task_id
    }

    async fn try_start_another_waiting_task(
        &self,
    ) -> (kiteframe::UserTaskId, Result<(), StoreError>) {
        let task = self
            .store
            .submit_user_task(
                &self.owner,
                kiteframe::SubmitUserTask {
                    session_id: self.session_id.clone(),
                    agent: self.agent.clone(),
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
                            evidence: self.event_type.clone(),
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
        let started = self
            .kernel
            .start_agent(
                &self.owner,
                StartAgent {
                    session_id: self.session_id.clone(),
                    task_id: task.id.clone(),
                    expected_task_revision: 0,
                    expected_goal_revision: 0,
                    idempotency_key: IdempotencyKey::new(format!("start-{}", Uuid::now_v7()))
                        .unwrap(),
                },
            )
            .await
            .map(|_| ());
        (task.id, started)
    }

    /// Registers this fixture's event binding again under a connector that
    /// another principal owns.
    async fn register_foreign_duplicate(&self) {
        let foreign = PrincipalId::new(format!("event-foreign-{}", Uuid::now_v7())).unwrap();
        let connector_id =
            ConnectorId::new(format!("foreign-events-{}", Uuid::now_v7().simple())).unwrap();
        self.store
            .register_connector_configuration(
                &foreign,
                &registration(connector_id, &self.event_type),
            )
            .await
            .unwrap();
    }

    /// Replaces the owner's current binding with an inapplicable one.
    async fn withdraw_own_binding(&self) {
        let mut unrelated = registration(
            self.connector_id.clone(),
            &format!("review.unrelated{}.v1", Uuid::now_v7().simple()),
        );
        unrelated.idempotency_key = IdempotencyKey::new("withdraw-own-binding").unwrap();
        self.store
            .register_connector_configuration(&self.connector, &unrelated)
            .await
            .unwrap();
    }

    /// Leaves the durable rows as they were when selection ignored connector
    /// ownership: the task belongs to another principal and its wait is pinned
    /// to the connector `self.connector` owns.
    async fn hand_task_to_another_principal(&self) -> PrincipalId {
        let new_owner = PrincipalId::new(format!("event-victim-{}", Uuid::now_v7())).unwrap();
        let mut tx = self.store.pool().begin().await.unwrap();
        sqlx::query("ALTER TABLE user_tasks DISABLE TRIGGER user_tasks_reject_contract_update")
            .execute(&mut *tx)
            .await
            .unwrap();
        for (table, key) in [("sessions", "id"), ("user_tasks", "session_id")] {
            sqlx::query(&format!(
                "UPDATE {table} SET principal = $1 WHERE {key} = $2"
            ))
            .bind(new_owner.as_str())
            .bind(self.session_id.as_uuid())
            .execute(&mut *tx)
            .await
            .unwrap();
        }
        sqlx::query("ALTER TABLE user_tasks ENABLE TRIGGER user_tasks_reject_contract_update")
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        new_owner
    }
}

#[allow(dead_code)]
pub(crate) fn durable_event_wait_migration_pins_configuration_cursor_and_one_task_command() {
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

#[allow(dead_code)]
pub(crate) fn durable_event_dispatch_migration_pins_delivery_identity_binding_and_one_way_state() {
    let migration = std::fs::read_to_string("migrations/0025_durable_event_dispatches.sql")
        .expect("durable event-dispatch migration exists");
    for required in [
        "CREATE TABLE semantic_event_dispatches",
        "PRIMARY KEY (\n        connector_id,\n        configuration_version,\n        binding_id,\n        provider_delivery_id",
        "UNIQUE (matched_wait_id)",
        "REFERENCES semantic_event_deliveries(",
        "event_cursor",
        "state IN ('unreserved', 'reserved', 'unmatched')",
        "semantic_event_dispatches_validate_wait_binding",
        "semantic_event_dispatches_enforce_one_way_state",
        "semantic_event_dispatches_reject_delete",
    ] {
        assert!(
            migration.contains(required),
            "missing durable dispatch guard: {required}"
        );
    }
}

pub(crate) async fn scenario_accepted_event_dispatch_cannot_be_deleted_from_recovery() {
    let Some(fixture) = EventWaitFixture::started_after_historical_event().await else {
        eprintln!("SKIP event_waits: DATABASE_URL is not set");
        return;
    };
    let request = event(
        fixture.connector_id.clone(),
        &fixture.event_type,
        "delete-recovery-source",
        "acme/widgets#142",
    );
    fixture
        .store
        .receive_connector_event(&fixture.connector, &request)
        .await
        .unwrap();
    let deletion = sqlx::query(
        "DELETE FROM semantic_event_dispatches \
         WHERE connector_id = $1 AND configuration_version = 1 AND binding_id = 'review-changed' \
           AND provider_delivery_id = 'delete-recovery-source'",
    )
    .bind(fixture.connector_id.as_str())
    .execute(fixture.store.pool())
    .await
    .expect_err("accepted dispatch is the sole durable recovery source and is immutable");
    assert_eq!(
        deletion.as_database_error().unwrap().code().as_deref(),
        Some("55000")
    );
    let state: String = sqlx::query_scalar(
        "SELECT state FROM semantic_event_dispatches \
         WHERE connector_id = $1 AND configuration_version = 1 AND binding_id = 'review-changed' \
           AND provider_delivery_id = 'delete-recovery-source'",
    )
    .bind(fixture.connector_id.as_str())
    .fetch_one(fixture.store.pool())
    .await
    .expect("failed deletion leaves the durable recovery source in place");
    assert_eq!(state, "unreserved");
    assert!(matches!(
        fixture
            .dispatcher
            .receive(&fixture.connector, &request)
            .await
            .unwrap(),
        ConnectorEventReceipt::Accepted(receipt) if receipt.cursor == 2
    ));
}

pub(crate) async fn scenario_accepted_delivery_survives_a_process_boundary_before_reservation() {
    let _guard = recovery_test_guard().lock().await;
    let Some(fixture) = EventWaitFixture::started_after_historical_event().await else {
        eprintln!("SKIP event_waits: DATABASE_URL is not set");
        return;
    };
    let request = event(
        fixture.connector_id.clone(),
        &fixture.event_type,
        "accepted-before-reservation",
        "acme/widgets#142",
    );
    let receipt = fixture
        .store
        .receive_connector_event(&fixture.connector, &request)
        .await
        .expect("acceptance commits independently of a dispatcher process");
    let ConnectorEventReceipt::Accepted(accepted) = receipt else {
        panic!("the boundary delivery must be accepted");
    };
    assert_eq!(accepted.cursor, 2);

    let dispatch = sqlx::query(
        "SELECT state, event_cursor FROM semantic_event_dispatches \
         WHERE connector_id = $1 AND configuration_version = $2 AND binding_id = $3 \
           AND provider_delivery_id = $4",
    )
    .bind(fixture.connector_id.as_str())
    .bind(1_i64)
    .bind("review-changed")
    .bind("accepted-before-reservation")
    .fetch_one(fixture.store.pool())
    .await
    .expect("accepted delivery has an unreserved durable dispatch beside it");
    assert_eq!(dispatch.get::<String, _>("state"), "unreserved");
    assert_eq!(dispatch.get::<i64, _>("event_cursor"), 2);

    let restarted = fixture.restarted_dispatcher().await;
    let recovered = fixture.recover(&restarted, 8).await;
    assert_eq!(recovered.reconciled, 1);
    assert_eq!(recovered.resumed, 1);
    assert_eq!(fixture.recover(&restarted, 8).await.resumed, 0);
    assert_eq!(
        fixture
            .store
            .get_agent_execution(fixture.session_id.clone(), fixture.task_id.clone())
            .await
            .unwrap()
            .task_revision,
        2
    );
    let fingerprint = sqlx::query(
        "SELECT deliveries.outcome AS delivery_outcome, cursors.last_cursor, \
                dispatches.state, dispatches.matched_wait_id, waits.state AS wait_state, \
                commands.state AS command_state, tasks.revision AS task_revision, \
                transitions.source_event_id \
         FROM semantic_event_dispatches AS dispatches \
         JOIN semantic_event_deliveries AS deliveries \
           ON deliveries.connector_id = dispatches.connector_id \
          AND deliveries.configuration_version = dispatches.configuration_version \
          AND deliveries.binding_id = dispatches.binding_id \
          AND deliveries.provider_delivery_id = dispatches.provider_delivery_id \
          AND deliveries.event_cursor = dispatches.event_cursor \
         JOIN semantic_event_binding_cursors AS cursors \
           ON cursors.connector_id = dispatches.connector_id \
          AND cursors.configuration_version = dispatches.configuration_version \
          AND cursors.binding_id = dispatches.binding_id \
         JOIN durable_event_waits AS waits ON waits.id = dispatches.matched_wait_id \
         JOIN agent_commands AS commands \
           ON commands.task_id = waits.task_id AND commands.id = waits.command_id \
         JOIN user_tasks AS tasks ON tasks.id = waits.task_id \
         JOIN agent_transitions AS transitions \
           ON transitions.task_id = waits.task_id AND transitions.committed_task_revision = 2 \
         WHERE dispatches.connector_id = $1 AND dispatches.configuration_version = $2 \
           AND dispatches.binding_id = $3 AND dispatches.provider_delivery_id = $4",
    )
    .bind(fixture.connector_id.as_str())
    .bind(1_i64)
    .bind("review-changed")
    .bind("accepted-before-reservation")
    .fetch_one(fixture.store.pool())
    .await
    .unwrap();
    assert_eq!(fingerprint.get::<String, _>("delivery_outcome"), "accepted");
    assert_eq!(fingerprint.get::<i64, _>("last_cursor"), 2);
    assert_eq!(fingerprint.get::<String, _>("state"), "reserved");
    assert_eq!(fingerprint.get::<String, _>("wait_state"), "matched");
    assert_eq!(fingerprint.get::<String, _>("command_state"), "completed");
    assert_eq!(fingerprint.get::<i64, _>("task_revision"), 2);
    assert_eq!(
        fingerprint.get::<String, _>("source_event_id"),
        accepted.semantic_event_id()
    );
}

pub(crate) async fn scenario_recovery_drains_an_unmatched_dispatch_before_a_later_matchable_delivery()
 {
    let _guard = recovery_test_guard().lock().await;
    let Some(fixture) = EventWaitFixture::started_after_historical_event().await else {
        eprintln!("SKIP event_waits: DATABASE_URL is not set");
        return;
    };
    let unmatched = event(
        fixture.connector_id.clone(),
        &fixture.event_type,
        "unmatched-before-matchable",
        "acme/widgets#999",
    );
    fixture
        .store
        .receive_connector_event(&fixture.connector, &unmatched)
        .await
        .unwrap();
    let matchable = event(
        fixture.connector_id.clone(),
        &fixture.event_type,
        "matchable-after-unmatched",
        "acme/widgets#142",
    );
    fixture
        .store
        .receive_connector_event(&fixture.connector, &matchable)
        .await
        .unwrap();

    let restarted = fixture.restarted_dispatcher().await;
    let recovered = fixture.recover(&restarted, 8).await;
    assert_eq!(recovered.reconciled, 2);
    assert_eq!(recovered.resumed, 1);
    assert_eq!(
        fixture
            .store
            .get_agent_execution(fixture.session_id.clone(), fixture.task_id.clone())
            .await
            .unwrap()
            .task_revision,
        2
    );
    let states = sqlx::query(
        "SELECT provider_delivery_id, state FROM semantic_event_dispatches \
         WHERE connector_id = $1 AND configuration_version = 1 AND binding_id = 'review-changed' \
           AND provider_delivery_id IN ('unmatched-before-matchable', 'matchable-after-unmatched') \
         ORDER BY provider_delivery_id",
    )
    .bind(fixture.connector_id.as_str())
    .fetch_all(fixture.store.pool())
    .await
    .unwrap();
    assert_eq!(states.len(), 2);
    assert_eq!(
        states[0].get::<String, _>("provider_delivery_id"),
        "matchable-after-unmatched"
    );
    assert_eq!(states[0].get::<String, _>("state"), "reserved");
    assert_eq!(
        states[1].get::<String, _>("provider_delivery_id"),
        "unmatched-before-matchable"
    );
    assert_eq!(states[1].get::<String, _>("state"), "unmatched");
}

pub(crate) async fn scenario_durable_wait_ignores_history_then_resumes_its_expected_task_revision_once()
 {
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

pub(crate) async fn scenario_duplicate_delivery_loser_preserves_one_accepted_audit_and_one_task_transition()
 {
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

pub(crate) async fn scenario_concurrent_wait_registration_and_delivery_reservation_finish_without_double_match()
 {
    let Some(fixture) = EventWaitFixture::started_after_historical_event().await else {
        eprintln!("SKIP event_waits: DATABASE_URL is not set");
        return;
    };
    let request = event(
        fixture.connector_id.clone(),
        &fixture.event_type,
        "registration-ingress-race",
        "acme/widgets#142",
    );
    let dispatcher = fixture.dispatcher.clone();
    let connector = fixture.connector.clone();
    let (later_task, receipt) = tokio::time::timeout(StdDuration::from_secs(5), async {
        tokio::join!(
            fixture.start_another_waiting_task(),
            dispatcher.receive(&connector, &request),
        )
    })
    .await
    .expect("cursor registration and dispatch-first reservation do not deadlock");
    assert!(
        matches!(receipt.unwrap(), ConnectorEventReceipt::Accepted(receipt) if receipt.cursor == 2)
    );
    let dispatch = sqlx::query(
        "SELECT state, matched_wait_id FROM semantic_event_dispatches \
         WHERE connector_id = $1 AND configuration_version = 1 AND binding_id = 'review-changed' \
           AND provider_delivery_id = 'registration-ingress-race'",
    )
    .bind(fixture.connector_id.as_str())
    .fetch_one(fixture.store.pool())
    .await
    .unwrap();
    assert_eq!(dispatch.get::<String, _>("state"), "reserved");
    assert!(dispatch.get::<Option<Uuid>, _>("matched_wait_id").is_some());
    let matched_waits: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM durable_event_waits WHERE task_id IN ($1, $2) AND state = 'matched'",
    )
    .bind(fixture.task_id.as_uuid())
    .bind(later_task.as_uuid())
    .fetch_one(fixture.store.pool())
    .await
    .unwrap();
    assert_eq!(matched_waits, 1, "one delivery reserves exactly one wait");
    let transitions: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM agent_transitions WHERE task_id IN ($1, $2) AND committed_task_revision = 2",
    )
    .bind(fixture.task_id.as_uuid())
    .bind(later_task.as_uuid())
    .fetch_one(fixture.store.pool())
    .await
    .unwrap();
    assert_eq!(
        transitions, 1,
        "one delivery commits exactly one task transition"
    );
}

pub(crate) async fn scenario_conflicting_delivery_reuse_remains_an_audit_conflict_without_another_transition()
 {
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

pub(crate) async fn scenario_semantic_delivery_identity_keeps_distinct_deliveries_distinct_across_recovery()
 {
    let _guard = recovery_test_guard().lock().await;
    let Some(fixture) = EventWaitFixture::started_after_historical_event().await else {
        eprintln!("SKIP event_waits: DATABASE_URL is not set");
        return;
    };
    let recovered = event(
        fixture.connector_id.clone(),
        &fixture.event_type,
        "identity-recovered-delivery",
        "acme/widgets#142",
    );
    let fault = Arc::new(EventWaitDispatcherTestFault::new(
        EventWaitDispatcherTestFaultPoint::AfterReservation,
    ));
    assert!(matches!(
        fixture
            .dispatcher
            .clone()
            .with_test_fault(fault.clone())
            .receive(&fixture.connector, &recovered)
            .await,
        Err(StoreError::InvalidData(_))
    ));
    assert!(fault.fired(EventWaitDispatcherTestFaultPoint::AfterReservation));

    let restarted = fixture.restarted_dispatcher().await;
    assert_eq!(fixture.recover(&restarted, 8).await.resumed, 1);
    let recovered_source_event_id: String = sqlx::query_scalar(
        "SELECT source_event_id FROM agent_transitions \
         WHERE task_id = $1 AND committed_task_revision = 2",
    )
    .bind(fixture.task_id.as_uuid())
    .fetch_one(fixture.store.pool())
    .await
    .unwrap();
    assert!(matches!(
        restarted
            .receive(&fixture.connector, &recovered)
            .await
            .unwrap(),
        ConnectorEventReceipt::Accepted(receipt) if receipt.cursor == 2
    ));
    let recovered_transition_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM agent_transitions WHERE task_id = $1 AND committed_task_revision = 2",
    )
    .bind(fixture.task_id.as_uuid())
    .fetch_one(fixture.store.pool())
    .await
    .unwrap();
    assert_eq!(
        recovered_transition_count, 1,
        "a recovered delivery replay stays idempotent"
    );

    let normal_task_id = fixture.start_another_waiting_task().await;
    let normal = event(
        fixture.connector_id.clone(),
        &fixture.event_type,
        "identity-normal-delivery",
        "acme/widgets#142",
    );
    let accepted = fixture
        .dispatcher
        .receive(&fixture.connector, &normal)
        .await
        .unwrap();
    let ConnectorEventReceipt::Accepted(normal_receipt) = accepted else {
        panic!("the normal delivery must be accepted");
    };
    assert_eq!(normal_receipt.cursor, 3);
    let normal_source_event_id: String = sqlx::query_scalar(
        "SELECT source_event_id FROM agent_transitions \
         WHERE task_id = $1 AND committed_task_revision = 2",
    )
    .bind(normal_task_id.as_uuid())
    .fetch_one(fixture.store.pool())
    .await
    .unwrap();
    assert_eq!(normal_source_event_id, normal_receipt.semantic_event_id());
    assert_eq!(
        recovered_source_event_id,
        kiteframe::AcceptedSemanticEvent {
            connector_id: fixture.connector_id.clone(),
            configuration_version: 1,
            binding_id: "review-changed".to_owned(),
            provider_delivery_id: "identity-recovered-delivery".to_owned(),
            cursor: 2,
            event_digest: String::new(),
        }
        .semantic_event_id(),
        "recovery reconstructs the same immutable delivery identity"
    );
    assert_ne!(
        recovered_source_event_id, normal_source_event_id,
        "provider delivery identity, not normalized content, owns the task transition source"
    );

    assert!(matches!(
        fixture
            .dispatcher
            .receive(&fixture.connector, &normal)
            .await
            .unwrap(),
        ConnectorEventReceipt::Accepted(receipt) if receipt.cursor == 3
    ));
    let normal_transition_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM agent_transitions WHERE task_id = $1 AND committed_task_revision = 2",
    )
    .bind(normal_task_id.as_uuid())
    .fetch_one(fixture.store.pool())
    .await
    .unwrap();
    assert_eq!(
        normal_transition_count, 1,
        "an exact replay stays idempotent"
    );

    let mut conflicting = normal;
    conflicting.data = json!({"subject": "acme/widgets#142", "value": 2});
    assert!(matches!(
        fixture
            .dispatcher
            .receive(&fixture.connector, &conflicting)
            .await,
        Err(StoreError::IdempotencyConflict)
    ));
}

pub(crate) async fn scenario_restart_after_each_durable_event_boundary_recovers_one_existing_match_without_replay()
 {
    let _guard = recovery_test_guard().lock().await;
    for point in [
        EventWaitDispatcherTestFaultPoint::AfterAcceptance,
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
        assert_eq!(fixture.recover(&restarted, 8).await.resumed, 1);
        assert_eq!(fixture.recover(&restarted, 8).await.resumed, 0);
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

pub(crate) async fn scenario_stale_matched_wait_after_pause_resume_is_terminal_without_a_current_revision_transition()
-> Option<EventRecoveryScenarioFacts> {
    let _guard = recovery_test_guard().lock().await;
    let Some(fixture) = EventWaitFixture::started_after_historical_event().await else {
        eprintln!("SKIP event_waits: DATABASE_URL is not set");
        return None;
    };
    let request = event(
        fixture.connector_id.clone(),
        &fixture.event_type,
        "stale-after-pause-resume",
        "acme/widgets#142",
    );
    let fault = Arc::new(EventWaitDispatcherTestFault::new(
        EventWaitDispatcherTestFaultPoint::AfterReservation,
    ));
    assert!(matches!(
        fixture
            .dispatcher
            .clone()
            .with_test_fault(fault)
            .receive(&fixture.connector, &request)
            .await,
        Err(StoreError::InvalidData(_))
    ));
    let paused = fixture
        .kernel
        .pause_task(
            &fixture.owner,
            PauseUserTask {
                session_id: fixture.session_id.clone(),
                task_id: fixture.task_id.clone(),
                expected_task_revision: 1,
                expected_goal_revision: 0,
                reason: "stale delivery fence".to_owned(),
                idempotency_key: IdempotencyKey::new("pause-stale-event").unwrap(),
            },
        )
        .await
        .unwrap();
    assert_eq!(paused.task_revision, 2);
    let resumed = fixture
        .kernel
        .resume_task(
            &fixture.owner,
            ResumeUserTask {
                session_id: fixture.session_id.clone(),
                task_id: fixture.task_id.clone(),
                expected_task_revision: 2,
                expected_goal_revision: 1,
                idempotency_key: IdempotencyKey::new("resume-stale-event").unwrap(),
            },
        )
        .await
        .unwrap();
    assert_eq!(resumed.task_revision, 3);

    let restarted = fixture.restarted_dispatcher().await;
    assert_eq!(fixture.recover(&restarted, 8).await.resumed, 0);
    assert_eq!(
        fixture.recover(&restarted, 8).await.resumed,
        0,
        "the terminal stale dispatch is a repeated-recovery no-op"
    );
    let dispatch = sqlx::query(
        "SELECT state, reserved_task_revision, reserved_command_revision, stale_reason, stale_at \
         FROM semantic_event_dispatches \
         WHERE connector_id = $1 AND configuration_version = 1 AND binding_id = 'review-changed' \
           AND provider_delivery_id = 'stale-after-pause-resume'",
    )
    .bind(fixture.connector_id.as_str())
    .fetch_one(fixture.store.pool())
    .await
    .unwrap();
    assert_eq!(dispatch.get::<String, _>("state"), "stale");
    assert_eq!(dispatch.get::<i64, _>("reserved_task_revision"), 1);
    assert_eq!(dispatch.get::<i64, _>("reserved_command_revision"), 0);
    assert_eq!(
        dispatch.get::<String, _>("stale_reason"),
        "task_revision_mismatch"
    );
    assert!(
        dispatch
            .get::<Option<OffsetDateTime>, _>("stale_at")
            .is_some()
    );
    let matched_wait: String = sqlx::query_scalar(
        "SELECT state FROM durable_event_waits WHERE task_id = $1 AND matched_event_cursor = 2",
    )
    .bind(fixture.task_id.as_uuid())
    .fetch_one(fixture.store.pool())
    .await
    .unwrap();
    assert_eq!(
        matched_wait, "matched",
        "the wait remains immutable audit evidence"
    );
    assert_eq!(
        fixture
            .store
            .get_agent_execution(fixture.session_id.clone(), fixture.task_id.clone())
            .await
            .unwrap()
            .task_revision,
        3
    );
    let semantic_transitions: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM agent_transitions WHERE task_id = $1 AND source_event_id = $2",
    )
    .bind(fixture.task_id.as_uuid())
    .bind(
        kiteframe::AcceptedSemanticEvent {
            connector_id: fixture.connector_id.clone(),
            configuration_version: 1,
            binding_id: "review-changed".to_owned(),
            provider_delivery_id: "stale-after-pause-resume".to_owned(),
            cursor: 2,
            event_digest: String::new(),
        }
        .semantic_event_id(),
    )
    .fetch_one(fixture.store.pool())
    .await
    .unwrap();
    assert_eq!(semantic_transitions, 0);
    let command_claims: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM agent_task_events \
         WHERE task_id = $1 AND kind = 'command.claimed'",
    )
    .bind(fixture.task_id.as_uuid())
    .fetch_one(fixture.store.pool())
    .await
    .unwrap();
    assert_eq!(
        command_claims, 0,
        "the fenced recovery never claims the old command"
    );
    let event_digest: String = sqlx::query_scalar(
        "SELECT event_digest FROM semantic_event_deliveries \
         WHERE connector_id = $1 AND configuration_version = 1 AND binding_id = 'review-changed' \
           AND provider_delivery_id = 'stale-after-pause-resume'",
    )
    .bind(fixture.connector_id.as_str())
    .fetch_one(fixture.store.pool())
    .await
    .expect("stale recovery retains its accepted delivery digest");
    Some(EventRecoveryScenarioFacts {
        task_id: *fixture.task_id.as_uuid(),
        connector_id: fixture.connector_id.as_str().to_owned(),
        configuration_version: 1,
        binding_id: "review-changed".to_owned(),
        provider_delivery_id: "stale-after-pause-resume".to_owned(),
        event_digest,
    })
}

pub(crate) async fn scenario_paused_matched_wait_is_fenced_without_waiting_for_a_resume() {
    let _guard = recovery_test_guard().lock().await;
    let Some(fixture) = EventWaitFixture::started_after_historical_event().await else {
        eprintln!("SKIP event_waits: DATABASE_URL is not set");
        return;
    };
    let request = event(
        fixture.connector_id.clone(),
        &fixture.event_type,
        "stale-while-paused",
        "acme/widgets#142",
    );
    let fault = Arc::new(EventWaitDispatcherTestFault::new(
        EventWaitDispatcherTestFaultPoint::AfterReservation,
    ));
    assert!(matches!(
        fixture
            .dispatcher
            .clone()
            .with_test_fault(fault)
            .receive(&fixture.connector, &request)
            .await,
        Err(StoreError::InvalidData(_))
    ));
    fixture
        .kernel
        .pause_task(
            &fixture.owner,
            PauseUserTask {
                session_id: fixture.session_id.clone(),
                task_id: fixture.task_id.clone(),
                expected_task_revision: 1,
                expected_goal_revision: 0,
                reason: "pause stale delivery before recovery".to_owned(),
                idempotency_key: IdempotencyKey::new("pause-without-resume-stale-event").unwrap(),
            },
        )
        .await
        .unwrap();

    let restarted = fixture.restarted_dispatcher().await;
    assert_eq!(fixture.recover(&restarted, 8).await.resumed, 0);
    assert_eq!(fixture.recover(&restarted, 8).await.resumed, 0);
    let row = sqlx::query(
        "SELECT dispatches.state, dispatches.reserved_task_revision, \
                dispatches.reserved_command_revision, dispatches.stale_reason, \
                waits.state AS wait_state, tasks.revision AS task_revision, commands.state AS command_state \
         FROM semantic_event_dispatches dispatches \
         JOIN durable_event_waits waits ON waits.id = dispatches.matched_wait_id \
         JOIN user_tasks tasks ON tasks.id = waits.task_id \
         JOIN agent_commands commands ON commands.id = waits.command_id AND commands.task_id = waits.task_id \
         WHERE dispatches.connector_id = $1 AND dispatches.configuration_version = 1 \
           AND dispatches.binding_id = 'review-changed' \
           AND dispatches.provider_delivery_id = 'stale-while-paused'",
    )
    .bind(fixture.connector_id.as_str())
    .fetch_one(fixture.store.pool())
    .await
    .unwrap();
    assert_eq!(row.get::<String, _>("state"), "stale");
    assert_eq!(row.get::<i64, _>("reserved_task_revision"), 1);
    assert_eq!(row.get::<i64, _>("reserved_command_revision"), 0);
    assert_eq!(
        row.get::<String, _>("stale_reason"),
        "task_revision_mismatch"
    );
    assert_eq!(row.get::<String, _>("wait_state"), "matched");
    assert_eq!(row.get::<i64, _>("task_revision"), 2);
    assert_eq!(row.get::<String, _>("command_state"), "pending");
}

pub(crate) async fn scenario_stale_transition_cannot_mutate_its_reserved_wait_or_fence() {
    let Some(fixture) = EventWaitFixture::started_after_historical_event().await else {
        eprintln!("SKIP event_waits: DATABASE_URL is not set");
        return;
    };
    let request = event(
        fixture.connector_id.clone(),
        &fixture.event_type,
        "hostile-stale-mutation",
        "acme/widgets#142",
    );
    let fault = Arc::new(EventWaitDispatcherTestFault::new(
        EventWaitDispatcherTestFaultPoint::AfterReservation,
    ));
    assert!(matches!(
        fixture
            .dispatcher
            .clone()
            .with_test_fault(fault)
            .receive(&fixture.connector, &request)
            .await,
        Err(StoreError::InvalidData(_))
    ));
    let before = sqlx::query(
        "SELECT dispatches.state, dispatches.matched_wait_id, dispatches.reserved_at, \
                dispatches.reserved_task_revision, dispatches.reserved_command_revision, \
                waits.expected_task_revision, waits.expected_command_revision \
         FROM semantic_event_dispatches dispatches \
         JOIN durable_event_waits waits ON waits.id = dispatches.matched_wait_id \
         WHERE dispatches.connector_id = $1 AND dispatches.configuration_version = 1 \
           AND dispatches.binding_id = 'review-changed' \
           AND dispatches.provider_delivery_id = 'hostile-stale-mutation'",
    )
    .bind(fixture.connector_id.as_str())
    .fetch_one(fixture.store.pool())
    .await
    .unwrap();
    assert_eq!(
        before.get::<i64, _>("reserved_task_revision"),
        before.get::<i64, _>("expected_task_revision")
    );
    assert_eq!(
        before.get::<i64, _>("reserved_command_revision"),
        before.get::<i64, _>("expected_command_revision")
    );
    let hostile = sqlx::query(
        "UPDATE semantic_event_dispatches \
         SET state = 'stale', reserved_task_revision = reserved_task_revision + 1, \
             stale_reason = 'tampered', stale_at = CURRENT_TIMESTAMP \
         WHERE connector_id = $1 AND configuration_version = 1 \
           AND binding_id = 'review-changed' AND provider_delivery_id = 'hostile-stale-mutation'",
    )
    .bind(fixture.connector_id.as_str())
    .execute(fixture.store.pool())
    .await
    .expect_err("the only legal stale transition preserves the immutable reservation fence");
    assert_eq!(
        hostile.as_database_error().unwrap().code().as_deref(),
        Some("23514")
    );
    let after = sqlx::query(
        "SELECT state, matched_wait_id, reserved_at, reserved_task_revision, reserved_command_revision \
         FROM semantic_event_dispatches \
         WHERE connector_id = $1 AND configuration_version = 1 AND binding_id = 'review-changed' \
           AND provider_delivery_id = 'hostile-stale-mutation'",
    )
    .bind(fixture.connector_id.as_str())
    .fetch_one(fixture.store.pool())
    .await
    .unwrap();
    assert_eq!(
        after.get::<String, _>("state"),
        before.get::<String, _>("state")
    );
    assert_eq!(
        after.get::<Uuid, _>("matched_wait_id"),
        before.get::<Uuid, _>("matched_wait_id")
    );
    assert_eq!(
        after.get::<OffsetDateTime, _>("reserved_at"),
        before.get::<OffsetDateTime, _>("reserved_at")
    );
    assert_eq!(
        after.get::<i64, _>("reserved_task_revision"),
        before.get::<i64, _>("reserved_task_revision")
    );
    assert_eq!(
        after.get::<i64, _>("reserved_command_revision"),
        before.get::<i64, _>("reserved_command_revision")
    );
    let restarted = fixture.restarted_dispatcher().await;
    assert_eq!(
        fixture.recover(&restarted, 8).await.resumed,
        1,
        "the rejected hostile write leaves the original reservation recoverable"
    );
}

pub(crate) async fn scenario_reservation_trigger_rejects_pins_that_do_not_equal_the_matched_wait() {
    let Some(fixture) = EventWaitFixture::started_after_historical_event().await else {
        eprintln!("SKIP event_waits: DATABASE_URL is not set");
        return;
    };
    let request = event(
        fixture.connector_id.clone(),
        &fixture.event_type,
        "hostile-reservation-pins",
        "acme/widgets#142",
    );
    fixture
        .store
        .receive_connector_event(&fixture.connector, &request)
        .await
        .unwrap();
    let wait = sqlx::query(
        "SELECT id, expected_task_revision, expected_command_revision \
         FROM durable_event_waits WHERE task_id = $1 AND state = 'active'",
    )
    .bind(fixture.task_id.as_uuid())
    .fetch_one(fixture.store.pool())
    .await
    .unwrap();
    let rejected = sqlx::query(
        "UPDATE semantic_event_dispatches \
         SET state = 'reserved', matched_wait_id = $1, reserved_at = CURRENT_TIMESTAMP, \
             reserved_task_revision = $2, reserved_command_revision = $3 \
         WHERE connector_id = $4 AND configuration_version = 1 AND binding_id = 'review-changed' \
           AND provider_delivery_id = 'hostile-reservation-pins'",
    )
    .bind(wait.get::<Uuid, _>("id"))
    .bind(wait.get::<i64, _>("expected_task_revision") + 1)
    .bind(wait.get::<i64, _>("expected_command_revision"))
    .bind(fixture.connector_id.as_str())
    .execute(fixture.store.pool())
    .await
    .expect_err("a reserved dispatch must carry the exact matched wait fence");
    assert_eq!(
        rejected.as_database_error().unwrap().code().as_deref(),
        Some("23514")
    );
    let row = sqlx::query(
        "SELECT state, matched_wait_id, reserved_at, reserved_task_revision, reserved_command_revision \
         FROM semantic_event_dispatches \
         WHERE connector_id = $1 AND configuration_version = 1 AND binding_id = 'review-changed' \
           AND provider_delivery_id = 'hostile-reservation-pins'",
    )
    .bind(fixture.connector_id.as_str())
    .fetch_one(fixture.store.pool())
    .await
    .unwrap();
    assert_eq!(row.get::<String, _>("state"), "unreserved");
    assert!(row.get::<Option<Uuid>, _>("matched_wait_id").is_none());
    assert!(
        row.get::<Option<OffsetDateTime>, _>("reserved_at")
            .is_none()
    );
    assert!(
        row.get::<Option<i64>, _>("reserved_task_revision")
            .is_none()
    );
    assert!(
        row.get::<Option<i64>, _>("reserved_command_revision")
            .is_none()
    );
    let restarted = fixture.restarted_dispatcher().await;
    assert_eq!(
        fixture.recover(&restarted, 8).await.resumed,
        1,
        "the rejected hostile write leaves the accepted delivery available only to its owner runtime"
    );
}

pub(crate) async fn scenario_cancellation_after_reservation_wins_without_task_advancement_and_audits_late_event()
 {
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
    let dispatch_state: String = sqlx::query_scalar(
        "SELECT state FROM semantic_event_dispatches \
         WHERE connector_id = $1 AND configuration_version = 1 AND binding_id = 'review-changed' \
           AND provider_delivery_id = 'cancellation-race-delivery'",
    )
    .bind(fixture.connector_id.as_str())
    .fetch_one(fixture.store.pool())
    .await
    .unwrap();
    assert_eq!(dispatch_state, "reserved");
    let restarted = fixture.restarted_dispatcher().await;
    assert_eq!(
        fixture.recover(&restarted, 8).await.resumed,
        0,
        "a recorded late audit is not replayed or converted to stale"
    );
}

#[allow(dead_code)]
pub(crate) async fn scenario_session_closed_after_reservation_audits_the_event_late() {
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
    let connector = fixture.connector.clone();
    let request = fixture.delivery("close-after-reservation");
    let delivery = tokio::spawn(async move { dispatching.receive(&connector, &request).await });
    barrier.wait_until_entered().await;
    fixture.close_session().await;
    let closed_revision = fixture.task_revision().await;
    barrier.release();

    assert!(matches!(
        delivery.await.unwrap().unwrap(),
        ConnectorEventReceipt::Accepted(receipt) if receipt.cursor == 2
    ));
    let (state, revision, audit) = fixture.wait_command().await;
    assert_eq!(state, "cancelled");
    assert!(audit.is_some(), "the late event is audited once");
    assert_eq!(fixture.task_revision().await, closed_revision);
    let restarted = fixture.restarted_dispatcher().await;
    assert_eq!(fixture.recover(&restarted, 8).await.resumed, 0);
    assert_eq!(fixture.wait_command().await, (state, revision, audit));
}

#[allow(dead_code)]
pub(crate) async fn scenario_recovery_audits_a_match_stuck_behind_a_closed_session() {
    let _guard = recovery_test_guard().lock().await;
    let Some(fixture) = EventWaitFixture::started_after_historical_event().await else {
        eprintln!("SKIP event_waits: DATABASE_URL is not set");
        return;
    };
    fixture
        .reserve_without_resuming("stuck-behind-closed-session")
        .await;
    fixture.close_session().await;
    let closed_revision = fixture.task_revision().await;

    let restarted = fixture.restarted_dispatcher().await;
    assert_eq!(fixture.recover(&restarted, 8).await.resumed, 0);

    let audited = fixture.wait_command().await;
    assert_eq!(audited.0, "cancelled");
    assert!(audited.2.is_some(), "the late event is audited once");
    assert_eq!(fixture.task_revision().await, closed_revision);
    assert_eq!(fixture.recover(&restarted, 8).await.resumed, 0);
    assert_eq!(fixture.wait_command().await, audited);
}

#[allow(dead_code)]
pub(crate) async fn scenario_session_closed_after_the_claim_audits_the_event_late() {
    let Some(fixture) = EventWaitFixture::started_after_historical_event().await else {
        eprintln!("SKIP event_waits: DATABASE_URL is not set");
        return;
    };
    let dispatcher = EventWaitDispatcher::new(Arc::new(AgentKernel::with_test_runtime(
        fixture.store.clone(),
        Arc::new(SessionClosingRuntime {
            inner: EventWaitRuntime {
                event_type: fixture.event_type.clone(),
            },
            store: fixture.store.clone(),
            session_id: fixture.session_id.clone(),
            owner: fixture.owner.clone(),
        }),
        Arc::new(TaskOwnerAuthorizer::new(fixture.store.clone())),
    )));

    assert!(matches!(
        dispatcher
            .receive(&fixture.connector, &fixture.delivery("close-after-claim"))
            .await
            .unwrap(),
        ConnectorEventReceipt::Accepted(receipt) if receipt.cursor == 2
    ));

    let (state, _, audit) = fixture.wait_command().await;
    assert_eq!(state, "cancelled");
    assert!(audit.is_some(), "the late event is audited once");
}

#[allow(dead_code)]
pub(crate) async fn scenario_startup_recovery_passes_bad_event_rows_and_reaches_later_good_rows() {
    let Some(database) = IsolatedDatabase::create().await else {
        eprintln!("SKIP event_waits: DATABASE_URL is not set");
        return;
    };
    let mut unmatchable = Vec::new();
    for delivery in ["first-unmatchable", "second-unmatchable"] {
        let fixture = EventWaitFixture::started_after_historical_event_on(&database.url).await;
        fixture
            .store
            .receive_connector_event(&fixture.connector, &fixture.delivery(delivery))
            .await
            .unwrap();
        sqlx::query(
            "UPDATE durable_event_waits SET correlation_paths = '[\"/absent\"]' \
             WHERE task_id = $1",
        )
        .bind(fixture.task_id.as_uuid())
        .execute(fixture.store.pool())
        .await
        .unwrap();
        unmatchable.push((fixture, delivery));
    }
    let mut unreadable = Vec::new();
    for delivery in ["first-unreadable", "second-unreadable"] {
        let fixture = EventWaitFixture::started_after_historical_event_on(&database.url).await;
        fixture.reserve_without_resuming(delivery).await;
        sqlx::query("UPDATE agent_commands SET payload_digest = 'corrupt' WHERE task_id = $1")
            .bind(fixture.task_id.as_uuid())
            .execute(fixture.store.pool())
            .await
            .unwrap();
        unreadable.push((fixture, delivery));
    }
    let good = EventWaitFixture::started_after_historical_event_on(&database.url).await;
    good.store
        .receive_connector_event(&good.connector, &good.delivery("good-row"))
        .await
        .unwrap();

    for pass in 0..2 {
        tokio::time::timeout(StdDuration::from_secs(30), good.dispatcher.recover(1))
            .await
            .expect("recovery terminates while rows keep failing")
            .unwrap_or_else(|error| panic!("pass {pass} aborted: {error}"));
        assert_eq!(good.task_revision().await, 2);
        for (fixture, delivery) in &unmatchable {
            assert_eq!(fixture.dispatch_state(delivery).await, "unreserved");
        }
        for (fixture, delivery) in &unreadable {
            assert_eq!(fixture.dispatch_state(delivery).await, "reserved");
        }
    }
    database.drop().await;
}

#[allow(dead_code)]
pub(crate) async fn scenario_startup_event_recovery_reports_a_database_failure() {
    let Some(database) = IsolatedDatabase::create().await else {
        eprintln!("SKIP event_waits: DATABASE_URL is not set");
        return;
    };
    let fixture = EventWaitFixture::started_after_historical_event_on(&database.url).await;
    fixture
        .reserve_without_resuming("behind-database-failure")
        .await;
    let mut blocker = fixture.store.pool().begin().await.unwrap();
    sqlx::query("SELECT id FROM sessions WHERE id = $1 FOR UPDATE")
        .bind(fixture.session_id.as_uuid())
        .fetch_one(&mut *blocker)
        .await
        .unwrap();
    sqlx::query(&format!(
        "ALTER DATABASE \"{}\" SET lock_timeout = '100ms'",
        database.name
    ))
    .execute(fixture.store.pool())
    .await
    .unwrap();

    let recovered = fixture.restarted_dispatcher().await.recover(1).await;

    assert!(
        matches!(recovered, Err(StoreError::Database(_))),
        "unexpected recovery outcome: {recovered:?}"
    );
    blocker.rollback().await.unwrap();
    database.drop().await;
}

#[allow(dead_code)]
pub(crate) async fn scenario_a_foreign_event_binding_is_as_good_as_absent() {
    let Some(fixture) = EventWaitFixture::started_after_historical_event().await else {
        eprintln!("SKIP event_waits: DATABASE_URL is not set");
        return;
    };
    fixture.withdraw_own_binding().await;
    let (_, absent) = fixture.try_start_another_waiting_task().await;
    let absent = absent.expect_err("no connector binds the awaited event");
    fixture.register_foreign_duplicate().await;

    let (task_id, foreign) = fixture.try_start_another_waiting_task().await;

    let foreign = foreign.expect_err("a foreign binding is never selected");
    assert_eq!(format!("{foreign:?}"), format!("{absent:?}"));
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM durable_event_waits WHERE task_id = $1",
        )
        .bind(task_id.as_uuid())
        .fetch_one(fixture.store.pool())
        .await
        .unwrap(),
        0
    );
}

#[allow(dead_code)]
pub(crate) async fn scenario_a_foreign_duplicate_binding_leaves_the_owner_selection_unambiguous() {
    let Some(fixture) = EventWaitFixture::started_after_historical_event().await else {
        eprintln!("SKIP event_waits: DATABASE_URL is not set");
        return;
    };
    fixture.register_foreign_duplicate().await;

    let (task_id, started) = fixture.try_start_another_waiting_task().await;

    started.unwrap();
    assert_eq!(
        sqlx::query_scalar::<_, String>(
            "SELECT connector_id FROM durable_event_waits WHERE task_id = $1",
        )
        .bind(task_id.as_uuid())
        .fetch_one(fixture.store.pool())
        .await
        .unwrap(),
        fixture.connector_id.as_str()
    );
}

#[allow(dead_code)]
pub(crate) async fn scenario_a_wait_pinned_to_a_foreign_connector_never_matches() {
    let Some(fixture) = EventWaitFixture::started_after_historical_event().await else {
        eprintln!("SKIP event_waits: DATABASE_URL is not set");
        return;
    };
    fixture.hand_task_to_another_principal().await;

    assert!(matches!(
        fixture
            .dispatcher
            .receive(&fixture.connector, &fixture.delivery("foreign-active-wait"))
            .await
            .unwrap(),
        ConnectorEventReceipt::Accepted(receipt) if receipt.cursor == 2
    ));

    assert_eq!(
        fixture.dispatch_state("foreign-active-wait").await,
        "unmatched"
    );
    assert_eq!(fixture.task_revision().await, 1);
    assert_eq!(
        fixture.wait_command().await,
        ("pending".to_owned(), 0, None)
    );
}

#[allow(dead_code)]
pub(crate) async fn scenario_a_match_from_a_foreign_connector_ends_stale_without_advancing_the_task()
 {
    let _guard = recovery_test_guard().lock().await;
    let Some(fixture) = EventWaitFixture::started_after_historical_event().await else {
        eprintln!("SKIP event_waits: DATABASE_URL is not set");
        return;
    };
    fixture.reserve_without_resuming("foreign-match").await;
    fixture.hand_task_to_another_principal().await;

    let restarted = fixture.restarted_dispatcher().await;
    assert_eq!(fixture.recover(&restarted, 1).await.resumed, 0);

    assert_eq!(fixture.dispatch_state("foreign-match").await, "stale");
    assert_eq!(fixture.task_revision().await, 1);
    assert_eq!(
        fixture.wait_command().await,
        ("pending".to_owned(), 0, None)
    );
}

#[allow(dead_code)]
pub(crate) async fn scenario_a_match_from_a_foreign_connector_is_not_audited_on_a_closed_session() {
    let _guard = recovery_test_guard().lock().await;
    let Some(fixture) = EventWaitFixture::started_after_historical_event().await else {
        eprintln!("SKIP event_waits: DATABASE_URL is not set");
        return;
    };
    fixture
        .reserve_without_resuming("foreign-match-closed")
        .await;
    let task_owner = fixture.hand_task_to_another_principal().await;
    fixture
        .store
        .close_session_and_cancel_work(fixture.session_id.clone(), &task_owner)
        .await
        .unwrap();

    let restarted = fixture.restarted_dispatcher().await;
    assert_eq!(fixture.recover(&restarted, 1).await.resumed, 0);

    assert_eq!(
        fixture.dispatch_state("foreign-match-closed").await,
        "stale"
    );
    assert_eq!(
        fixture.wait_command().await,
        ("cancelled".to_owned(), 1, None),
        "foreign event data never reaches the owner's command"
    );
}

/// Runs recovery over every row of a database, so it needs one of its own.
#[allow(dead_code)]
struct IsolatedDatabase {
    name: String,
    admin_url: String,
    url: String,
}

#[allow(dead_code)]
impl IsolatedDatabase {
    async fn create() -> Option<Self> {
        let mut admin = url::Url::parse(&std::env::var("DATABASE_URL").ok()?).unwrap();
        admin.set_path("/postgres");
        let name = format!("kiteframe_events_{}", Uuid::now_v7().simple());
        let admin_url = admin.to_string();
        let pool = sqlx::PgPool::connect(&admin_url).await.unwrap();
        sqlx::query(&format!("CREATE DATABASE \"{name}\""))
            .execute(&pool)
            .await
            .unwrap();
        admin.set_path(&format!("/{name}"));
        Some(Self {
            name,
            admin_url,
            url: admin.to_string(),
        })
    }

    async fn drop(self) {
        let pool = sqlx::PgPool::connect(&self.admin_url).await.unwrap();
        sqlx::query(&format!("DROP DATABASE \"{}\" WITH (FORCE)", self.name))
            .execute(&pool)
            .await
            .unwrap();
    }
}

/// Closes the session after the kernel has read a live task and before it
/// commits that task's transition.
#[allow(dead_code)]
struct SessionClosingRuntime {
    inner: EventWaitRuntime,
    store: Arc<PostgresStore>,
    session_id: kiteframe::SessionId,
    owner: PrincipalId,
}

impl AgentRuntime for SessionClosingRuntime {
    fn validate_agent(&self, definition: &CompiledDefinition) -> Result<(), AgentRuntimeError> {
        self.inner.validate_agent(definition)
    }

    fn start(&self, input: RuntimeStart<'_>) -> Result<RuntimeTransition, AgentRuntimeError> {
        self.inner.start(input)
    }

    fn handle(&self, input: RuntimeHandle<'_>) -> Result<RuntimeTransition, AgentRuntimeError> {
        tokio::task::block_in_place(|| {
            tokio::runtime::Handle::current().block_on(
                self.store
                    .close_session_and_cancel_work(self.session_id.clone(), &self.owner),
            )
        })
        .unwrap();
        self.inner.handle(input)
    }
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

#[allow(dead_code)] // Called by the isolated cumulative gate's test module.
pub(crate) async fn run_slice4_release_event_recovery_scenarios() -> EventRecoveryScenarioFacts {
    scenario_accepted_event_dispatch_cannot_be_deleted_from_recovery().await;
    scenario_accepted_delivery_survives_a_process_boundary_before_reservation().await;
    scenario_recovery_drains_an_unmatched_dispatch_before_a_later_matchable_delivery().await;
    scenario_durable_wait_ignores_history_then_resumes_its_expected_task_revision_once().await;
    scenario_duplicate_delivery_loser_preserves_one_accepted_audit_and_one_task_transition().await;
    scenario_concurrent_wait_registration_and_delivery_reservation_finish_without_double_match()
        .await;
    scenario_conflicting_delivery_reuse_remains_an_audit_conflict_without_another_transition()
        .await;
    scenario_semantic_delivery_identity_keeps_distinct_deliveries_distinct_across_recovery().await;
    scenario_restart_after_each_durable_event_boundary_recovers_one_existing_match_without_replay()
        .await;
    let stale =
        scenario_stale_matched_wait_after_pause_resume_is_terminal_without_a_current_revision_transition()
            .await
            .expect("release gate requires its helper-issued database URL");
    scenario_paused_matched_wait_is_fenced_without_waiting_for_a_resume().await;
    scenario_stale_transition_cannot_mutate_its_reserved_wait_or_fence().await;
    scenario_reservation_trigger_rejects_pins_that_do_not_equal_the_matched_wait().await;
    scenario_cancellation_after_reservation_wins_without_task_advancement_and_audits_late_event()
        .await;
    stale
}
