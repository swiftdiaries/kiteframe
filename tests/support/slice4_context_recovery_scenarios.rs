#![cfg(feature = "test-support")]

use std::collections::BTreeMap;
use std::sync::Arc;

use kiteframe::dsl::{CompiledDefinition, Limits, compile};
use kiteframe::ingress::{
    ContextArtifactSubmission, ContextDefinition, ContextPluginUnavailable, ContextRole,
    OpaqueStorageReference, ResolveContext,
};
use kiteframe::{
    AgentCommandId, AgentKernel, AgentRuntime, AgentRuntimeError, AgentSelector, CancelUserTask,
    CatalogTool, ClaimAgentCommand, ClosedSchema, CompleteAgentCommand, ConnectorConfiguration,
    ConnectorId, ConnectorLimits, ConnectorRole, ContextResultDispatcher,
    ContextResultDispatcherTestFault, ContextResultDispatcherTestFaultPoint, CreateSession,
    EffectKind, GoalContract, IdempotencyKey, KernelCommand, KernelCommandPayload, KiteFrameId,
    KiteFrameSnapshot, KiteFrameState, KiteRuntimeState, PostgresStore, PrincipalId,
    RecoverySupport, RegisterConnectorConfiguration, RequestApproval, RequestContext,
    RuntimeCeilings, RuntimeCommandKey, RuntimeDisposition, RuntimeEvent, RuntimeHandle,
    RuntimeStart, RuntimeStateSnapshot, RuntimeTransition, StartAgent, SuccessCriterion,
    TaskOwnerAuthorizer, TaskPreferences, TaskTarget, ToolCatalogSnapshot, canonical_sha256,
};
use serde_json::json;
use sqlx::Row;
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

/// Durable handles from every context-recovery branch that the cumulative gate
/// fingerprints after this runner has exercised the production paths.
#[derive(Clone, Debug)]
pub(crate) struct ContextRecoveryScenarioFacts {
    pub reservation_pin: ContextRecoveryFact,
    pub drift_replay: ContextRecoveryFact,
    pub post_claim_replay: ContextRecoveryFact,
    pub fresh_store_recovery: ContextRecoveryFact,
    pub cancelled_late_result: ContextRecoveryFact,
}

#[derive(Clone, Debug)]
pub(crate) struct ContextRecoveryFact {
    pub task_id: Uuid,
    pub command_id: Uuid,
    pub reservation_id: Uuid,
    pub result_dispatch_id: Option<Uuid>,
    pub artifact_id: Option<Uuid>,
    pub expected_task_revision: i64,
    pub expected_command_revision: i64,
    pub task_revision: i64,
    pub command_revision: i64,
    pub dispatch_state: Option<String>,
}

struct ContextFixture {
    store: Arc<PostgresStore>,
    owner: PrincipalId,
    connector: PrincipalId,
    connector_id: ConnectorId,
    evidence_type: String,
    agent: AgentSelector,
    session_id: kiteframe::SessionId,
    task_id: kiteframe::UserTaskId,
    command_id: AgentCommandId,
}

impl ContextFixture {
    async fn pending(store: Arc<PostgresStore>) -> Self {
        let owner = PrincipalId::new(format!("slice4-context-owner-{}", Uuid::now_v7()))
            .expect("generated owner is valid");
        let session = store
            .create_session(CreateSession {
                principal: owner.clone(),
                working_directory: "/slice4-context-recovery".to_owned(),
                retention_until: OffsetDateTime::now_utc() + Duration::days(1),
            })
            .await
            .expect("context fixture session persists");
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
            .expect("fixture catalog tool is valid")],
        )
        .expect("fixture catalog is valid");
        store
            .append_catalog_epoch(&catalog)
            .await
            .expect("fixture catalog persists");
        let evidence_type = format!("review.thread.x{}.v1", Uuid::now_v7().simple());
        let definition = compiled_agent(&catalog, &evidence_type);
        let published = store
            .publish(session.id.clone(), &definition, &definition.source)
            .await
            .expect("fixture agent publishes");
        let agent = AgentSelector {
            name: published.name.clone(),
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
                    goal: goal(&evidence_type),
                    idempotency_key: IdempotencyKey::new(format!("task-{}", Uuid::now_v7()))
                        .expect("generated task idempotency key is valid"),
                },
            )
            .await
            .expect("fixture task persists");
        let connector = PrincipalId::new(format!("slice4-context-connector-{}", Uuid::now_v7()))
            .expect("generated connector principal is valid");
        let connector_id = ConnectorId::new(format!("review-context-{}", Uuid::now_v7().simple()))
            .expect("generated connector id is valid");
        store
            .register_connector_configuration(
                &connector,
                &context_registration(connector_id.clone(), &evidence_type),
            )
            .await
            .expect("fixture context connector registers");
        let kernel = AgentKernel::with_test_runtime(
            store.clone(),
            Arc::new(ContextRequestRuntime {
                evidence_type: evidence_type.clone(),
            }),
            Arc::new(TaskOwnerAuthorizer::new(store.clone())),
        );
        kernel
            .start_agent(
                &owner,
                StartAgent {
                    session_id: session.id.clone(),
                    task_id: task.id.clone(),
                    expected_task_revision: 0,
                    expected_goal_revision: 0,
                    idempotency_key: IdempotencyKey::new(format!("start-{}", Uuid::now_v7()))
                        .expect("generated start idempotency key is valid"),
                },
            )
            .await
            .expect("fixture agent starts and reserves context");
        let command_id = AgentCommandId::new(
            sqlx::query_scalar(
                "SELECT id FROM agent_commands WHERE task_id = $1 AND command_kind = 'request_context'",
            )
            .bind(task.id.as_uuid())
            .fetch_one(store.pool())
            .await
            .expect("fixture has one request context command"),
        );
        Self {
            store,
            owner,
            connector,
            connector_id,
            evidence_type,
            agent,
            session_id: session.id,
            task_id: task.id,
            command_id,
        }
    }

    fn request(&self, key: &str) -> ResolveContext {
        ResolveContext {
            connector_id: self.connector_id.clone(),
            configuration_version: 1,
            context_role_id: "review-context".to_owned(),
            session_id: self.session_id.clone(),
            task_id: self.task_id.clone(),
            command_id: self.command_id.clone(),
            expected_command_revision: 0,
            idempotency_key: IdempotencyKey::new(key).expect("scenario idempotency key is valid"),
            artifact: ContextArtifactSubmission {
                metadata: json!({"text": "review thread summary"}),
                classification: "internal".to_owned(),
                storage_reference: OpaqueStorageReference::new("context/review-thread-142")
                    .expect("fixture storage reference is opaque and valid"),
                expires_at: "2099-01-01T00:00:00Z".to_owned(),
                source_digest: digest('a'),
                derived_digest: digest('b'),
                complete_digest: digest('c'),
            },
        }
    }

    fn unavailable(&self, key: &str, retry_after_seconds: u32) -> ContextPluginUnavailable {
        ContextPluginUnavailable {
            connector_id: self.connector_id.clone(),
            configuration_version: 1,
            context_role_id: "review-context".to_owned(),
            session_id: self.session_id.clone(),
            task_id: self.task_id.clone(),
            command_id: self.command_id.clone(),
            expected_command_revision: 0,
            idempotency_key: IdempotencyKey::new(key).expect("scenario idempotency key is valid"),
            retry_after_seconds,
        }
    }

    async fn start_approval_then_context_task(
        &self,
    ) -> (
        Arc<AgentKernel>,
        kiteframe::UserTaskId,
        kiteframe::AgentCommandView,
    ) {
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
                    goal: goal(&self.evidence_type),
                    idempotency_key: IdempotencyKey::new(format!("task-{}", Uuid::now_v7()))
                        .expect("generated task idempotency key is valid"),
                },
            )
            .await
            .expect("approval/context fixture task persists");
        let kernel = Arc::new(AgentKernel::with_test_runtime(
            self.store.clone(),
            Arc::new(ApprovalThenContextRuntime {
                evidence_type: self.evidence_type.clone(),
            }),
            Arc::new(TaskOwnerAuthorizer::new(self.store.clone())),
        ));
        kernel
            .start_agent(
                &self.owner,
                StartAgent {
                    session_id: self.session_id.clone(),
                    task_id: task.id.clone(),
                    expected_task_revision: 0,
                    expected_goal_revision: 0,
                    idempotency_key: IdempotencyKey::new(format!("start-{}", Uuid::now_v7()))
                        .expect("generated start idempotency key is valid"),
                },
            )
            .await
            .expect("approval/context fixture starts");
        let command = self
            .store
            .dispatchable_agent_commands_for_task(&task.id, 64)
            .await
            .expect("approval command is dispatchable")
            .into_iter()
            .next()
            .expect("fixture finds its approval command");
        let claimed = self
            .store
            .claim_agent_command(ClaimAgentCommand {
                session_id: self.session_id.clone(),
                task_id: task.id.clone(),
                command_id: command.id,
                expected_command_revision: command.revision,
                claimant: "slice4-context-recovery".to_owned(),
                idempotency_key: IdempotencyKey::new(format!("claim-{}", Uuid::now_v7()))
                    .expect("generated claim idempotency key is valid"),
            })
            .await
            .expect("approval command claims");
        (kernel, task.id, claimed)
    }
}

/// Exercises all durable Context receipt/recovery boundaries on the caller's
/// fresh database. No production behavior is emulated here.
pub(crate) async fn run_slice4_release_context_recovery_scenarios(
    store: Arc<PostgresStore>,
    database_url: &str,
) -> ContextRecoveryScenarioFacts {
    ContextRecoveryScenarioFacts {
        reservation_pin: scenario_reservation_pin(store.clone()).await,
        post_claim_replay: scenario_post_claim_replay(store.clone()).await,
        fresh_store_recovery: scenario_fresh_store_receipt_recovery(store.clone(), database_url)
            .await,
        cancelled_late_result: scenario_cancelled_late_result(store.clone()).await,
        drift_replay: scenario_configuration_drift_and_exact_replay(store).await,
    }
}

async fn scenario_reservation_pin(store: Arc<PostgresStore>) -> ContextRecoveryFact {
    let fixture = ContextFixture::pending(store).await;
    let reservation = sqlx::query(
        "SELECT id, connector_id, configuration_version, context_role_id, evidence_type, \
                request_context_digest, expected_task_revision, expected_command_revision \
         FROM context_command_reservations WHERE task_id = $1 AND command_id = $2",
    )
    .bind(fixture.task_id.as_uuid())
    .bind(fixture.command_id.as_uuid())
    .fetch_one(fixture.store.pool())
    .await
    .expect("RequestContext creation has one pinned reservation");
    assert_eq!(
        reservation.get::<String, _>("connector_id"),
        fixture.connector_id.as_str()
    );
    assert_eq!(reservation.get::<i64, _>("configuration_version"), 1);
    assert_eq!(
        reservation.get::<String, _>("context_role_id"),
        "review-context"
    );
    assert_eq!(
        reservation.get::<String, _>("evidence_type"),
        fixture.evidence_type
    );
    assert_eq!(reservation.get::<i64, _>("expected_task_revision"), 1);
    assert_eq!(reservation.get::<i64, _>("expected_command_revision"), 0);
    assert_eq!(
        reservation.get::<String, _>("request_context_digest"),
        canonical_sha256(&json!({
            "evidenceType": fixture.evidence_type,
            "subject": {"repository": "acme/widgets", "pullRequest": 142}
        }))
        .expect("request context digest is canonical")
    );
    let reservation_id = reservation.get::<Uuid, _>("id");
    let mutation = sqlx::query(
        "UPDATE context_command_reservations SET evidence_type = 'changed.v1' WHERE id = $1",
    )
    .bind(reservation_id)
    .execute(fixture.store.pool())
    .await
    .expect_err("context reservations are immutable");
    let mutation_code = mutation
        .as_database_error()
        .and_then(|error| error.code().map(|code| code.into_owned()));
    assert_eq!(mutation_code.as_deref(), Some("55000"));
    fact_for(
        &fixture.store,
        *fixture.task_id.as_uuid(),
        *fixture.command_id.as_uuid(),
        reservation_id,
        None,
    )
    .await
}

async fn scenario_configuration_drift_and_exact_replay(
    store: Arc<PostgresStore>,
) -> ContextRecoveryFact {
    let fixture = ContextFixture::pending(store).await;
    let mut reregistered =
        context_registration(fixture.connector_id.clone(), &fixture.evidence_type);
    reregistered.idempotency_key = IdempotencyKey::new("slice4-register-context-role-v2")
        .expect("scenario idempotency key is valid");
    assert_eq!(
        fixture
            .store
            .register_connector_configuration(&fixture.connector, &reregistered)
            .await
            .expect("configuration drift version registers")
            .version,
        2
    );
    let mut drifted = fixture.request("slice4-context-reservation-drift-resolution");
    drifted.configuration_version = 2;
    assert!(matches!(
        fixture.store.resolve_context(&fixture.connector, &drifted).await,
        Err(kiteframe::StoreError::AgentTransitionInvalid(message))
            if message == "context receipt does not match the pinned reservation"
    ));
    let mut drifted_unavailable =
        fixture.unavailable("slice4-context-reservation-drift-unavailable", 30);
    drifted_unavailable.configuration_version = 2;
    assert!(matches!(
        fixture
            .store
            .record_context_plugin_unavailable(&fixture.connector, &drifted_unavailable)
            .await,
        Err(kiteframe::StoreError::AgentTransitionInvalid(message))
            if message == "context receipt does not match the pinned reservation"
    ));
    let exact = fixture.request("slice4-context-reservation-exact");
    let first = fixture
        .store
        .resolve_context(&fixture.connector, &exact)
        .await
        .expect("exact creation-time reservation receipt commits");
    assert_eq!(
        fixture
            .store
            .resolve_context(&fixture.connector, &exact)
            .await
            .expect("exact receipt replays"),
        first
    );
    let reservation_id = reservation_id(
        &fixture.store,
        *fixture.task_id.as_uuid(),
        *fixture.command_id.as_uuid(),
    )
    .await;
    let fact = fact_for(
        &fixture.store,
        *fixture.task_id.as_uuid(),
        *fixture.command_id.as_uuid(),
        reservation_id,
        Some(first.artifact_id),
    )
    .await;
    assert_eq!(fact.dispatch_state.as_deref(), Some("reserved"));
    fact
}

async fn scenario_post_claim_replay(store: Arc<PostgresStore>) -> ContextRecoveryFact {
    let fixture = ContextFixture::pending(store).await;
    let (kernel, task_id, approval) = fixture.start_approval_then_context_task().await;
    complete_approval(
        &fixture,
        &kernel,
        &task_id,
        approval,
        "slice4-open-context-result-dispatch",
    )
    .await;
    let command_id = context_command_id(&fixture.store, *task_id.as_uuid()).await;
    let mut request = fixture.request("slice4-complete-context-result-dispatch");
    request.task_id = task_id.clone();
    request.command_id = command_id.clone();
    let artifact = fixture
        .store
        .resolve_context(&fixture.connector, &request)
        .await
        .expect("context receipt commits before dispatcher claim");
    let after_claim_fault = Arc::new(ContextResultDispatcherTestFault::new(
        ContextResultDispatcherTestFaultPoint::AfterClaim,
    ));
    assert!(
        ContextResultDispatcher::new(kernel.clone())
            .with_test_fault(after_claim_fault)
            .dispatch_artifact(artifact.artifact_id)
            .await
            .is_err(),
        "post-claim fault leaves durable recovery work"
    );
    assert_eq!(
        command_state(&fixture.store, *command_id.as_uuid()).await,
        "claimed"
    );
    let dispatcher = ContextResultDispatcher::new(kernel);
    let recovery = dispatcher.clone();
    let direct = dispatcher.clone();
    let (recovered, dispatched) = tokio::join!(
        recovery.recover(1),
        direct.dispatch_artifact(artifact.artifact_id),
    );
    assert!(recovered.expect("recovery query succeeds").resumed <= 1);
    dispatched.expect("direct replay races safely with recovery");
    dispatcher
        .dispatch_artifact(artifact.artifact_id)
        .await
        .expect("completed artifact replay is a no-op");
    let reservation_id =
        reservation_id(&fixture.store, *task_id.as_uuid(), *command_id.as_uuid()).await;
    let fact = fact_for(
        &fixture.store,
        *task_id.as_uuid(),
        *command_id.as_uuid(),
        reservation_id,
        Some(artifact.artifact_id),
    )
    .await;
    assert_eq!(fact.task_revision, 3);
    assert_eq!(fact.command_revision, 2);
    assert_eq!(fact.dispatch_state.as_deref(), Some("completed"));
    fact
}

async fn scenario_fresh_store_receipt_recovery(
    store: Arc<PostgresStore>,
    database_url: &str,
) -> ContextRecoveryFact {
    let fixture = ContextFixture::pending(store).await;
    let (kernel, task_id, approval) = fixture.start_approval_then_context_task().await;
    complete_approval(
        &fixture,
        &kernel,
        &task_id,
        approval,
        "slice4-open-context-receipt-recovery",
    )
    .await;
    let command_id = context_command_id(&fixture.store, *task_id.as_uuid()).await;
    let mut request = fixture.request("slice4-receipt-commit-recovery");
    request.task_id = task_id.clone();
    request.command_id = command_id.clone();
    let artifact = fixture
        .store
        .resolve_context(&fixture.connector, &request)
        .await
        .expect("receipt commits before fresh store recovery");
    let reopened_store = Arc::new(
        PostgresStore::connect(database_url)
            .await
            .expect("fresh store reconnects after receipt commit"),
    );
    let reopened_kernel = Arc::new(AgentKernel::with_test_runtime(
        reopened_store.clone(),
        Arc::new(ApprovalThenContextRuntime {
            evidence_type: fixture.evidence_type.clone(),
        }),
        Arc::new(TaskOwnerAuthorizer::new(reopened_store.clone())),
    ));
    let dispatcher = ContextResultDispatcher::new(reopened_kernel);
    assert_eq!(
        dispatcher
            .recover(1)
            .await
            .expect("fresh dispatcher recovery succeeds")
            .resumed,
        1
    );
    assert_eq!(
        dispatcher
            .recover(1)
            .await
            .expect("completed recovery scan succeeds")
            .resumed,
        0
    );
    let reservation_id =
        reservation_id(&reopened_store, *task_id.as_uuid(), *command_id.as_uuid()).await;
    let fact = fact_for(
        &reopened_store,
        *task_id.as_uuid(),
        *command_id.as_uuid(),
        reservation_id,
        Some(artifact.artifact_id),
    )
    .await;
    assert_eq!(fact.task_revision, 3);
    assert_eq!(fact.command_revision, 2);
    assert_eq!(fact.dispatch_state.as_deref(), Some("completed"));
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM context_artifacts WHERE id = $1")
            .bind(artifact.artifact_id)
            .fetch_one(reopened_store.pool())
            .await
            .expect("artifact count reads"),
        1,
        "fresh recovery consumes the committed receipt and never replays the connector"
    );
    fact
}

async fn scenario_cancelled_late_result(store: Arc<PostgresStore>) -> ContextRecoveryFact {
    let fixture = ContextFixture::pending(store).await;
    let artifact = fixture
        .store
        .resolve_context(
            &fixture.connector,
            &fixture.request("slice4-late-context-result"),
        )
        .await
        .expect("receipt commits before cancellation");
    let kernel = Arc::new(AgentKernel::with_test_runtime(
        fixture.store.clone(),
        Arc::new(ContextRequestRuntime {
            evidence_type: fixture.evidence_type.clone(),
        }),
        Arc::new(TaskOwnerAuthorizer::new(fixture.store.clone())),
    ));
    let cancelled = kernel
        .cancel_task(
            &fixture.owner,
            CancelUserTask {
                session_id: fixture.session_id.clone(),
                task_id: fixture.task_id.clone(),
                expected_task_revision: 1,
                expected_goal_revision: 0,
                reason: Some("operator cancellation wins".to_owned()),
                idempotency_key: IdempotencyKey::new("slice4-cancel-late-context-result")
                    .expect("scenario idempotency key is valid"),
            },
        )
        .await
        .expect("cancellation wins before the late context result");
    ContextResultDispatcher::new(kernel)
        .dispatch_artifact(artifact.artifact_id)
        .await
        .expect("late artifact is durably audited without advancing task");
    let reservation_id = reservation_id(
        &fixture.store,
        *fixture.task_id.as_uuid(),
        *fixture.command_id.as_uuid(),
    )
    .await;
    let fact = fact_for(
        &fixture.store,
        *fixture.task_id.as_uuid(),
        *fixture.command_id.as_uuid(),
        reservation_id,
        Some(artifact.artifact_id),
    )
    .await;
    assert_eq!(
        fact.task_revision,
        i64::try_from(cancelled.task_revision).expect("cancelled revision fits i64")
    );
    assert_eq!(fact.dispatch_state.as_deref(), Some("late"));
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT state FROM user_tasks WHERE id = $1")
            .bind(fixture.task_id.as_uuid())
            .fetch_one(fixture.store.pool())
            .await
            .expect("cancelled task lifecycle reads"),
        "cancelled"
    );
    fact
}

async fn complete_approval(
    fixture: &ContextFixture,
    kernel: &AgentKernel,
    task_id: &kiteframe::UserTaskId,
    approval: kiteframe::AgentCommandView,
    event_id: &str,
) {
    kernel
        .complete_command(
            &fixture.owner,
            CompleteAgentCommand {
                session_id: fixture.session_id.clone(),
                task_id: task_id.clone(),
                command_id: approval.id.clone(),
                expected_command_revision: approval.revision,
                idempotency_key: IdempotencyKey::new(event_id)
                    .expect("scenario idempotency key is valid"),
                event: RuntimeEvent::ApprovalResult {
                    event_id: event_id.to_owned(),
                    command_key: approval.key,
                    answer: json!("yes"),
                },
            },
        )
        .await
        .expect("approval completion opens the pinned context command");
}

async fn context_command_id(store: &PostgresStore, task_id: Uuid) -> AgentCommandId {
    AgentCommandId::new(
        sqlx::query_scalar(
            "SELECT id FROM agent_commands WHERE task_id = $1 AND runtime_key = 'r2-f0-context'",
        )
        .bind(task_id)
        .fetch_one(store.pool())
        .await
        .expect("approval completion creates one context command"),
    )
}

async fn reservation_id(store: &PostgresStore, task_id: Uuid, command_id: Uuid) -> Uuid {
    sqlx::query_scalar(
        "SELECT id FROM context_command_reservations WHERE task_id = $1 AND command_id = $2",
    )
    .bind(task_id)
    .bind(command_id)
    .fetch_one(store.pool())
    .await
    .expect("context command has one immutable reservation")
}

async fn command_state(store: &PostgresStore, command_id: Uuid) -> String {
    sqlx::query_scalar("SELECT state FROM agent_commands WHERE id = $1")
        .bind(command_id)
        .fetch_one(store.pool())
        .await
        .expect("command state reads")
}

async fn fact_for(
    store: &PostgresStore,
    task_id: Uuid,
    command_id: Uuid,
    reservation_id: Uuid,
    artifact_id: Option<Uuid>,
) -> ContextRecoveryFact {
    let reservation = sqlx::query(
        "SELECT expected_task_revision, expected_command_revision \
         FROM context_command_reservations WHERE id = $1",
    )
    .bind(reservation_id)
    .fetch_one(store.pool())
    .await
    .expect("reservation fingerprint reads");
    let command_revision: i64 =
        sqlx::query_scalar("SELECT revision FROM agent_commands WHERE id = $1")
            .bind(command_id)
            .fetch_one(store.pool())
            .await
            .expect("command revision fingerprint reads");
    let task_revision: i64 = sqlx::query_scalar("SELECT revision FROM user_tasks WHERE id = $1")
        .bind(task_id)
        .fetch_one(store.pool())
        .await
        .expect("task revision fingerprint reads");
    let (result_dispatch_id, dispatch_state) = match artifact_id {
        Some(artifact_id) => {
            let dispatch = sqlx::query(
                "SELECT id, state FROM context_result_dispatches WHERE artifact_id = $1",
            )
            .bind(artifact_id)
            .fetch_one(store.pool())
            .await
            .expect("context receipt has one result dispatch");
            (
                Some(dispatch.get::<Uuid, _>("id")),
                Some(dispatch.get::<String, _>("state")),
            )
        }
        None => (None, None),
    };
    ContextRecoveryFact {
        task_id,
        command_id,
        reservation_id,
        result_dispatch_id,
        artifact_id,
        expected_task_revision: reservation.get("expected_task_revision"),
        expected_command_revision: reservation.get("expected_command_revision"),
        task_revision,
        command_revision,
        dispatch_state,
    }
}

struct ContextRequestRuntime {
    evidence_type: String,
}

impl AgentRuntime for ContextRequestRuntime {
    fn validate_agent(&self, _definition: &CompiledDefinition) -> Result<(), AgentRuntimeError> {
        Ok(())
    }

    fn start(&self, input: RuntimeStart<'_>) -> Result<RuntimeTransition, AgentRuntimeError> {
        let command_key = RuntimeCommandKey::new("r1-f0-context")?;
        Ok(RuntimeTransition {
            idempotency_key: "slice4-context-start".to_owned(),
            expected_task_revision: input.execution.task_revision,
            expected_goal_revision: input.execution.goal_revision,
            snapshot: context_runtime_snapshot(
                RuntimeDisposition::Running,
                KiteFrameState::WaitingForContext {
                    command_key: command_key.clone(),
                },
            )?,
            commands: vec![KernelCommand {
                schema_version: 1,
                key: command_key,
                payload: KernelCommandPayload::RequestContext(RequestContext {
                    evidence_type: self.evidence_type.clone(),
                    subject: json!({"repository": "acme/widgets", "pullRequest": 142}),
                }),
            }],
        })
    }

    fn handle(&self, _input: RuntimeHandle<'_>) -> Result<RuntimeTransition, AgentRuntimeError> {
        unreachable!("context resolution is delivered by the result dispatcher")
    }
}

struct ApprovalThenContextRuntime {
    evidence_type: String,
}

impl AgentRuntime for ApprovalThenContextRuntime {
    fn validate_agent(&self, _definition: &CompiledDefinition) -> Result<(), AgentRuntimeError> {
        Ok(())
    }

    fn start(&self, input: RuntimeStart<'_>) -> Result<RuntimeTransition, AgentRuntimeError> {
        let command_key = RuntimeCommandKey::new("r1-f0-approval")?;
        Ok(RuntimeTransition {
            idempotency_key: "slice4-approval-then-context-start".to_owned(),
            expected_task_revision: input.execution.task_revision,
            expected_goal_revision: input.execution.goal_revision,
            snapshot: context_runtime_snapshot(
                RuntimeDisposition::Running,
                KiteFrameState::WaitingForApproval {
                    command_key: command_key.clone(),
                    binding: "approved".to_owned(),
                    answer_type: kiteframe::dsl::CompiledType::String,
                },
            )?,
            commands: vec![KernelCommand {
                schema_version: 1,
                key: command_key,
                payload: KernelCommandPayload::RequestApproval(RequestApproval {
                    question: "Continue?".to_owned(),
                    answer_schema: ClosedSchema::string(),
                }),
            }],
        })
    }

    fn handle(&self, input: RuntimeHandle<'_>) -> Result<RuntimeTransition, AgentRuntimeError> {
        let event_id = match input.event {
            RuntimeEvent::ApprovalResult { event_id, .. }
            | RuntimeEvent::PrincipalResumed { event_id } => event_id,
            RuntimeEvent::ContextResolved { event_id, .. } => {
                let command_key = RuntimeCommandKey::new("r3-f0-approval")?;
                return Ok(RuntimeTransition {
                    idempotency_key: format!("event:{event_id}"),
                    expected_task_revision: input.execution.task_revision,
                    expected_goal_revision: input.execution.goal_revision,
                    snapshot: context_runtime_snapshot(
                        RuntimeDisposition::Running,
                        KiteFrameState::WaitingForApproval {
                            command_key: command_key.clone(),
                            binding: "approved".to_owned(),
                            answer_type: kiteframe::dsl::CompiledType::String,
                        },
                    )?,
                    commands: vec![KernelCommand {
                        schema_version: 1,
                        key: command_key,
                        payload: KernelCommandPayload::RequestApproval(RequestApproval {
                            question: "Context received.".to_owned(),
                            answer_schema: ClosedSchema::string(),
                        }),
                    }],
                });
            }
            _ => {
                return Err(AgentRuntimeError::InvalidTransition(
                    "approval runtime only accepts approval results or resumes".to_owned(),
                ));
            }
        };
        let command_key = RuntimeCommandKey::new("r2-f0-context")?;
        Ok(RuntimeTransition {
            idempotency_key: format!("event:{event_id}"),
            expected_task_revision: input.execution.task_revision,
            expected_goal_revision: input.execution.goal_revision,
            snapshot: context_runtime_snapshot(
                RuntimeDisposition::Running,
                KiteFrameState::WaitingForContext {
                    command_key: command_key.clone(),
                },
            )?,
            commands: vec![KernelCommand {
                schema_version: 1,
                key: command_key,
                payload: KernelCommandPayload::RequestContext(RequestContext {
                    evidence_type: self.evidence_type.clone(),
                    subject: json!({"repository": "acme/widgets", "pullRequest": 142}),
                }),
            }],
        })
    }
}

fn context_runtime_snapshot(
    disposition: RuntimeDisposition,
    state: KiteFrameState,
) -> Result<RuntimeStateSnapshot, AgentRuntimeError> {
    RuntimeStateSnapshot::new(
        disposition,
        serde_json::to_value(KiteRuntimeState {
            definition_hash: "sha256:slice4-context-recovery".to_owned(),
            root_frame_id: KiteFrameId::new(0),
            next_frame_id: 1,
            next_history_sequence: 0,
            steps_consumed: 0,
            frames: BTreeMap::from([(
                KiteFrameId::new(0),
                KiteFrameSnapshot {
                    id: KiteFrameId::new(0),
                    parent_id: None,
                    parent_binding: None,
                    branch_index: 0,
                    task_name: "inspect".to_owned(),
                    bindings: BTreeMap::new(),
                    outcome: None,
                    statement_index: 0,
                    history: Vec::new(),
                    state,
                },
            )]),
        })
        .map_err(|error| AgentRuntimeError::InvalidState(error.to_string()))?,
        &RuntimeCeilings::default(),
    )
}

fn goal(evidence_type: &str) -> GoalContract {
    GoalContract {
        version: 1,
        objective: "Keep the pull request mergeable".to_owned(),
        success: vec![SuccessCriterion {
            id: "reviewed".to_owned(),
            statement: "The required review is available".to_owned(),
            evidence: evidence_type.to_owned(),
        }],
        constraints: vec![],
        blocked_when: vec![],
    }
}

fn context_registration(
    connector_id: ConnectorId,
    evidence_type: &str,
) -> RegisterConnectorConfiguration {
    RegisterConnectorConfiguration {
        connector_id,
        idempotency_key: IdempotencyKey::new(format!("register-context-role-{}", Uuid::now_v7()))
            .expect("generated registration idempotency key is valid"),
        configuration: ConnectorConfiguration {
            schema_version: 1,
            limits: ConnectorLimits {
                max_normalized_event_bytes: 1_024,
                max_rejected_metadata_bytes: 1_024,
                max_context_request_bytes: 1_024,
                max_artifact_metadata_bytes: 1_024,
                max_context_bundle_bytes: 1_024,
            },
            roles: vec![ConnectorRole::Context(ContextRole {
                role_id: "review-context".to_owned(),
                context_definitions: vec![ContextDefinition {
                    evidence_type: evidence_type.to_owned(),
                    subject_schema: ClosedSchema::object(
                        "review.thread.v1 subject",
                        BTreeMap::from([
                            ("repository".to_owned(), ClosedSchema::string()),
                            ("pullRequest".to_owned(), ClosedSchema::integer()),
                        ]),
                    ),
                    artifact_schema: ClosedSchema::object(
                        "review.thread.v1 artifact",
                        BTreeMap::from([("text".to_owned(), ClosedSchema::string())]),
                    ),
                }],
            })],
            bindings: vec![],
        },
    }
}

fn compiled_agent(catalog: &ToolCatalogSnapshot, evidence_type: &str) -> CompiledDefinition {
    let name = format!("slice4_context_agent_{}", Uuid::now_v7().simple());
    compile(
        &format!(
            r#"agent {name}(repository: string, pull_request: integer) -> string {{
  entry inspect(repository = repository, pull_request = pull_request)
  events ["{evidence_type}"]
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
    .expect("fixture definition compiles")
}

fn digest(character: char) -> String {
    std::iter::repeat_n(character, 64).collect()
}
