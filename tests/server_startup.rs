#![cfg(feature = "test-support")]

//! The server's startup wiring against PostgreSQL: the harness registry it
//! builds and the scheduler loop it runs. Tests that need a database return
//! early when `DATABASE_URL` is unset.

use std::{
    collections::BTreeMap,
    future::pending,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use kiteframe::config::{ExternalHarnessCommands, ExternalHarnessEnvironments};
use kiteframe::dsl::{Limits, compile};
use kiteframe::harness::{HarnessProfile, HarnessRegistry, builtin_harness_profile};
use kiteframe::server::{
    SchedulerError, configured_harness_registry, external_acp_profiles, run_scheduler,
};
use kiteframe::store::HarnessPluginRegistration;
use kiteframe::{
    AgentCommandDispatcher, AgentCommandId, AgentKernel, AgentRuntime, AgentRuntimeError,
    AgentSelector, Application, CancelUserTask, ChannelRole, ClaimAgentCommand, ClosedSchema,
    ConnectorBinding, ConnectorConfiguration, ConnectorId, ConnectorLimits, ConnectorRole,
    ContextArtifactSubmission, ContextDefinition, ContextResultDispatcher,
    ContextResultDispatcherTestFault, ContextResultDispatcherTestFaultPoint, ContextRole,
    CreateSession, DenyAllHarnessApprovals, Engine, EngineConfig, EventDefinition, GoalContract,
    HarnessConfig, IdempotencyKey, KernelCommand, KernelCommandPayload, KiteFrameId,
    KiteFrameSnapshot, KiteFrameState, KiteRuntimeState, PersistedAuthorizer, PostgresStore,
    PrincipalId, RegisterConnectorConfiguration, RequestApproval, RequestContext, ResolveContext,
    RuntimeCeilings, RuntimeCommandKey, RuntimeDisposition, RuntimeEvent, RuntimeHandle,
    RuntimeStart, RuntimeStateSnapshot, RuntimeTransition, SessionId, StartAgent, SubmitUserTask,
    SuccessCriterion, TaskOwnerAuthorizer, TaskPreferences, TaskStart, TaskTarget,
    ToolCatalogSnapshot, UserTaskId, WaitForEvent,
};
use kiteframe_ai::{ModelClient, ModelError, ModelRequest, ModelResponse};
use sqlx::postgres::PgPoolOptions;
use time::{Duration as TimeDuration, OffsetDateTime};
use tokio::sync::{oneshot, watch};
use uuid::Uuid;

async fn configured_builtin_registry(
    store: Arc<PostgresStore>,
    model: Arc<dyn ModelClient>,
    profile: HarnessProfile,
) -> Result<Arc<HarnessRegistry>, Box<dyn std::error::Error>> {
    configured_harness_registry(
        store,
        model,
        profile,
        ExternalHarnessCommands::default(),
        ExternalHarnessEnvironments::default(),
    )
    .await
}

#[tokio::test]
async fn selected_external_profile_without_a_command_keeps_durable_profile_identity() {
    let Ok(database_url) = std::env::var("DATABASE_URL") else {
        return;
    };
    let database = IsolatedSchedulerDatabase::create(&database_url).await;
    let store = Arc::new(PostgresStore::connect(&database.url).await.unwrap());
    let builtin = builtin_harness_profile("0123456789abcdef0123456789abcdef01234567").unwrap();
    let model: Arc<dyn ModelClient> = Arc::new(RecoveringModel(AtomicUsize::new(0)));
    let registry = configured_harness_registry(
        store.clone(),
        model,
        builtin.clone(),
        ExternalHarnessCommands::default(),
        ExternalHarnessEnvironments::default(),
    )
    .await
    .unwrap();
    let selected =
        HarnessConfig::from_test_values([("KITEFRAME_REASONING_HARNESS_PROFILE", "codex-acp-v1")])
            .unwrap()
            .harness_routes(builtin.id)
            .reasoning;
    let (codex, deepseek) = external_acp_profiles().unwrap();

    assert_eq!(selected, codex.id);
    assert!(registry.profile_digest(&selected).is_err());
    assert_eq!(
        store.harness_plugin_registration(&selected).await.unwrap(),
        Some(HarnessPluginRegistration {
            profile_id: codex.id.clone(),
            profile_digest: codex.digest().unwrap(),
            source_repository: codex.source_repository.clone(),
            source_revision: codex.source_revision.clone(),
            transport: codex.transport,
            enabled: true,
        })
    );
    assert_eq!(
        store
            .harness_plugin_registration(&deepseek.id)
            .await
            .unwrap(),
        Some(HarnessPluginRegistration {
            profile_id: deepseek.id.clone(),
            profile_digest: deepseek.digest().unwrap(),
            source_repository: deepseek.source_repository.clone(),
            source_revision: deepseek.source_revision.clone(),
            transport: deepseek.transport,
            enabled: true,
        })
    );

    drop(registry);
    drop(store);
    database.drop().await;
}

struct RecoveringModel(AtomicUsize);

#[async_trait]
impl ModelClient for RecoveringModel {
    async fn respond(&self, _request: ModelRequest) -> Result<ModelResponse, ModelError> {
        if self.0.fetch_add(1, Ordering::AcqRel) == 0 {
            Err(ModelError::Unavailable("probe unavailable".to_owned()))
        } else {
            Ok(ModelResponse {
                items: vec![serde_json::json!({
                    "type": "message",
                    "role": "assistant",
                    "content": [{"type": "output_text", "text": "ready"}]
                })],
            })
        }
    }
}

struct ActiveWorkModel {
    entered: Mutex<Option<oneshot::Sender<()>>>,
    cancelled: Arc<AtomicBool>,
}

struct MarkCancelled(Arc<AtomicBool>);

impl Drop for MarkCancelled {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

#[async_trait]
impl ModelClient for ActiveWorkModel {
    async fn respond(&self, request: ModelRequest) -> Result<ModelResponse, ModelError> {
        if request
            .input
            .first()
            .and_then(|item| item["goal"]["objective"].as_str())
            != Some("Prove recovered scheduler shutdown cancellation.")
        {
            return Err(ModelError::Unavailable(
                "non-target work is outside this scheduler test".to_owned(),
            ));
        }
        let _cancelled = MarkCancelled(self.cancelled.clone());
        if let Some(entered) = self.entered.lock().expect("entered lock").take() {
            let _ = entered.send(());
        }
        pending::<Result<ModelResponse, ModelError>>().await
    }
}

async fn scheduler_agent_fingerprint(
    store: &PostgresStore,
    task_id: &UserTaskId,
) -> serde_json::Value {
    sqlx::query_scalar(
        "SELECT jsonb_build_object( \
             'task', (SELECT to_jsonb(t) FROM user_tasks t WHERE t.id = $1), \
             'goal', (SELECT to_jsonb(g) FROM goal_states g WHERE g.task_id = $1), \
             'commands', (SELECT COALESCE(jsonb_agg(to_jsonb(c) ORDER BY c.id), '[]'::jsonb) \
                 FROM agent_commands c WHERE c.task_id = $1), \
             'events', (SELECT COALESCE(jsonb_agg(to_jsonb(e) ORDER BY e.sequence), '[]'::jsonb) \
                 FROM agent_task_events e WHERE e.task_id = $1))",
    )
    .bind(task_id.as_uuid())
    .fetch_one(store.pool())
    .await
    .expect("fingerprint scheduler agent state")
}

struct AcceptedSchedulerAgent {
    principal: PrincipalId,
    session_id: SessionId,
    task_id: UserTaskId,
}

async fn accept_scheduler_agent(
    store: &PostgresStore,
    objective: &str,
    repository: &str,
    number: u64,
) -> AcceptedSchedulerAgent {
    let principal = PrincipalId::new(format!("scheduler-owner-{}", Uuid::now_v7())).unwrap();
    let session = store
        .create_session(CreateSession {
            principal: principal.clone(),
            working_directory: format!("/scheduler-active-work/{number}"),
            retention_until: OffsetDateTime::now_utc() + TimeDuration::days(1),
        })
        .await
        .unwrap();
    let catalog = ToolCatalogSnapshot::new(session.id.clone(), Uuid::now_v7(), []).unwrap();
    store.append_catalog_epoch(&catalog).await.unwrap();
    let name = format!("scheduler_agent_{}", Uuid::now_v7().simple());
    let source = format!(
        r#"agent {name}(repository: string, pull_request: integer) -> string {{
  entry inspect(repository = repository, pull_request = pull_request)
  limits {{ steps: 2 active_execution_seconds: 30 elapsed_seconds: 60 }}
  task inspect(repository: string, pull_request: integer) -> string {{
model reasoning
prompt """Wait until the scheduler is cancelled."""
tools []
on finished(summary: string) {{ done summary }}
  }}
}}"#
    );
    let compiled = compile(&source, &catalog, &Limits::default()).unwrap();
    let published = store
        .publish(session.id.clone(), &compiled, &source)
        .await
        .unwrap();
    let accepted = store
        .submit_user_task(
            &principal,
            SubmitUserTask {
                session_id: session.id.clone(),
                agent: AgentSelector {
                    name: published.name,
                    version: Some(published.version),
                },
                target: TaskTarget::GithubPullRequest {
                    repository: repository.to_owned(),
                    number,
                },
                preferences: TaskPreferences { harness_role: None },
                goal: GoalContract {
                    version: 1,
                    objective: objective.to_owned(),
                    success: vec![SuccessCriterion {
                        id: "scheduler_test".to_owned(),
                        statement: "The scheduler test preserves its bounded invariant.".to_owned(),
                        evidence: "harness.invocation_result".to_owned(),
                    }],
                    constraints: vec!["Do not wait without a timeout.".to_owned()],
                    blocked_when: vec!["The scheduler invariant cannot be proven.".to_owned()],
                },
                idempotency_key: IdempotencyKey::new(format!("submit-{}", Uuid::now_v7())).unwrap(),
            },
        )
        .await
        .unwrap();
    AcceptedSchedulerAgent {
        principal,
        session_id: session.id,
        task_id: accepted.id,
    }
}

async fn start_scheduler_agent(kernel: &AgentKernel, accepted: &AcceptedSchedulerAgent) {
    kernel
        .start_agent(
            &accepted.principal,
            StartAgent {
                session_id: accepted.session_id.clone(),
                task_id: accepted.task_id.clone(),
                expected_task_revision: 0,
                expected_goal_revision: 0,
                idempotency_key: IdempotencyKey::new(format!("start-{}", Uuid::now_v7())).unwrap(),
            },
        )
        .await
        .unwrap();
}

struct IsolatedSchedulerDatabase {
    name: String,
    admin_url: String,
    url: String,
}

impl IsolatedSchedulerDatabase {
    async fn create(base_url: &str) -> Self {
        let mut admin = url::Url::parse(base_url).expect("database URL");
        admin.set_path("/postgres");
        let name = format!("kiteframe_scheduler_{}", Uuid::now_v7().simple());
        let admin_url = admin.to_string();
        let pool = PgPoolOptions::new()
            .max_connections(1)
            .connect(&admin_url)
            .await
            .expect("connect database administrator");
        sqlx::query(&format!("CREATE DATABASE \"{name}\""))
            .execute(&pool)
            .await
            .expect("create isolated scheduler database");
        pool.close().await;
        let mut database = admin;
        database.set_path(&format!("/{name}"));
        Self {
            name,
            admin_url,
            url: database.to_string(),
        }
    }

    async fn drop(self) {
        let pool = PgPoolOptions::new()
            .max_connections(1)
            .connect(&self.admin_url)
            .await
            .expect("connect database administrator for scheduler cleanup");
        sqlx::query(&format!("DROP DATABASE \"{}\" WITH (FORCE)", self.name))
            .execute(&pool)
            .await
            .expect("drop isolated scheduler database");
        pool.close().await;
    }
}

#[tokio::test]
async fn scheduler_dispatches_recovered_claim_cancels_active_work_and_preserves_unrelated_work() {
    let Ok(database_url) = std::env::var("DATABASE_URL") else {
        return;
    };
    let unrelated_store = Arc::new(PostgresStore::connect(&database_url).await.unwrap());
    let unrelated = accept_scheduler_agent(
        &unrelated_store,
        "Preserve unrelated scheduler work.",
        "acme/unrelated",
        141,
    )
    .await;
    let unrelated_kernel = Arc::new(AgentKernel::new(
        unrelated_store.clone(),
        Arc::new(TaskOwnerAuthorizer::new(unrelated_store.clone())),
    ));
    start_scheduler_agent(&unrelated_kernel, &unrelated).await;
    assert!(
        !unrelated_store
            .dispatchable_agent_commands_for_task(&unrelated.task_id, 1)
            .await
            .unwrap()
            .is_empty(),
        "unrelated command must be dispatchable before the scheduler runs"
    );
    let unrelated_before = scheduler_agent_fingerprint(&unrelated_store, &unrelated.task_id).await;

    let isolated_database = IsolatedSchedulerDatabase::create(&database_url).await;
    let store = Arc::new(
        PostgresStore::connect(&isolated_database.url)
            .await
            .unwrap(),
    );
    let accepted = accept_scheduler_agent(
        &store,
        "Prove recovered scheduler shutdown cancellation.",
        "acme/scheduler",
        142,
    )
    .await;
    let (entered_tx, entered_rx) = oneshot::channel();
    let cancelled = Arc::new(AtomicBool::new(false));
    let gated = Arc::new(ActiveWorkModel {
        entered: Mutex::new(Some(entered_tx)),
        cancelled: cancelled.clone(),
    });
    let model: Arc<dyn ModelClient> = gated;
    let engine = Arc::new(Engine {
        store: store.clone(),
        model: model.clone(),
        tools: Arc::new(kiteframe::InProcessToolRegistry::new()),
        authorizer: Arc::new(PersistedAuthorizer::new(store.clone())),
        config: EngineConfig::default(),
    });
    let application = Application::new(store.clone(), engine.clone());
    let kernel = application.agent_kernel();
    start_scheduler_agent(&kernel, &accepted).await;
    let pending = store
        .dispatchable_agent_commands(engine.config.scheduler_batch_size)
        .await
        .unwrap()
        .into_iter()
        .find(|command| command.task_id == accepted.task_id)
        .expect("target command is dispatchable");
    let claimed = store
        .claim_agent_command(ClaimAgentCommand {
            session_id: accepted.session_id.clone(),
            task_id: accepted.task_id.clone(),
            command_id: pending.id.clone(),
            expected_command_revision: pending.revision,
            claimant: "harness-dispatcher-v1".to_owned(),
            idempotency_key: IdempotencyKey::new(format!(
                "harness-dispatcher-v1:{}",
                pending.id.as_uuid()
            ))
            .unwrap(),
        })
        .await
        .unwrap();
    let harness_registry = configured_builtin_registry(
        store.clone(),
        model,
        builtin_harness_profile("0123456789abcdef0123456789abcdef01234567").unwrap(),
    )
    .await
    .unwrap();
    let dispatcher = Arc::new(
        kernel
            .clone()
            .with_harness_registry(harness_registry, Arc::new(DenyAllHarnessApprovals)),
    );
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let scheduler = tokio::spawn(run_scheduler(engine, dispatcher, shutdown_rx));

    tokio::time::timeout(Duration::from_secs(3), entered_rx)
        .await
        .expect("recovered built-in claim must be dispatched")
        .expect("model entry sender must remain live");
    let persisted: (String, String, i64) =
        sqlx::query_as("SELECT state, claimant, revision FROM agent_commands WHERE id = $1")
            .bind(claimed.id.as_uuid())
            .fetch_one(store.pool())
            .await
            .unwrap();
    assert_eq!(persisted.0, "claimed");
    assert_eq!(persisted.1, "harness-dispatcher-v1");
    assert_eq!(persisted.2, i64::try_from(claimed.revision).unwrap());

    shutdown_tx.send_replace(true);
    tokio::time::timeout(Duration::from_secs(1), scheduler)
        .await
        .expect("scheduler shutdown is bounded")
        .expect("scheduler task joins")
        .expect("scheduler exits cleanly");
    assert!(cancelled.load(Ordering::Acquire));
    let after: (String, String, i64) =
        sqlx::query_as("SELECT state, claimant, revision FROM agent_commands WHERE id = $1")
            .bind(claimed.id.as_uuid())
            .fetch_one(store.pool())
            .await
            .unwrap();
    assert_eq!(after, persisted);
    assert_eq!(
        scheduler_agent_fingerprint(&unrelated_store, &unrelated.task_id).await,
        unrelated_before,
        "the scheduler test must not mutate unrelated eligible agent work"
    );
    unrelated_kernel
        .cancel_task(
            &unrelated.principal,
            CancelUserTask {
                session_id: unrelated.session_id,
                task_id: unrelated.task_id,
                expected_task_revision: 1,
                expected_goal_revision: 0,
                reason: Some("Unrelated scheduler test cleanup.".to_owned()),
                idempotency_key: IdempotencyKey::new(format!(
                    "cleanup-unrelated-{}",
                    Uuid::now_v7()
                ))
                .unwrap(),
            },
        )
        .await
        .unwrap();
    kernel
        .cancel_task(
            &accepted.principal,
            CancelUserTask {
                session_id: accepted.session_id,
                task_id: accepted.task_id,
                expected_task_revision: 1,
                expected_goal_revision: 0,
                reason: Some("Scheduler test cleanup.".to_owned()),
                idempotency_key: IdempotencyKey::new(format!("cleanup-{}", Uuid::now_v7()))
                    .unwrap(),
            },
        )
        .await
        .unwrap();
    store.pool().close().await;
    isolated_database.drop().await;
}

#[tokio::test]
async fn scheduler_exits_fatally_when_owned_reservation_reconciliation_is_unavailable() {
    let Ok(database_url) = std::env::var("DATABASE_URL") else {
        return;
    };
    let database = IsolatedSchedulerDatabase::create(&database_url).await;
    let store = Arc::new(PostgresStore::connect(&database.url).await.unwrap());
    let accepted = accept_scheduler_agent(
        &store,
        "Fail fast when owned reconciliation is unavailable.",
        "acme/scheduler-fatal",
        143,
    )
    .await;
    let model = Arc::new(RecoveringModel(AtomicUsize::new(0)));
    let engine = Arc::new(Engine {
        store: store.clone(),
        model: model.clone(),
        tools: Arc::new(kiteframe::InProcessToolRegistry::new()),
        authorizer: Arc::new(PersistedAuthorizer::new(store.clone())),
        config: EngineConfig::default(),
    });
    let kernel = Application::new(store.clone(), engine.clone()).agent_kernel();
    start_scheduler_agent(&kernel, &accepted).await;
    let profile = builtin_harness_profile("0123456789abcdef0123456789abcdef01234567").unwrap();
    let registry = configured_builtin_registry(store.clone(), model.clone(), profile)
        .await
        .unwrap();
    let fault = Arc::new(kiteframe::HarnessDispatcherTestFault::new([
        kiteframe::HarnessDispatcherTestFaultPoint::WorkspaceLoad,
        kiteframe::HarnessDispatcherTestFaultPoint::Reconciliation,
    ]));
    let dispatcher = Arc::new(
        kernel
            .clone()
            .with_harness_registry(registry, Arc::new(DenyAllHarnessApprovals))
            .with_test_fault(fault.clone()),
    );
    let (_shutdown_tx, shutdown_rx) = watch::channel(false);

    let error = tokio::time::timeout(
        Duration::from_secs(3),
        run_scheduler(engine, dispatcher, shutdown_rx),
    )
    .await
    .expect("fatal reconciliation failure stops the scheduler")
    .unwrap_err();
    assert!(matches!(
        error,
        SchedulerError::Harness(kiteframe::HarnessDispatcherError::ReconciliationFailed { .. })
    ));
    assert!(fault.fired(kiteframe::HarnessDispatcherTestFaultPoint::WorkspaceLoad));
    assert!(fault.fired(kiteframe::HarnessDispatcherTestFaultPoint::Reconciliation));
    assert_eq!(model.0.load(Ordering::Acquire), 0);
    let invocation_state: String = sqlx::query_scalar(
        "SELECT invocations.state FROM harness_invocations invocations \
         JOIN agent_commands commands ON commands.id = invocations.command_id \
         WHERE commands.task_id = $1",
    )
    .bind(accepted.task_id.as_uuid())
    .fetch_one(store.pool())
    .await
    .unwrap();
    assert_eq!(invocation_state, "started");

    kernel
        .cancel_task(
            &accepted.principal,
            CancelUserTask {
                session_id: accepted.session_id,
                task_id: accepted.task_id,
                expected_task_revision: 1,
                expected_goal_revision: 0,
                reason: Some("Scheduler fatal-path test cleanup.".to_owned()),
                idempotency_key: IdempotencyKey::new(format!("cleanup-fatal-{}", Uuid::now_v7()))
                    .unwrap(),
            },
        )
        .await
        .unwrap();
    store.pool().close().await;
    database.drop().await;
}

const CONTEXT_EVIDENCE: &str = "scheduler.context.v1";
const WAITED_EVENT: &str = "scheduler.changed.v1";

#[derive(Clone, Copy)]
enum FirstCommand {
    Context,
    Event,
    Approval,
}

impl FirstCommand {
    fn key(self) -> &'static str {
        match self {
            Self::Context => "r1-f0-context",
            Self::Event => "r1-f0-event",
            Self::Approval => "r1-f0-approval",
        }
    }

    fn payload(self) -> KernelCommandPayload {
        match self {
            Self::Context => KernelCommandPayload::RequestContext(RequestContext {
                evidence_type: CONTEXT_EVIDENCE.to_owned(),
                subject: serde_json::json!({"repository": "acme/widgets"}),
            }),
            Self::Event => KernelCommandPayload::WaitForEvent(WaitForEvent {
                event_type: WAITED_EVENT.to_owned(),
                correlation: serde_json::json!(["acme/widgets"]),
            }),
            Self::Approval => KernelCommandPayload::RequestApproval(RequestApproval {
                question: "Continue?".to_owned(),
                answer_schema: ClosedSchema::string(),
            }),
        }
    }

    fn waiting(self, command_key: RuntimeCommandKey) -> KiteFrameState {
        match self {
            Self::Context => KiteFrameState::WaitingForContext { command_key },
            Self::Event => KiteFrameState::WaitingForEvent { command_key },
            Self::Approval => KiteFrameState::WaitingForApproval {
                command_key,
                binding: "approved".to_owned(),
                answer_type: kiteframe::dsl::CompiledType::String,
            },
        }
    }
}

/// Starts a task with one given command and returns once its context
/// resolves.
struct FirstCommandRuntime(FirstCommand);

impl FirstCommandRuntime {
    fn snapshot(
        disposition: RuntimeDisposition,
        state: KiteFrameState,
    ) -> Result<RuntimeStateSnapshot, AgentRuntimeError> {
        let root = KiteFrameId::new(0);
        RuntimeStateSnapshot::new(
            disposition,
            serde_json::to_value(KiteRuntimeState {
                definition_hash: "sha256:first-command".to_owned(),
                root_frame_id: root,
                next_frame_id: 1,
                next_history_sequence: 0,
                steps_consumed: 0,
                frames: BTreeMap::from([(
                    root,
                    KiteFrameSnapshot {
                        id: root,
                        parent_id: None,
                        parent_binding: None,
                        branch_index: 0,
                        task_name: "inspect".to_owned(),
                        bindings: BTreeMap::new(),
                        outcome: None,
                        statement_index: 0,
                        history: vec![],
                        state,
                    },
                )]),
            })
            .map_err(|error| AgentRuntimeError::InvalidState(error.to_string()))?,
            &RuntimeCeilings::default(),
        )
    }
}

impl AgentRuntime for FirstCommandRuntime {
    fn validate_agent(
        &self,
        _definition: &kiteframe::dsl::CompiledDefinition,
    ) -> Result<(), AgentRuntimeError> {
        Ok(())
    }

    fn start(&self, input: RuntimeStart<'_>) -> Result<RuntimeTransition, AgentRuntimeError> {
        let key = RuntimeCommandKey::new(self.0.key())?;
        let state = self.0.waiting(key.clone());
        Ok(RuntimeTransition {
            idempotency_key: "first-command-start".to_owned(),
            expected_task_revision: input.execution.task_revision,
            expected_goal_revision: input.execution.goal_revision,
            snapshot: Self::snapshot(RuntimeDisposition::Running, state)?,
            commands: vec![KernelCommand {
                schema_version: 1,
                key,
                payload: self.0.payload(),
            }],
        })
    }

    fn handle(&self, input: RuntimeHandle<'_>) -> Result<RuntimeTransition, AgentRuntimeError> {
        let RuntimeEvent::ContextResolved { event_id, .. } = input.event else {
            return Err(AgentRuntimeError::InvalidTransition(
                "only a resolved context is expected".to_owned(),
            ));
        };
        Ok(RuntimeTransition {
            idempotency_key: format!("event:{event_id}"),
            expected_task_revision: input.execution.task_revision,
            expected_goal_revision: input.execution.goal_revision,
            snapshot: Self::snapshot(
                RuntimeDisposition::Returned,
                KiteFrameState::Returned {
                    result: serde_json::json!("resolved"),
                },
            )?,
            commands: vec![],
        })
    }
}

struct CompletingModel {
    entered: tokio::sync::Notify,
}

#[async_trait]
impl ModelClient for CompletingModel {
    async fn respond(&self, _request: ModelRequest) -> Result<ModelResponse, ModelError> {
        self.entered.notify_one();
        Ok(ModelResponse {
            items: vec![serde_json::json!({
                "type": "function_call",
                "call_id": "complete",
                "name": "complete_task",
                "arguments": {"outcome": "finished", "fields": {"summary": "done"}}
            })],
        })
    }
}

struct FirstCommandTask {
    kernel: Arc<AgentKernel>,
    accepted: AcceptedSchedulerAgent,
    connector_id: ConnectorId,
    command_id: AgentCommandId,
}

struct ConnectorSchedulerFixture {
    database: IsolatedSchedulerDatabase,
    store: Arc<PostgresStore>,
    model: Arc<CompletingModel>,
    engine: Arc<Engine>,
    dispatcher: Arc<AgentCommandDispatcher>,
    kernel: Arc<AgentKernel>,
}

impl ConnectorSchedulerFixture {
    async fn create(scheduler_batch_size: i64) -> Option<Self> {
        let database_url = std::env::var("DATABASE_URL").ok()?;
        let database = IsolatedSchedulerDatabase::create(&database_url).await;
        let store = Arc::new(PostgresStore::connect(&database.url).await.unwrap());
        let model = Arc::new(CompletingModel {
            entered: tokio::sync::Notify::new(),
        });
        let engine = Arc::new(Engine {
            store: store.clone(),
            model: model.clone(),
            tools: Arc::new(kiteframe::InProcessToolRegistry::new()),
            authorizer: Arc::new(PersistedAuthorizer::new(store.clone())),
            config: EngineConfig {
                scheduler_batch_size,
                ..EngineConfig::default()
            },
        });
        let kernel = Application::new(store.clone(), engine.clone()).agent_kernel();
        let registry = configured_builtin_registry(
            store.clone(),
            model.clone(),
            builtin_harness_profile("0123456789abcdef0123456789abcdef01234567").unwrap(),
        )
        .await
        .unwrap();
        let dispatcher = Arc::new(
            kernel
                .clone()
                .with_harness_registry(registry, Arc::new(DenyAllHarnessApprovals)),
        );
        Some(Self {
            database,
            store,
            model,
            engine,
            dispatcher,
            kernel,
        })
    }

    async fn drop(self) {
        self.store.pool().close().await;
        self.database.drop().await;
    }

    async fn start_first_command(&self, first: FirstCommand) -> FirstCommandTask {
        let accepted = accept_scheduler_agent(
            &self.store,
            "Hold one connector-driven command.",
            "acme/widgets",
            142,
        )
        .await;
        let connector_id =
            ConnectorId::new(format!("scheduler-{}", Uuid::now_v7().simple())).unwrap();
        let fields = || {
            ClosedSchema::object(
                "fields",
                BTreeMap::from([("repository".to_owned(), ClosedSchema::string())]),
            )
        };
        self.store
            .register_connector_configuration(
                &accepted.principal,
                &RegisterConnectorConfiguration {
                    connector_id: connector_id.clone(),
                    idempotency_key: IdempotencyKey::new("register").unwrap(),
                    configuration: ConnectorConfiguration {
                        schema_version: 1,
                        limits: ConnectorLimits {
                            max_normalized_event_bytes: 1_024,
                            max_rejected_metadata_bytes: 1_024,
                            max_context_request_bytes: 1_024,
                            max_artifact_metadata_bytes: 1_024,
                            max_context_bundle_bytes: 1_024,
                        },
                        roles: vec![
                            ConnectorRole::Context(ContextRole {
                                role_id: "context".to_owned(),
                                context_definitions: vec![ContextDefinition {
                                    evidence_type: CONTEXT_EVIDENCE.to_owned(),
                                    subject_schema: fields(),
                                    artifact_schema: fields(),
                                }],
                            }),
                            ConnectorRole::Channel(ChannelRole {
                                role_id: "channel".to_owned(),
                                event_definitions: vec![EventDefinition {
                                    event_type: WAITED_EVENT.to_owned(),
                                    data_schema: fields(),
                                    max_normalized_bytes: 1_024,
                                }],
                            }),
                        ],
                        bindings: vec![ConnectorBinding {
                            binding_id: "changed".to_owned(),
                            channel_role_id: "channel".to_owned(),
                            event_type: WAITED_EVENT.to_owned(),
                            correlation_paths: vec!["/repository".to_owned()],
                            task_start: TaskStart::Disabled,
                        }],
                    },
                },
            )
            .await
            .unwrap();
        let kernel = Arc::new(AgentKernel::with_test_runtime(
            self.store.clone(),
            Arc::new(FirstCommandRuntime(first)),
            Arc::new(TaskOwnerAuthorizer::new(self.store.clone())),
        ));
        start_scheduler_agent(&kernel, &accepted).await;
        let command_id = AgentCommandId::new(
            sqlx::query_scalar("SELECT id FROM agent_commands WHERE task_id = $1")
                .bind(accepted.task_id.as_uuid())
                .fetch_one(self.store.pool())
                .await
                .unwrap(),
        );
        FirstCommandTask {
            kernel,
            accepted,
            connector_id,
            command_id,
        }
    }

    async fn start_harness_task(&self) -> AcceptedSchedulerAgent {
        let accepted = accept_scheduler_agent(
            &self.store,
            "Run the built-in harness.",
            "acme/harness",
            143,
        )
        .await;
        start_scheduler_agent(&self.kernel, &accepted).await;
        accepted
    }

    async fn command(&self, task: &FirstCommandTask) -> (String, i64, Option<String>) {
        sqlx::query_as("SELECT state, revision, claimant FROM agent_commands WHERE id = $1")
            .bind(task.command_id.as_uuid())
            .fetch_one(self.store.pool())
            .await
            .unwrap()
    }

    async fn assert_untouched(&self, task: &FirstCommandTask) {
        assert_eq!(self.command(task).await, ("pending".to_owned(), 0, None));
    }

    async fn lifecycle(&self, accepted: &AcceptedSchedulerAgent) -> kiteframe::TaskLifecycle {
        self.store
            .get_agent_execution(accepted.session_id.clone(), accepted.task_id.clone())
            .await
            .unwrap()
            .lifecycle
    }

    async fn assert_failed_unavailable(&self, task: &FirstCommandTask) {
        assert_eq!(self.command(task).await.0, "failed");
        assert_eq!(
            self.lifecycle(&task.accepted).await,
            kiteframe::TaskLifecycle::Failed
        );
        let failure: serde_json::Value =
            sqlx::query_scalar("SELECT failure FROM user_tasks WHERE id = $1")
                .bind(task.accepted.task_id.as_uuid())
                .fetch_one(self.store.pool())
                .await
                .unwrap();
        assert_eq!(failure["code"], "runtime_command_unavailable");
    }

    async fn assert_context_completed(&self, task: &FirstCommandTask) {
        assert_eq!(self.command(task).await.0, "completed");
        assert_eq!(
            self.lifecycle(&task.accepted).await,
            kiteframe::TaskLifecycle::Succeeded
        );
    }

    async fn receive_context(&self, task: &FirstCommandTask) -> Uuid {
        self.store
            .resolve_context(
                &task.accepted.principal,
                &ResolveContext {
                    connector_id: task.connector_id.clone(),
                    configuration_version: 1,
                    context_role_id: "context".to_owned(),
                    session_id: task.accepted.session_id.clone(),
                    task_id: task.accepted.task_id.clone(),
                    command_id: task.command_id.clone(),
                    expected_command_revision: 0,
                    idempotency_key: IdempotencyKey::new("receipt").unwrap(),
                    artifact: ContextArtifactSubmission {
                        metadata: serde_json::json!({"repository": "acme/widgets"}),
                        classification: "internal".to_owned(),
                        storage_reference: kiteframe::ingress::OpaqueStorageReference::new(
                            "context/142",
                        )
                        .unwrap(),
                        expires_at: "2099-01-01T00:00:00Z".to_owned(),
                        source_digest: "a".repeat(64),
                        derived_digest: "b".repeat(64),
                        complete_digest: "c".repeat(64),
                    },
                },
            )
            .await
            .unwrap()
            .artifact_id
    }

    async fn dispatch_receipt(&self, task: &FirstCommandTask, artifact_id: Uuid) {
        ContextResultDispatcher::new(task.kernel.clone())
            .dispatch_artifact(artifact_id)
            .await
            .unwrap();
    }

    async fn receipt_state(&self, artifact_id: Uuid) -> String {
        sqlx::query_scalar("SELECT state FROM context_result_dispatches WHERE artifact_id = $1")
            .bind(artifact_id)
            .fetch_one(self.store.pool())
            .await
            .unwrap()
    }

    /// The durable state an earlier release left when it crashed between
    /// claiming a context request and failing it.
    async fn abandon_claim(&self, task: &FirstCommandTask) {
        self.store
            .claim_agent_command(ClaimAgentCommand {
                session_id: task.accepted.session_id.clone(),
                task_id: task.accepted.task_id.clone(),
                command_id: task.command_id.clone(),
                expected_command_revision: 0,
                claimant: "harness-dispatcher-v1".to_owned(),
                idempotency_key: IdempotencyKey::new(format!(
                    "harness-dispatcher-v1:{}",
                    task.command_id.as_uuid()
                ))
                .unwrap(),
            })
            .await
            .unwrap();
    }

    async fn assert_harness_work_passes(&self, first: FirstCommand) {
        let mut waiting = Vec::new();
        for _ in 0..3 {
            waiting.push(self.start_first_command(first).await);
        }
        let harness = self.start_harness_task().await;

        assert_eq!(self.dispatcher.tick_agent_commands(2).await.unwrap(), 1);

        assert_eq!(
            self.lifecycle(&harness).await,
            kiteframe::TaskLifecycle::Succeeded
        );
        for task in &waiting {
            self.assert_untouched(task).await;
        }
    }
}

#[tokio::test]
async fn live_scheduler_leaves_context_for_its_connector_and_fails_approval() {
    let Some(fixture) = ConnectorSchedulerFixture::create(1).await else {
        return;
    };
    let context = fixture.start_first_command(FirstCommand::Context).await;
    let approval = fixture.start_first_command(FirstCommand::Approval).await;
    fixture.start_harness_task().await;
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let scheduler = tokio::spawn(run_scheduler(
        fixture.engine.clone(),
        fixture.dispatcher.clone(),
        shutdown_rx,
    ));

    tokio::time::timeout(Duration::from_secs(10), fixture.model.entered.notified())
        .await
        .expect("the scheduler reaches the newest command");
    fixture.assert_untouched(&context).await;
    fixture.assert_failed_unavailable(&approval).await;

    let artifact_id = fixture.receive_context(&context).await;
    fixture.dispatch_receipt(&context, artifact_id).await;
    fixture.assert_context_completed(&context).await;
    assert_eq!(fixture.receipt_state(artifact_id).await, "completed");

    shutdown_tx.send_replace(true);
    tokio::time::timeout(Duration::from_secs(10), scheduler)
        .await
        .expect("scheduler shutdown is bounded")
        .expect("scheduler task joins")
        .expect("scheduler exits cleanly");
    fixture.drop().await;
}

#[tokio::test]
async fn scheduler_ticks_never_claim_a_pending_context_request() {
    let Some(fixture) = ConnectorSchedulerFixture::create(8).await else {
        return;
    };
    let task = fixture.start_first_command(FirstCommand::Context).await;

    for _ in 0..3 {
        assert_eq!(fixture.dispatcher.tick_agent_commands(8).await.unwrap(), 0);
    }
    fixture.assert_untouched(&task).await;

    let artifact_id = fixture.receive_context(&task).await;
    fixture.dispatch_receipt(&task, artifact_id).await;
    fixture.assert_context_completed(&task).await;
    fixture.drop().await;
}

#[tokio::test]
async fn older_context_requests_do_not_hide_harness_work() {
    let Some(fixture) = ConnectorSchedulerFixture::create(8).await else {
        return;
    };
    fixture
        .assert_harness_work_passes(FirstCommand::Context)
        .await;
    fixture.drop().await;
}

#[tokio::test]
async fn older_event_waits_do_not_hide_harness_work() {
    let Some(fixture) = ConnectorSchedulerFixture::create(8).await else {
        return;
    };
    fixture
        .assert_harness_work_passes(FirstCommand::Event)
        .await;
    fixture.drop().await;
}

#[tokio::test]
async fn a_tick_between_receipt_stages_does_not_disturb_the_result() {
    let Some(fixture) = ConnectorSchedulerFixture::create(8).await else {
        return;
    };
    let task = fixture.start_first_command(FirstCommand::Context).await;

    let artifact_id = fixture.receive_context(&task).await;
    assert_eq!(fixture.dispatcher.tick_agent_commands(8).await.unwrap(), 0);
    ContextResultDispatcher::new(task.kernel.clone())
        .with_test_fault(Arc::new(ContextResultDispatcherTestFault::new(
            ContextResultDispatcherTestFaultPoint::AfterClaim,
        )))
        .dispatch_artifact(artifact_id)
        .await
        .expect_err("the result dispatcher stops between claim and completion");
    assert_eq!(fixture.dispatcher.tick_agent_commands(8).await.unwrap(), 0);

    let report = ContextResultDispatcher::new(task.kernel.clone())
        .recover(8)
        .await
        .unwrap();
    assert_eq!((report.resumed, report.skipped), (1, 0));
    fixture.assert_context_completed(&task).await;
    assert_eq!(fixture.receipt_state(artifact_id).await, "completed");
    fixture.drop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_ticks_and_receipts_always_complete_the_context_request() {
    let Some(fixture) = ConnectorSchedulerFixture::create(8).await else {
        return;
    };
    for _ in 0..8 {
        let task = fixture.start_first_command(FirstCommand::Context).await;
        let start = Arc::new(tokio::sync::Barrier::new(2));
        let ticking = tokio::spawn({
            let dispatcher = fixture.dispatcher.clone();
            let start = start.clone();
            async move {
                start.wait().await;
                for _ in 0..8 {
                    assert_eq!(dispatcher.tick_agent_commands(8).await.unwrap(), 0);
                }
            }
        });
        start.wait().await;
        let artifact_id = fixture.receive_context(&task).await;
        fixture.dispatch_receipt(&task, artifact_id).await;
        tokio::time::timeout(Duration::from_secs(10), ticking)
            .await
            .expect("ticks are bounded")
            .unwrap();
        fixture.assert_context_completed(&task).await;
    }
    fixture.drop().await;
}

#[tokio::test]
async fn a_context_claim_abandoned_by_an_earlier_release_fails_closed() {
    let Some(fixture) = ConnectorSchedulerFixture::create(8).await else {
        return;
    };
    for receipt_before_recovery in [false, true] {
        let task = fixture.start_first_command(FirstCommand::Context).await;
        fixture.abandon_claim(&task).await;
        if receipt_before_recovery {
            let artifact_id = fixture.receive_context(&task).await;
            fixture.dispatch_receipt(&task, artifact_id).await;
            assert_eq!(fixture.receipt_state(artifact_id).await, "late");
        }

        assert_eq!(fixture.dispatcher.tick_agent_commands(8).await.unwrap(), 1);
        fixture.assert_failed_unavailable(&task).await;
        assert_eq!(fixture.dispatcher.tick_agent_commands(8).await.unwrap(), 0);

        if !receipt_before_recovery {
            let artifact_id = fixture.receive_context(&task).await;
            fixture.dispatch_receipt(&task, artifact_id).await;
            assert_eq!(fixture.receipt_state(artifact_id).await, "late");
            fixture.assert_failed_unavailable(&task).await;
        }
    }
    fixture.drop().await;
}
