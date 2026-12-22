#![cfg(feature = "test-support")]

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use kiteframe::dsl::{CompiledDefinition, Limits, compile};
use kiteframe::harness::{
    AcpHarnessPlugin, BuiltinHarnessPlugin, HarnessApprovalBroker, HarnessApprovalDecision,
    HarnessApprovalRequest, HarnessCapabilities, HarnessEventSender, HarnessFailure,
    HarnessInvocationEvent, HarnessInvocationOutput, HarnessProfile, HarnessTerminal,
    builtin_harness_profile, emit_and_wait,
};
use kiteframe::ingress::OpaqueStorageReference;
use kiteframe::{
    AgentCommandDispatcher, AgentKernel, AgentRuntime, AgentRuntimeError, AgentSelector,
    CancelUserTask, CatalogTool, ClosedSchema, ConnectorConfiguration, ConnectorId,
    ConnectorLimits, ConnectorRole, ContextArtifactContent, ContextArtifactContentLoader,
    ContextArtifactLoaderError, ContextArtifactSubmission, ContextBundleRequest, ContextDefinition,
    ContextResultDispatcher, ContextRole, ContextTruncation, CreateSession,
    DenyContextArtifactContentLoader, EffectKind, FailTask, GoalContract, GoalProjection,
    HarnessConfig, HarnessDispatcherTestBarrier, HarnessDispatcherTestBarrierPoint, HarnessPlugin,
    HarnessRegistry, HarnessStructuralLimits, IdempotencyKey, InvokeHarness, KernelCommand,
    KernelCommandPayload, KiteFrameId, KiteFrameSnapshot, KiteFrameState, KiteRuntimeState,
    ModelRole, PauseUserTask, PostgresStore, PrincipalId, RecoverySupport,
    RegisterConnectorConfiguration, RequestContext, ResolveContext, ResumeUserTask,
    RuntimeCeilings, RuntimeCommandKey, RuntimeDisposition, RuntimeEvent, RuntimeHandle,
    RuntimeStart, RuntimeStateSnapshot, RuntimeTransition, StartAgent, SubmitUserTask,
    SuccessCriterion, TaskOwnerAuthorizer, TaskPreferences, TaskTarget, ToolCatalogSnapshot,
    canonical_sha256,
};
use kiteframe_acp::{AcpCommand, AcpLimits};
use kiteframe_ai::{ModelClient, ModelError, ModelResponse};
use serde_json::{Value, json};
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

static CONTEXT_HARNESS_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

struct ContextThenHarnessRuntime {
    evidence_type: String,
}

impl AgentRuntime for ContextThenHarnessRuntime {
    fn validate_agent(&self, _definition: &CompiledDefinition) -> Result<(), AgentRuntimeError> {
        Ok(())
    }

    fn start(&self, input: RuntimeStart<'_>) -> Result<RuntimeTransition, AgentRuntimeError> {
        Ok(RuntimeTransition {
            idempotency_key: "context-harness-start".to_owned(),
            expected_task_revision: input.execution.task_revision,
            expected_goal_revision: input.execution.goal_revision,
            snapshot: snapshot(
                RuntimeDisposition::Running,
                KiteFrameState::WaitingForContext {
                    command_key: RuntimeCommandKey::new("r1-f0-context")?,
                },
            )?,
            commands: vec![KernelCommand {
                schema_version: 1,
                key: RuntimeCommandKey::new("r1-f0-context")?,
                payload: KernelCommandPayload::RequestContext(RequestContext {
                    evidence_type: self.evidence_type.clone(),
                    subject: json!({"repository": "acme/widgets", "pullRequest": 142}),
                }),
            }],
        })
    }

    fn handle(&self, input: RuntimeHandle<'_>) -> Result<RuntimeTransition, AgentRuntimeError> {
        let (commands, disposition, state) = match input.event {
            RuntimeEvent::ContextResolved { .. } => {
                let command_key = RuntimeCommandKey::new("r2-f0-harness")?;
                (
                    vec![KernelCommand {
                        schema_version: 1,
                        key: command_key.clone(),
                        payload: KernelCommandPayload::InvokeHarness(InvokeHarness {
                            role: ModelRole::Reasoning,
                            prompt: "Summarize the approved review context.".to_owned(),
                            goal: GoalProjection {
                                objective: "Review the pull request.".to_owned(),
                                success: vec![kiteframe::GoalCriterionProjection {
                                    id: "reviewed".to_owned(),
                                    statement: "A review summary exists.".to_owned(),
                                    evidence_type: self.evidence_type.clone(),
                                }],
                                constraints: vec![],
                                blocked_when: vec![],
                            },
                            input: json!({"repository": "acme/widgets", "pullRequest": 142}),
                            input_schema: ClosedSchema::object(
                                "harness input",
                                BTreeMap::from([
                                    ("repository".to_owned(), ClosedSchema::string()),
                                    ("pullRequest".to_owned(), ClosedSchema::integer()),
                                ]),
                            ),
                            result_schema: ClosedSchema::object("harness result", BTreeMap::new()),
                            tools: vec![],
                            projected_history: vec![],
                            limits: HarnessStructuralLimits {
                                model_turns_remaining: 1,
                                tool_calls_per_response: 1,
                                response_item_bytes: 4_096,
                                active_execution_millis_remaining: 30_000,
                            },
                        }),
                    }],
                    RuntimeDisposition::Running,
                    KiteFrameState::WaitingForHarness { command_key },
                )
            }
            RuntimeEvent::HarnessResult { .. } => (
                vec![],
                RuntimeDisposition::Returned,
                KiteFrameState::Returned {
                    result: json!("reviewed"),
                },
            ),
            RuntimeEvent::CommandFailed { code, .. } => (
                vec![KernelCommand {
                    schema_version: 1,
                    key: RuntimeCommandKey::new("r3-f0-task-fail")?,
                    payload: KernelCommandPayload::FailTask(FailTask {
                        code: code.clone(),
                        message: "context bundle delivery failed".to_owned(),
                    }),
                }],
                RuntimeDisposition::Terminating,
                KiteFrameState::Returned {
                    result: json!({"failed": code}),
                },
            ),
            _ => {
                return Err(AgentRuntimeError::InvalidTransition(format!(
                    "context harness runtime received an unexpected event: {:?}",
                    input.event
                )));
            }
        };
        Ok(RuntimeTransition {
            idempotency_key: format!("event:{}", input.event.event_id()),
            expected_task_revision: input.execution.task_revision,
            expected_goal_revision: input.execution.goal_revision,
            snapshot: snapshot(disposition, state)?,
            commands,
        })
    }
}

fn snapshot(
    disposition: RuntimeDisposition,
    state: KiteFrameState,
) -> Result<RuntimeStateSnapshot, AgentRuntimeError> {
    RuntimeStateSnapshot::new(
        disposition,
        serde_json::to_value(KiteRuntimeState {
            definition_hash: "sha256:context-harness-test".to_owned(),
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
                    history: vec![],
                    state,
                },
            )]),
        })
        .map_err(|error| AgentRuntimeError::InvalidState(error.to_string()))?,
        &RuntimeCeilings::default(),
    )
}

#[derive(Clone)]
struct FixedLoader {
    content: ContextArtifactContent,
    calls: Arc<Mutex<Vec<(String, u64)>>>,
}

struct StallingLoader {
    entered: Arc<tokio::sync::Notify>,
}

#[async_trait]
impl ContextArtifactContentLoader for StallingLoader {
    async fn load(
        &self,
        _reference: OpaqueStorageReference,
        _max_input_bytes: u64,
    ) -> Result<ContextArtifactContent, ContextArtifactLoaderError> {
        self.entered.notify_one();
        std::future::pending().await
    }
}

struct BlockingLoader {
    content: ContextArtifactContent,
    entered: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}

struct SentinelFailingLoader {
    sentinel: String,
}

#[async_trait]
impl ContextArtifactContentLoader for SentinelFailingLoader {
    async fn load(
        &self,
        _reference: OpaqueStorageReference,
        _max_input_bytes: u64,
    ) -> Result<ContextArtifactContent, ContextArtifactLoaderError> {
        Err(ContextArtifactLoaderError::Failed(self.sentinel.clone()))
    }
}

#[async_trait]
impl ContextArtifactContentLoader for BlockingLoader {
    async fn load(
        &self,
        _reference: OpaqueStorageReference,
        _max_input_bytes: u64,
    ) -> Result<ContextArtifactContent, ContextArtifactLoaderError> {
        self.entered.notify_one();
        self.release.notified().await;
        Ok(self.content.clone())
    }
}

#[async_trait]
impl ContextArtifactContentLoader for FixedLoader {
    async fn load(
        &self,
        reference: OpaqueStorageReference,
        max_input_bytes: u64,
    ) -> Result<ContextArtifactContent, ContextArtifactLoaderError> {
        self.calls
            .lock()
            .expect("loader calls lock is not poisoned")
            .push((reference.as_str().to_owned(), max_input_bytes));
        Ok(self.content.clone())
    }
}

struct CapturingPlugin {
    profile: HarnessProfile,
    envelopes: Arc<Mutex<Vec<Value>>>,
}

struct RecordingModel {
    requests: Arc<Mutex<Vec<Value>>>,
}

#[async_trait]
impl ModelClient for RecordingModel {
    async fn respond(
        &self,
        request: kiteframe_ai::ModelRequest,
    ) -> Result<ModelResponse, ModelError> {
        self.requests
            .lock()
            .unwrap()
            .push(request.input.first().cloned().unwrap());
        Ok(ModelResponse {
            items: vec![json!({
                "type": "function_call",
                "name": "complete_task",
                "arguments": {"outcome": "reviewed", "fields": {}}
            })],
        })
    }
}

#[async_trait]
impl HarnessPlugin for CapturingPlugin {
    fn profile(&self) -> &HarnessProfile {
        &self.profile
    }

    async fn describe_capabilities(&self) -> Result<HarnessCapabilities, HarnessFailure> {
        Ok(HarnessCapabilities {
            protocol_version: 1,
            implementation_name: "context-harness-capture".to_owned(),
            implementation_version: "test".to_owned(),
            supported: self.profile.required.clone(),
        })
    }

    async fn start_invocation(
        &self,
        request: kiteframe::HarnessRequestEnvelope,
        events: HarnessEventSender,
        _approvals: Arc<dyn HarnessApprovalBroker>,
        _cancellation: kiteframe::harness::HarnessCancellation,
    ) -> HarnessTerminal {
        self.envelopes
            .lock()
            .expect("captured envelope lock is not poisoned")
            .push(serde_json::to_value(&request).expect("request is serializable"));
        if let Err(error) = emit_and_wait(&events, HarnessInvocationEvent::Started).await {
            return HarnessTerminal::OutcomeUnknown(error);
        }
        if let Err(error) = events.commit_acceptance().await {
            return HarnessTerminal::OutcomeUnknown(error);
        }
        HarnessTerminal::Completed(HarnessInvocationOutput {
            outcome: "reviewed".to_owned(),
            fields: json!({}),
            history: vec![],
        })
    }
}

struct ContextHarnessFixture {
    store: Arc<PostgresStore>,
    kernel: Arc<AgentKernel>,
    owner: PrincipalId,
    connector: PrincipalId,
    connector_id: ConnectorId,
    session_id: kiteframe::SessionId,
    task_id: kiteframe::UserTaskId,
    context_command_id: kiteframe::AgentCommandId,
    profile: HarnessProfile,
}

struct ScopedHarnessDispatcher {
    dispatcher: AgentCommandDispatcher,
    task_id: kiteframe::UserTaskId,
}

impl ScopedHarnessDispatcher {
    async fn tick_agent_commands(
        &self,
        limit: i64,
    ) -> Result<usize, kiteframe::HarnessDispatcherError> {
        self.dispatcher
            .tick_agent_commands_for_task(&self.task_id, limit)
            .await
    }

    fn with_test_barrier(mut self, barrier: Arc<HarnessDispatcherTestBarrier>) -> Self {
        self.dispatcher = self.dispatcher.with_test_barrier(barrier);
        self
    }
}

impl ContextHarnessFixture {
    async fn pending(profile: HarnessProfile) -> Option<Self> {
        Self::pending_with_limits(profile, default_connector_limits()).await
    }

    async fn pending_with_limits(profile: HarnessProfile, limits: ConnectorLimits) -> Option<Self> {
        let database_url = std::env::var("DATABASE_URL").ok()?;
        let store = Arc::new(PostgresStore::connect(&database_url).await.unwrap());
        let owner = PrincipalId::new(format!("context-harness-owner-{}", Uuid::now_v7())).unwrap();
        let workspace =
            std::env::temp_dir().join(format!("kiteframe-context-harness-{}", Uuid::now_v7()));
        std::fs::create_dir_all(&workspace).unwrap();
        let session = store
            .create_session(CreateSession {
                principal: owner.clone(),
                working_directory: workspace.to_string_lossy().into_owned(),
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
                ClosedSchema::object("input", BTreeMap::new()),
                ClosedSchema::object("output", BTreeMap::new()),
                BTreeSet::new(),
                EffectKind::ReadOnly,
                RecoverySupport::NotRequired,
            )
            .unwrap()],
        )
        .unwrap();
        store.append_catalog_epoch(&catalog).await.unwrap();
        let evidence_type = format!("review.thread.x{}.v1", Uuid::now_v7().simple());
        let definition = compiled_definition(&catalog, &evidence_type);
        let published = store
            .publish(session.id.clone(), &definition, &definition.source)
            .await
            .unwrap();
        let task = store
            .submit_user_task(
                &owner,
                SubmitUserTask {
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
                        objective: "Review the pull request.".to_owned(),
                        success: vec![SuccessCriterion {
                            id: "reviewed".to_owned(),
                            statement: "A review summary exists.".to_owned(),
                            evidence: evidence_type.clone(),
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
        let connector = owner.clone();
        let connector_id =
            ConnectorId::new(format!("context-harness-{}", Uuid::now_v7().simple())).unwrap();
        store
            .register_connector_configuration(
                &connector,
                &context_registration(connector_id.clone(), &evidence_type, limits),
            )
            .await
            .unwrap();
        let kernel = Arc::new(AgentKernel::with_test_runtime(
            store.clone(),
            Arc::new(ContextThenHarnessRuntime {
                evidence_type: evidence_type.clone(),
            }),
            Arc::new(TaskOwnerAuthorizer::new(store.clone())),
        ));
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
        let context_command_id = kiteframe::AgentCommandId::new(
            sqlx::query_scalar(
                "SELECT id FROM agent_commands WHERE task_id = $1 AND runtime_key = 'r1-f0-context'",
            )
            .bind(task.id.as_uuid())
            .fetch_one(store.pool())
            .await
            .unwrap(),
        );
        Some(Self {
            store,
            kernel,
            owner,
            connector,
            connector_id,
            session_id: session.id,
            task_id: task.id,
            context_command_id,
            profile,
        })
    }

    async fn resolve_and_dispatch(&self, content: &ContextArtifactContent) -> Uuid {
        self.resolve_and_dispatch_with_classification(content, "internal")
            .await
    }

    async fn resolve_and_dispatch_with_classification(
        &self,
        content: &ContextArtifactContent,
        classification: &str,
    ) -> Uuid {
        self.resolve_and_dispatch_with_submission(
            content,
            "2099-01-01T00:00:00Z",
            canonical_sha256(content).unwrap(),
            classification,
        )
        .await
    }

    async fn resolve_and_dispatch_with_expiry(
        &self,
        content: &ContextArtifactContent,
        expires_at: &str,
    ) -> Uuid {
        self.resolve_and_dispatch_with_digest(
            content,
            expires_at,
            canonical_sha256(content).unwrap(),
        )
        .await
    }

    async fn resolve_and_dispatch_with_digest(
        &self,
        content: &ContextArtifactContent,
        expires_at: &str,
        complete_digest: String,
    ) -> Uuid {
        self.resolve_and_dispatch_with_submission(content, expires_at, complete_digest, "internal")
            .await
    }

    async fn resolve_and_dispatch_with_submission(
        &self,
        _content: &ContextArtifactContent,
        expires_at: &str,
        complete_digest: String,
        classification: &str,
    ) -> Uuid {
        let artifact = self
            .store
            .resolve_context(
                &self.connector,
                &ResolveContext {
                    connector_id: self.connector_id.clone(),
                    configuration_version: 1,
                    context_role_id: "review-context".to_owned(),
                    session_id: self.session_id.clone(),
                    task_id: self.task_id.clone(),
                    command_id: self.context_command_id.clone(),
                    expected_command_revision: 0,
                    idempotency_key: IdempotencyKey::new(format!("receipt-{}", Uuid::now_v7()))
                        .unwrap(),
                    artifact: ContextArtifactSubmission {
                        metadata: json!([{"id": 1, "text": "one"}, {"id": 2, "text": "two"}]),
                        classification: classification.to_owned(),
                        storage_reference: OpaqueStorageReference::new("opaque/review-thread-142")
                            .unwrap(),
                        expires_at: expires_at.to_owned(),
                        source_digest: digest('a'),
                        derived_digest: digest('b'),
                        complete_digest,
                    },
                },
            )
            .await
            .unwrap();
        ContextResultDispatcher::new(self.kernel.clone())
            .dispatch_artifact(artifact.artifact_id)
            .await
            .unwrap();
        artifact.artifact_id
    }

    async fn dispatcher(
        &self,
        loader: Arc<dyn ContextArtifactContentLoader>,
        envelopes: Arc<Mutex<Vec<Value>>>,
    ) -> ScopedHarnessDispatcher {
        self.dispatcher_with_plugin(
            loader,
            Arc::new(CapturingPlugin {
                profile: self.profile.clone(),
                envelopes,
            }),
        )
        .await
    }

    async fn dispatcher_with_plugin(
        &self,
        loader: Arc<dyn ContextArtifactContentLoader>,
        plugin: Arc<dyn HarnessPlugin>,
    ) -> ScopedHarnessDispatcher {
        self.store
            .register_harness_plugin(kiteframe::store::HarnessPluginRegistration {
                profile_id: self.profile.id.clone(),
                profile_digest: self.profile.digest().unwrap(),
                source_repository: self.profile.source_repository.clone(),
                source_revision: self.profile.source_revision.clone(),
                transport: self.profile.transport,
                enabled: true,
            })
            .await
            .unwrap();
        let mut registry = HarnessRegistry::new();
        registry.register(plugin).await.unwrap();
        let dispatcher = self
            .kernel
            .clone()
            .with_harness_registry_routes(
                Arc::new(registry),
                Arc::new(DenyApprovals),
                HarnessConfig::from_test_values([(
                    "KITEFRAME_REASONING_HARNESS_PROFILE",
                    self.profile.id.as_str(),
                )])
                .unwrap()
                .harness_routes(
                    builtin_harness_profile("0123456789abcdef0123456789abcdef01234567")
                        .unwrap()
                        .id,
                ),
            )
            .with_context_loader(loader);
        ScopedHarnessDispatcher {
            dispatcher,
            task_id: self.task_id.clone(),
        }
    }
}

#[derive(Clone, Copy)]
struct DenyApprovals;

#[async_trait]
impl HarnessApprovalBroker for DenyApprovals {
    async fn decide(&self, _request: HarnessApprovalRequest) -> HarnessApprovalDecision {
        HarnessApprovalDecision::RejectOnce
    }
}

fn context_registration(
    connector_id: ConnectorId,
    evidence_type: &str,
    limits: ConnectorLimits,
) -> RegisterConnectorConfiguration {
    RegisterConnectorConfiguration {
        connector_id,
        idempotency_key: IdempotencyKey::new(format!("register-{}", Uuid::now_v7())).unwrap(),
        configuration: ConnectorConfiguration {
            schema_version: 1,
            limits,
            roles: vec![ConnectorRole::Context(ContextRole {
                role_id: "review-context".to_owned(),
                context_definitions: vec![ContextDefinition {
                    evidence_type: evidence_type.to_owned(),
                    subject_schema: ClosedSchema::object(
                        "review subject",
                        BTreeMap::from([
                            ("repository".to_owned(), ClosedSchema::string()),
                            ("pullRequest".to_owned(), ClosedSchema::integer()),
                        ]),
                    ),
                    artifact_schema: ClosedSchema::array(ClosedSchema::object(
                        "review thread",
                        BTreeMap::from([
                            ("id".to_owned(), ClosedSchema::integer()),
                            ("text".to_owned(), ClosedSchema::string()),
                        ]),
                    )),
                }],
            })],
            bindings: vec![],
        },
    }
}

fn default_connector_limits() -> ConnectorLimits {
    ConnectorLimits {
        max_normalized_event_bytes: 1_024,
        max_rejected_metadata_bytes: 1_024,
        max_context_request_bytes: 1_024,
        max_artifact_metadata_bytes: 1_024,
        max_context_bundle_bytes: 16_384,
    }
}

fn compiled_definition(catalog: &ToolCatalogSnapshot, evidence_type: &str) -> CompiledDefinition {
    let name = format!("context_harness_{}", Uuid::now_v7().simple());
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
    .unwrap()
}

fn digest(character: char) -> String {
    std::iter::repeat_n(character, 64).collect()
}

pub(crate) async fn scenario_resolved_context_reaches_the_real_builtin_harness_envelope() {
    let _guard = CONTEXT_HARNESS_TEST_LOCK.lock().await;
    let Some(fixture) = ContextHarnessFixture::pending(
        builtin_harness_profile("0123456789abcdef0123456789abcdef01234567").unwrap(),
    )
    .await
    else {
        eprintln!("SKIP context_harness_composition: DATABASE_URL is not set");
        return;
    };
    let content = ContextArtifactContent::Json(json!([
        {"id": 1, "text": "one"},
        {"id": 2, "text": "two"}
    ]));
    let artifact_id = fixture.resolve_and_dispatch(&content).await;
    let calls = Arc::new(Mutex::new(Vec::new()));
    let envelopes = Arc::new(Mutex::new(Vec::new()));
    let dispatcher = fixture
        .dispatcher(
            Arc::new(FixedLoader {
                content: content.clone(),
                calls: calls.clone(),
            }),
            envelopes.clone(),
        )
        .await;

    assert_eq!(dispatcher.tick_agent_commands(8).await.unwrap(), 1);
    assert_eq!(
        calls.lock().unwrap().as_slice(),
        [("opaque/review-thread-142".to_owned(), 16 * 1024 * 1024)]
    );
    let captured = envelopes.lock().unwrap().clone();
    assert_eq!(captured.len(), 1);
    let envelope = &captured[0];
    assert_eq!(
        envelope["contextBundle"]["artifacts"][0]["artifactId"],
        json!(artifact_id)
    );
    assert_eq!(
        envelope["contextBundle"]["artifacts"][0]["content"],
        json!([
            {"id": 1, "text": "one"},
            {"id": 2, "text": "two"}
        ])
    );
    let wire = serde_json::to_string(envelope).unwrap();
    for forbidden in [
        "storageReference",
        "connectorId",
        "credential",
        "secret",
        "token",
    ] {
        assert!(
            !wire.contains(forbidden),
            "harness context must not expose {forbidden}"
        );
    }
    let command = fixture
        .store
        .load_agent_command_context(
            fixture.session_id.clone(),
            fixture.task_id.clone(),
            kiteframe::AgentCommandId::new(
                sqlx::query_scalar("SELECT id FROM agent_commands WHERE task_id = $1 AND runtime_key = 'r2-f0-harness'")
                    .bind(fixture.task_id.as_uuid())
                    .fetch_one(fixture.store.pool())
                    .await
                    .unwrap(),
            ),
        )
        .await
        .unwrap();
    assert!(matches!(
        command.command.payload,
        KernelCommandPayload::InvokeHarness(_)
    ));
    assert_eq!(
        command.command.state,
        kiteframe::AgentCommandState::Completed
    );
}

pub(crate) async fn scenario_builtin_and_acp_profiles_receive_the_same_production_context_bundle() {
    let _guard = CONTEXT_HARNESS_TEST_LOCK.lock().await;
    let builtin = builtin_harness_profile("0123456789abcdef0123456789abcdef01234567").unwrap();
    let acp = HarnessProfile::from_json(include_bytes!(
        "../../config/harness-profiles/codex-acp-v1.json"
    ))
    .unwrap();
    let content = ContextArtifactContent::Json(json!([
        {"id": 1, "text": "one"},
        {"id": 2, "text": "two"}
    ]));
    let mut bundles = Vec::new();
    for profile in [builtin, acp] {
        let Some(fixture) = ContextHarnessFixture::pending(profile).await else {
            eprintln!("SKIP context_harness_composition: DATABASE_URL is not set");
            return;
        };
        fixture.resolve_and_dispatch(&content).await;
        let envelopes = Arc::new(Mutex::new(Vec::new()));
        let dispatcher = fixture
            .dispatcher(
                Arc::new(FixedLoader {
                    content: content.clone(),
                    calls: Arc::new(Mutex::new(Vec::new())),
                }),
                envelopes.clone(),
            )
            .await;
        assert_eq!(dispatcher.tick_agent_commands(8).await.unwrap(), 1);
        bundles.push(envelopes.lock().unwrap()[0]["contextBundle"].clone());
    }
    assert_eq!(bundles[0]["maxBytes"], bundles[1]["maxBytes"]);
    for field in ["classification", "schema", "completeDigest", "content"] {
        assert_eq!(
            bundles[0]["artifacts"][0][field], bundles[1]["artifacts"][0][field],
            "builtin and ACP must receive equivalent bounded {field}",
        );
    }
}

pub(crate) async fn scenario_real_builtin_plugin_receives_context_bundle_through_dispatcher() {
    let _guard = CONTEXT_HARNESS_TEST_LOCK.lock().await;
    let profile = builtin_harness_profile("0123456789abcdef0123456789abcdef01234567").unwrap();
    let Some(fixture) = ContextHarnessFixture::pending(profile.clone()).await else {
        return;
    };
    let content = ContextArtifactContent::Json(json!([{ "id": 1, "text": "one" }]));
    fixture.resolve_and_dispatch(&content).await;
    let requests = Arc::new(Mutex::new(Vec::new()));
    let dispatcher = fixture
        .dispatcher_with_plugin(
            Arc::new(FixedLoader {
                content,
                calls: Arc::new(Mutex::new(Vec::new())),
            }),
            Arc::new(BuiltinHarnessPlugin::new(
                profile,
                Arc::new(RecordingModel {
                    requests: requests.clone(),
                }),
            )),
        )
        .await;
    assert_eq!(dispatcher.tick_agent_commands(8).await.unwrap(), 1);
    let request = requests.lock().unwrap().pop().unwrap();
    assert_eq!(
        request["contextBundle"]["artifacts"][0]["content"],
        json!([{ "id": 1, "text": "one" }])
    );
}

pub(crate) async fn scenario_real_acp_plugin_receives_context_bundle_through_dispatcher() {
    let _guard = CONTEXT_HARNESS_TEST_LOCK.lock().await;
    let profile = HarnessProfile::from_json(include_bytes!(
        "../../config/harness-profiles/codex-acp-v1.json"
    ))
    .unwrap();
    let Some(fixture) = ContextHarnessFixture::pending(profile.clone()).await else {
        return;
    };
    let content = ContextArtifactContent::Json(json!([{ "id": 1, "text": "one" }]));
    fixture.resolve_and_dispatch(&content).await;
    let observation =
        std::env::temp_dir().join(format!("kiteframe-context-acp-{}.json", Uuid::now_v7()));
    let plugin = AcpHarnessPlugin::with_environment(
        profile.clone(),
        AcpCommand {
            program: PathBuf::from(env!("CARGO_BIN_EXE_kiteframe-fake-acp")),
            args: vec![],
            source_revision: profile.source_revision.clone(),
        },
        AcpLimits {
            max_frame_bytes: 64 * 1024,
            shutdown_grace: std::time::Duration::from_millis(250),
            max_pre_accept_attempts: 1,
        },
        BTreeMap::from([
            (
                OsString::from("KITEFRAME_FAKE_ACP_SCRIPT"),
                fixture_path("core-success.json").into_os_string(),
            ),
            (
                OsString::from("KITEFRAME_FAKE_ACP_OBSERVATION"),
                observation.clone().into_os_string(),
            ),
            (
                OsString::from("KITEFRAME_FAKE_ACP_ALLOW_REGISTRATION_EOF"),
                OsString::from("1"),
            ),
        ]),
    );
    let dispatcher = fixture
        .dispatcher_with_plugin(
            Arc::new(FixedLoader {
                content,
                calls: Arc::new(Mutex::new(Vec::new())),
            }),
            Arc::new(plugin),
        )
        .await;
    assert_eq!(dispatcher.tick_agent_commands(8).await.unwrap(), 1);
    let observed: Value = serde_json::from_slice(&std::fs::read(&observation).unwrap()).unwrap();
    let prompt = observed["promptText"].as_str().unwrap();
    assert!(prompt.contains("\"contextBundle\""));
    assert!(prompt.contains("\"classification\":\"internal\""));
    assert!(prompt.contains("\"content\":[{\"id\":1,\"text\":\"one\"}]"));
    let _ = std::fs::remove_file(observation);
}

fn fixture_path(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/acp")
        .join(name)
}

pub(crate) async fn scenario_absent_or_expired_context_content_fails_before_plugin_invocation() {
    let _guard = CONTEXT_HARNESS_TEST_LOCK.lock().await;
    let profile = builtin_harness_profile("0123456789abcdef0123456789abcdef01234567").unwrap();
    let content = ContextArtifactContent::Json(json!([{ "id": 1, "text": "one" }]));

    let Some(absent) = ContextHarnessFixture::pending(profile.clone()).await else {
        eprintln!("SKIP context_harness_composition: DATABASE_URL is not set");
        return;
    };
    absent.resolve_and_dispatch(&content).await;
    let absent_envelopes = Arc::new(Mutex::new(Vec::new()));
    let absent_dispatcher = absent
        .dispatcher(
            Arc::new(DenyContextArtifactContentLoader),
            absent_envelopes.clone(),
        )
        .await;
    assert_eq!(absent_dispatcher.tick_agent_commands(8).await.unwrap(), 1);
    assert!(absent_envelopes.lock().unwrap().is_empty());

    let Some(expired) = ContextHarnessFixture::pending(profile).await else {
        unreachable!("configured database remains available")
    };
    expired
        .resolve_and_dispatch_with_expiry(&content, "2020-01-01T00:00:00Z")
        .await;
    let loader_calls = Arc::new(Mutex::new(Vec::new()));
    let expired_envelopes = Arc::new(Mutex::new(Vec::new()));
    let expired_dispatcher = expired
        .dispatcher(
            Arc::new(FixedLoader {
                content,
                calls: loader_calls.clone(),
            }),
            expired_envelopes.clone(),
        )
        .await;
    assert_eq!(expired_dispatcher.tick_agent_commands(8).await.unwrap(), 1);
    assert!(loader_calls.lock().unwrap().is_empty());
    assert!(expired_envelopes.lock().unwrap().is_empty());
}

#[allow(dead_code)]
pub(crate) async fn scenario_context_from_a_foreign_connector_never_reaches_the_plugin() {
    let _guard = CONTEXT_HARNESS_TEST_LOCK.lock().await;
    let profile = builtin_harness_profile("0123456789abcdef0123456789abcdef01234567").unwrap();
    let Some(fixture) = ContextHarnessFixture::pending(profile).await else {
        return;
    };
    let content = ContextArtifactContent::Json(json!([{ "id": 1, "text": "one" }]));
    fixture.resolve_and_dispatch(&content).await;
    // The rows a task holds when its context came from another principal's
    // connector before selection checked ownership.
    let task_owner = format!("context-harness-victim-{}", Uuid::now_v7());
    let mut tx = fixture.store.pool().begin().await.unwrap();
    sqlx::query("ALTER TABLE user_tasks DISABLE TRIGGER user_tasks_reject_contract_update")
        .execute(&mut *tx)
        .await
        .unwrap();
    for (table, key) in [("sessions", "id"), ("user_tasks", "session_id")] {
        sqlx::query(&format!(
            "UPDATE {table} SET principal = $1 WHERE {key} = $2"
        ))
        .bind(&task_owner)
        .bind(fixture.session_id.as_uuid())
        .execute(&mut *tx)
        .await
        .unwrap();
    }
    sqlx::query("ALTER TABLE user_tasks ENABLE TRIGGER user_tasks_reject_contract_update")
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let loader_calls = Arc::new(Mutex::new(Vec::new()));
    let envelopes = Arc::new(Mutex::new(Vec::new()));
    let dispatcher = fixture
        .dispatcher(
            Arc::new(FixedLoader {
                content,
                calls: loader_calls.clone(),
            }),
            envelopes.clone(),
        )
        .await;

    assert_eq!(dispatcher.tick_agent_commands(8).await.unwrap(), 1);

    assert!(loader_calls.lock().unwrap().is_empty());
    assert!(envelopes.lock().unwrap().is_empty());
}

pub(crate) async fn scenario_digest_or_schema_invalid_loader_content_never_reaches_the_plugin() {
    let _guard = CONTEXT_HARNESS_TEST_LOCK.lock().await;
    let profile = builtin_harness_profile("0123456789abcdef0123456789abcdef01234567").unwrap();
    let valid = ContextArtifactContent::Json(json!([{ "id": 1, "text": "one" }]));
    let invalid_schema = ContextArtifactContent::Json(json!([{ "id": "wrong", "text": "one" }]));
    for (receipt_content, loader_content, digest) in [
        (
            valid.clone(),
            valid.clone(),
            canonical_sha256(&invalid_schema).unwrap(),
        ),
        (
            invalid_schema.clone(),
            invalid_schema.clone(),
            canonical_sha256(&invalid_schema).unwrap(),
        ),
    ] {
        let Some(fixture) = ContextHarnessFixture::pending(profile.clone()).await else {
            eprintln!("SKIP context_harness_composition: DATABASE_URL is not set");
            return;
        };
        fixture
            .resolve_and_dispatch_with_digest(&receipt_content, "2099-01-01T00:00:00Z", digest)
            .await;
        let envelopes = Arc::new(Mutex::new(Vec::new()));
        let dispatcher = fixture
            .dispatcher(
                Arc::new(FixedLoader {
                    content: loader_content,
                    calls: Arc::new(Mutex::new(Vec::new())),
                }),
                envelopes.clone(),
            )
            .await;
        assert_eq!(dispatcher.tick_agent_commands(8).await.unwrap(), 1);
        assert!(envelopes.lock().unwrap().is_empty());
    }
}

pub(crate) async fn scenario_fixed_input_and_pinned_output_limits_fail_before_plugin_invocation() {
    let _guard = CONTEXT_HARNESS_TEST_LOCK.lock().await;
    let profile = builtin_harness_profile("0123456789abcdef0123456789abcdef01234567").unwrap();
    let oversized = ContextArtifactContent::Text("x".repeat(16 * 1024 * 1024 + 1));
    let receipt = ContextArtifactContent::Json(json!([{ "id": 1, "text": "one" }]));
    let Some(fixture) = ContextHarnessFixture::pending(profile).await else {
        return;
    };
    fixture.resolve_and_dispatch(&receipt).await;
    let envelopes = Arc::new(Mutex::new(Vec::new()));
    let dispatcher = fixture
        .dispatcher(
            Arc::new(FixedLoader {
                content: oversized,
                calls: Arc::new(Mutex::new(Vec::new())),
            }),
            envelopes.clone(),
        )
        .await;
    assert!(dispatcher.tick_agent_commands(8).await.unwrap() >= 1);
    assert!(envelopes.lock().unwrap().is_empty());
}

pub(crate) async fn scenario_sensitive_classification_and_pinned_output_limit_fail_before_plugin() {
    let _guard = CONTEXT_HARNESS_TEST_LOCK.lock().await;
    let profile = builtin_harness_profile("0123456789abcdef0123456789abcdef01234567").unwrap();
    let content = ContextArtifactContent::Json(json!([{ "id": 1, "text": "one" }]));
    let Some(sensitive) = ContextHarnessFixture::pending(profile.clone()).await else {
        return;
    };
    let artifact = sensitive
        .resolve_and_dispatch_with_classification(&content, "sensitive")
        .await;
    let stored: String =
        sqlx::query_scalar("SELECT classification FROM context_artifacts WHERE id = $1")
            .bind(artifact)
            .fetch_one(sensitive.store.pool())
            .await
            .unwrap();
    assert_eq!(stored, "sensitive");
    let sensitive_calls = Arc::new(Mutex::new(Vec::new()));
    let sensitive_envelopes = Arc::new(Mutex::new(Vec::new()));
    let sensitive_dispatcher = sensitive
        .dispatcher(
            Arc::new(FixedLoader {
                content: content.clone(),
                calls: sensitive_calls.clone(),
            }),
            sensitive_envelopes.clone(),
        )
        .await;
    assert!(sensitive_dispatcher.tick_agent_commands(8).await.unwrap() >= 1);
    assert!(sensitive_calls.lock().unwrap().is_empty());
    assert!(sensitive_envelopes.lock().unwrap().is_empty());

    let mut output_limits = default_connector_limits();
    output_limits.max_context_bundle_bytes = 1;
    let Some(output_limited) =
        ContextHarnessFixture::pending_with_limits(profile, output_limits).await
    else {
        return;
    };
    output_limited.resolve_and_dispatch(&content).await;
    let output_envelopes = Arc::new(Mutex::new(Vec::new()));
    let output_dispatcher = output_limited
        .dispatcher(
            Arc::new(FixedLoader {
                content,
                calls: Arc::new(Mutex::new(Vec::new())),
            }),
            output_envelopes.clone(),
        )
        .await;
    assert!(output_dispatcher.tick_agent_commands(8).await.unwrap() >= 1);
    assert!(output_envelopes.lock().unwrap().is_empty());
}

pub(crate) async fn scenario_cancelling_a_stalled_context_loader_never_invokes_the_plugin() {
    let _guard = CONTEXT_HARNESS_TEST_LOCK.lock().await;
    let profile = builtin_harness_profile("0123456789abcdef0123456789abcdef01234567").unwrap();
    let Some(fixture) = ContextHarnessFixture::pending(profile).await else {
        return;
    };
    let content = ContextArtifactContent::Json(json!([{ "id": 1, "text": "one" }]));
    fixture.resolve_and_dispatch(&content).await;
    let entered = Arc::new(tokio::sync::Notify::new());
    let envelopes = Arc::new(Mutex::new(Vec::new()));
    let dispatcher = Arc::new(
        fixture
            .dispatcher(
                Arc::new(StallingLoader {
                    entered: entered.clone(),
                }),
                envelopes.clone(),
            )
            .await,
    );
    let ticking = {
        let dispatcher = dispatcher.clone();
        tokio::spawn(async move { dispatcher.tick_agent_commands(8).await })
    };
    tokio::time::timeout(std::time::Duration::from_secs(5), entered.notified())
        .await
        .expect("dispatcher reached the real context loader");
    let execution = fixture
        .store
        .get_agent_execution(fixture.session_id.clone(), fixture.task_id.clone())
        .await
        .unwrap();
    fixture
        .kernel
        .cancel_task(
            &fixture.owner,
            CancelUserTask {
                session_id: fixture.session_id.clone(),
                task_id: fixture.task_id.clone(),
                expected_task_revision: execution.task_revision,
                expected_goal_revision: execution.goal_revision,
                reason: Some("cancel stalled loader".to_owned()),
                idempotency_key: IdempotencyKey::new(format!("cancel-loader-{}", Uuid::now_v7()))
                    .unwrap(),
            },
        )
        .await
        .unwrap();
    assert_eq!(ticking.await.unwrap().unwrap(), 1);
    assert!(envelopes.lock().unwrap().is_empty());
    let terminal: bool = sqlx::query_scalar(
        "SELECT terminal FROM harness_invocations WHERE command_id = ( \
         SELECT id FROM agent_commands WHERE task_id = $1 AND runtime_key = 'r2-f0-harness')",
    )
    .bind(fixture.task_id.as_uuid())
    .fetch_one(fixture.store.pool())
    .await
    .unwrap();
    assert!(
        terminal,
        "cancellation settles the durable invocation without a plugin envelope"
    );
}

pub(crate) async fn scenario_concurrent_dispatcher_ticks_invoke_context_harness_once() {
    let _guard = CONTEXT_HARNESS_TEST_LOCK.lock().await;
    let profile = builtin_harness_profile("0123456789abcdef0123456789abcdef01234567").unwrap();
    let Some(fixture) = ContextHarnessFixture::pending(profile).await else {
        return;
    };
    let content = ContextArtifactContent::Json(json!([{ "id": 1, "text": "one" }]));
    fixture.resolve_and_dispatch(&content).await;
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let envelopes = Arc::new(Mutex::new(Vec::new()));
    let dispatcher = Arc::new(
        fixture
            .dispatcher(
                Arc::new(BlockingLoader {
                    content,
                    entered: entered.clone(),
                    release: release.clone(),
                }),
                envelopes.clone(),
            )
            .await,
    );
    let first_tick = {
        let dispatcher = dispatcher.clone();
        tokio::spawn(async move { dispatcher.tick_agent_commands(8).await })
    };
    tokio::time::timeout(std::time::Duration::from_secs(5), entered.notified())
        .await
        .expect("first dispatcher owns the context loader");
    let second_tick = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        dispatcher.tick_agent_commands(8),
    )
    .await
    .expect("duplicate dispatcher tick returns without waiting for the loader")
    .unwrap();
    assert_eq!(second_tick, 1);
    assert!(envelopes.lock().unwrap().is_empty());
    release.notify_one();
    assert_eq!(first_tick.await.unwrap().unwrap(), 1);
    assert_eq!(envelopes.lock().unwrap().len(), 1);
    let (invocations, terminal): (i64, bool) = sqlx::query_as(
        "SELECT COUNT(*)::BIGINT, bool_and(terminal) \
         FROM harness_invocations WHERE command_id = ( \
         SELECT id FROM agent_commands WHERE task_id = $1 AND runtime_key = 'r2-f0-harness')",
    )
    .bind(fixture.task_id.as_uuid())
    .fetch_one(fixture.store.pool())
    .await
    .unwrap();
    assert_eq!(invocations, 1);
    assert!(terminal);
}

pub(crate) async fn scenario_context_bundle_and_harness_envelope_are_never_durable() {
    let _guard = CONTEXT_HARNESS_TEST_LOCK.lock().await;
    let profile = builtin_harness_profile("0123456789abcdef0123456789abcdef01234567").unwrap();
    let Some(fixture) = ContextHarnessFixture::pending(profile).await else {
        return;
    };
    let marker = "transient-context-bundle-content-4fa61fb1";
    let content = ContextArtifactContent::Json(json!([{ "id": 1, "text": marker }]));
    fixture.resolve_and_dispatch(&content).await;
    let envelopes = Arc::new(Mutex::new(Vec::new()));
    let dispatcher = fixture
        .dispatcher(
            Arc::new(FixedLoader {
                content,
                calls: Arc::new(Mutex::new(Vec::new())),
            }),
            envelopes.clone(),
        )
        .await;
    assert_eq!(dispatcher.tick_agent_commands(8).await.unwrap(), 1);
    let captured = envelopes.lock().unwrap().clone();
    assert_eq!(captured.len(), 1);
    assert!(captured[0].to_string().contains(marker));
    drop(captured);

    let durable_rows: String = sqlx::query_scalar(
        "SELECT COALESCE(string_agg(row, E'\\n'), '') FROM ( \
         SELECT to_jsonb(a)::TEXT AS row FROM context_artifacts AS a WHERE a.task_id = $1 \
         UNION ALL \
         SELECT to_jsonb(c)::TEXT AS row FROM agent_commands AS c WHERE c.task_id = $1 \
         UNION ALL \
         SELECT to_jsonb(t)::TEXT AS row FROM agent_transitions AS t WHERE t.task_id = $1 \
         UNION ALL \
         SELECT to_jsonb(e)::TEXT AS row FROM agent_task_events AS e WHERE e.task_id = $1 \
         UNION ALL \
         SELECT to_jsonb(h)::TEXT AS row FROM harness_invocations AS h \
         JOIN agent_commands AS c ON c.id = h.command_id WHERE c.task_id = $1 \
         UNION ALL \
         SELECT to_jsonb(he)::TEXT AS row FROM harness_invocation_events AS he \
         JOIN harness_invocations AS h ON h.invocation_id = he.invocation_id \
         JOIN agent_commands AS c ON c.id = h.command_id WHERE c.task_id = $1 \
         ) AS durable_rows",
    )
    .bind(fixture.task_id.as_uuid())
    .fetch_one(fixture.store.pool())
    .await
    .unwrap();
    assert!(!durable_rows.contains(marker));
    assert!(!durable_rows.contains("contextBundle"));
    assert!(!durable_rows.contains("harnessEnvelope"));
}

pub(crate) async fn scenario_sensitive_artifact_is_rejected_by_post_load_materialization() {
    let _guard = CONTEXT_HARNESS_TEST_LOCK.lock().await;
    let profile = builtin_harness_profile("0123456789abcdef0123456789abcdef01234567").unwrap();
    let Some(fixture) = ContextHarnessFixture::pending(profile).await else {
        return;
    };
    let content = ContextArtifactContent::Json(json!([{ "id": 1, "text": "one" }]));
    let artifact_id = fixture
        .resolve_and_dispatch_with_classification(&content, "sensitive")
        .await;
    assert!(matches!(
        fixture
            .store
            .materialize_context_bundle(
                &fixture.owner,
                ContextBundleRequest {
                    task_id: fixture.task_id.clone(),
                    artifact_id,
                    content,
                    max_input_bytes: 16 * 1024 * 1024,
                    truncation: ContextTruncation::Forbidden,
                },
            )
            .await,
        Err(kiteframe::StoreError::AgentTransitionInvalid(message))
            if message == "context_artifact_sensitive"
    ));
}

pub(crate) async fn scenario_loader_error_detail_is_not_persisted_in_terminal_rows() {
    let _guard = CONTEXT_HARNESS_TEST_LOCK.lock().await;
    let profile = builtin_harness_profile("0123456789abcdef0123456789abcdef01234567").unwrap();
    let Some(fixture) = ContextHarnessFixture::pending(profile).await else {
        return;
    };
    let content = ContextArtifactContent::Json(json!([{ "id": 1, "text": "one" }]));
    fixture.resolve_and_dispatch(&content).await;
    let sentinel = "loader-private-reference-6ee08006".to_owned();
    let envelopes = Arc::new(Mutex::new(Vec::new()));
    let dispatcher = fixture
        .dispatcher(
            Arc::new(SentinelFailingLoader {
                sentinel: sentinel.clone(),
            }),
            envelopes.clone(),
        )
        .await;
    assert!(dispatcher.tick_agent_commands(8).await.unwrap() >= 1);
    assert!(envelopes.lock().unwrap().is_empty());
    let durable_rows: String = sqlx::query_scalar(
        "SELECT COALESCE(string_agg(row, E'\\n'), '') FROM ( \
         SELECT to_jsonb(c)::TEXT AS row FROM agent_commands AS c WHERE c.task_id = $1 \
         UNION ALL SELECT to_jsonb(h)::TEXT AS row FROM harness_invocations AS h \
         JOIN agent_commands AS c ON c.id = h.command_id WHERE c.task_id = $1 \
         UNION ALL SELECT to_jsonb(e)::TEXT AS row FROM agent_task_events AS e WHERE e.task_id = $1 \
         ) AS durable_rows",
    )
    .bind(fixture.task_id.as_uuid())
    .fetch_one(fixture.store.pool())
    .await
    .unwrap();
    assert!(!durable_rows.contains(&sentinel));
}

pub(crate) async fn scenario_pause_after_context_load_preserves_a_resumable_pre_accept_attempt() {
    let _guard = CONTEXT_HARNESS_TEST_LOCK.lock().await;
    let profile = builtin_harness_profile("0123456789abcdef0123456789abcdef01234567").unwrap();
    let Some(fixture) = ContextHarnessFixture::pending(profile).await else {
        return;
    };
    let content = ContextArtifactContent::Json(json!([{ "id": 1, "text": "one" }]));
    fixture.resolve_and_dispatch(&content).await;
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let envelopes = Arc::new(Mutex::new(Vec::new()));
    let dispatcher = Arc::new(
        fixture
            .dispatcher(
                Arc::new(BlockingLoader {
                    content,
                    entered: entered.clone(),
                    release: release.clone(),
                }),
                envelopes.clone(),
            )
            .await,
    );
    let tick = {
        let dispatcher = dispatcher.clone();
        tokio::spawn(async move { dispatcher.tick_agent_commands(8).await })
    };
    tokio::time::timeout(std::time::Duration::from_secs(5), entered.notified())
        .await
        .expect("context loader is running");
    let execution = fixture
        .store
        .get_agent_execution(fixture.session_id.clone(), fixture.task_id.clone())
        .await
        .unwrap();
    let paused = fixture
        .kernel
        .pause_task(
            &fixture.owner,
            PauseUserTask {
                session_id: fixture.session_id.clone(),
                task_id: fixture.task_id.clone(),
                expected_task_revision: execution.task_revision,
                expected_goal_revision: execution.goal_revision,
                reason: "pause after context load".to_owned(),
                idempotency_key: IdempotencyKey::new(format!("pause-loader-{}", Uuid::now_v7()))
                    .unwrap(),
            },
        )
        .await
        .unwrap();
    release.notify_one();
    assert!(tick.await.unwrap().unwrap() >= 1);
    assert!(envelopes.lock().unwrap().is_empty());
    let (command_state, invocation_state): (String, String) = sqlx::query_as(
        "SELECT c.state, h.state FROM agent_commands c JOIN harness_invocations h ON h.command_id = c.id \
         WHERE c.task_id = $1 AND c.runtime_key = 'r2-f0-harness'",
    )
    .bind(fixture.task_id.as_uuid())
    .fetch_one(fixture.store.pool())
    .await
    .unwrap();
    assert_eq!(command_state, "claimed");
    assert_eq!(invocation_state, "prepared");
    fixture
        .kernel
        .resume_task(
            &fixture.owner,
            ResumeUserTask {
                session_id: fixture.session_id.clone(),
                task_id: fixture.task_id.clone(),
                expected_task_revision: paused.task_revision,
                expected_goal_revision: paused.goal_revision,
                idempotency_key: IdempotencyKey::new(format!("resume-loader-{}", Uuid::now_v7()))
                    .unwrap(),
            },
        )
        .await
        .unwrap();
    let resumed_tick = {
        let dispatcher = dispatcher.clone();
        tokio::spawn(async move { dispatcher.tick_agent_commands(8).await })
    };
    tokio::time::timeout(std::time::Duration::from_secs(5), entered.notified())
        .await
        .expect("resume retries the prepared loader attempt");
    release.notify_one();
    assert_eq!(resumed_tick.await.unwrap().unwrap(), 1);
    assert_eq!(envelopes.lock().unwrap().len(), 1);
}

pub(crate) async fn scenario_atomic_start_fence_keeps_paused_context_harness_prepared_until_resume()
{
    let _guard = CONTEXT_HARNESS_TEST_LOCK.lock().await;
    let profile = builtin_harness_profile("0123456789abcdef0123456789abcdef01234567").unwrap();
    let Some(fixture) = ContextHarnessFixture::pending(profile).await else {
        return;
    };
    let content = ContextArtifactContent::Json(json!([{ "id": 1, "text": "one" }]));
    fixture.resolve_and_dispatch(&content).await;
    let envelopes = Arc::new(Mutex::new(Vec::new()));
    let barrier = Arc::new(HarnessDispatcherTestBarrier::new(
        HarnessDispatcherTestBarrierPoint::AfterContextBundleFence,
    ));
    let dispatcher = Arc::new(
        fixture
            .dispatcher(
                Arc::new(FixedLoader {
                    content,
                    calls: Arc::new(Mutex::new(Vec::new())),
                }),
                envelopes.clone(),
            )
            .await
            .with_test_barrier(barrier.clone()),
    );
    let tick = {
        let dispatcher = dispatcher.clone();
        tokio::spawn(async move { dispatcher.tick_agent_commands(8).await })
    };
    barrier.wait_until_entered().await;
    let execution = fixture
        .store
        .get_agent_execution(fixture.session_id.clone(), fixture.task_id.clone())
        .await
        .unwrap();
    let paused = fixture
        .kernel
        .pause_task(
            &fixture.owner,
            PauseUserTask {
                session_id: fixture.session_id.clone(),
                task_id: fixture.task_id.clone(),
                expected_task_revision: execution.task_revision,
                expected_goal_revision: execution.goal_revision,
                reason: "atomic start fence".to_owned(),
                idempotency_key: IdempotencyKey::new(format!("atomic-pause-{}", Uuid::now_v7()))
                    .unwrap(),
            },
        )
        .await
        .unwrap();
    barrier.release();
    assert!(tick.await.unwrap().unwrap() >= 1);
    assert!(envelopes.lock().unwrap().is_empty());
    let (command_state, invocation_state): (String, String) = sqlx::query_as("SELECT c.state, h.state FROM agent_commands c JOIN harness_invocations h ON h.command_id=c.id WHERE c.task_id=$1 AND c.runtime_key='r2-f0-harness'").bind(fixture.task_id.as_uuid()).fetch_one(fixture.store.pool()).await.unwrap();
    assert_eq!(
        (command_state.as_str(), invocation_state.as_str()),
        ("claimed", "prepared")
    );
    fixture
        .kernel
        .resume_task(
            &fixture.owner,
            ResumeUserTask {
                session_id: fixture.session_id.clone(),
                task_id: fixture.task_id.clone(),
                expected_task_revision: paused.task_revision,
                expected_goal_revision: paused.goal_revision,
                idempotency_key: IdempotencyKey::new(format!("atomic-resume-{}", Uuid::now_v7()))
                    .unwrap(),
            },
        )
        .await
        .unwrap();
    assert_eq!(dispatcher.tick_agent_commands(8).await.unwrap(), 1);
    assert_eq!(envelopes.lock().unwrap().len(), 1);
}

#[allow(dead_code)] // Called by the isolated cumulative gate's test module.
pub(crate) async fn run_slice4_release_context_harness_scenarios() {
    scenario_resolved_context_reaches_the_real_builtin_harness_envelope().await;
    scenario_builtin_and_acp_profiles_receive_the_same_production_context_bundle().await;
    scenario_real_builtin_plugin_receives_context_bundle_through_dispatcher().await;
    scenario_real_acp_plugin_receives_context_bundle_through_dispatcher().await;
    scenario_absent_or_expired_context_content_fails_before_plugin_invocation().await;
    scenario_digest_or_schema_invalid_loader_content_never_reaches_the_plugin().await;
    scenario_fixed_input_and_pinned_output_limits_fail_before_plugin_invocation().await;
    scenario_sensitive_classification_and_pinned_output_limit_fail_before_plugin().await;
    scenario_cancelling_a_stalled_context_loader_never_invokes_the_plugin().await;
    scenario_concurrent_dispatcher_ticks_invoke_context_harness_once().await;
    scenario_context_bundle_and_harness_envelope_are_never_durable().await;
    scenario_sensitive_artifact_is_rejected_by_post_load_materialization().await;
    scenario_loader_error_detail_is_not_persisted_in_terminal_rows().await;
    scenario_pause_after_context_load_preserves_a_resumable_pre_accept_attempt().await;
    scenario_atomic_start_fence_keeps_paused_context_harness_prepared_until_resume().await;
}
