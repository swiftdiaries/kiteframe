#![cfg(feature = "test-support")]

use std::collections::BTreeMap;
use std::sync::Arc;

use kiteframe::dsl::{CompiledDefinition, Limits, compile};
use kiteframe::ingress::{
    ContextArtifactSubmission, ContextDefinition, ContextPluginUnavailable, ContextRetrySchedule,
    ContextRole, OpaqueStorageReference, ResolveContext,
};
use kiteframe::{
    AgentCommandId, AgentKernel, AgentRuntime, AgentRuntimeError, AgentSelector, CancelUserTask,
    CatalogTool, ClaimAgentCommand, ClosedSchema, CompleteAgentCommand, ConnectorConfiguration,
    ConnectorId, ConnectorLimits, ConnectorRole, ContextArtifactContent, ContextBundleRequest,
    ContextResultDispatcher, ContextResultDispatcherTestFault,
    ContextResultDispatcherTestFaultPoint, ContextTruncation, CreateSession, EffectKind,
    GoalContract, IdempotencyKey, KernelCommand, KernelCommandPayload, KiteFrameId,
    KiteFrameSnapshot, KiteFrameState, KiteRuntimeState, PostgresStore, PrincipalId,
    RecoverySupport, RegisterConnectorConfiguration, RequestApproval, RequestContext,
    ResumeUserTask, RuntimeCeilings, RuntimeCommandKey, RuntimeDisposition, RuntimeEvent,
    RuntimeHandle, RuntimeStart, RuntimeStateSnapshot, RuntimeTransition, StartAgent,
    SuccessCriterion, TaskOwnerAuthorizer, TaskPreferences, TaskTarget, ToolCatalogSnapshot,
    canonical_sha256,
};
use serde_json::{Value, json};
use sqlx::Row;
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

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
    async fn pending() -> Option<Self> {
        let database_url = std::env::var("DATABASE_URL").ok()?;
        Some(Self::pending_on(&database_url).await)
    }

    async fn pending_on(database_url: &str) -> Self {
        let store = Arc::new(PostgresStore::connect(database_url).await.unwrap());
        let owner = PrincipalId::new(format!("context-owner-{}", Uuid::now_v7())).unwrap();
        let session = store
            .create_session(CreateSession {
                principal: owner.clone(),
                working_directory: "/context-resolution".to_owned(),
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
        let evidence_type = format!("review.thread.x{}.v1", Uuid::now_v7().simple());
        let definition = compiled_agent(&catalog, &evidence_type);
        let published = store
            .publish(session.id.clone(), &definition, &definition.source)
            .await
            .unwrap();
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
                    goal: GoalContract {
                        version: 1,
                        objective: "Keep the pull request mergeable".to_owned(),
                        success: vec![SuccessCriterion {
                            id: "reviewed".to_owned(),
                            statement: "The required review is available".to_owned(),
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
            ConnectorId::new(format!("review-context-{}", Uuid::now_v7().simple())).unwrap();
        store
            .register_connector_configuration(
                &connector,
                &context_registration(connector_id.clone(), &evidence_type),
            )
            .await
            .unwrap();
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
                        .unwrap(),
                },
            )
            .await
            .unwrap();
        let command_id = AgentCommandId::new(
            sqlx::query_scalar(
                "SELECT id FROM agent_commands WHERE task_id = $1 AND command_kind = 'request_context'",
            )
            .bind(task.id.as_uuid())
            .fetch_one(store.pool())
            .await
            .unwrap(),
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

    async fn close_session(&self) {
        self.store
            .close_session_and_cancel_work(self.session_id.clone(), &self.owner)
            .await
            .unwrap();
    }

    fn pending_context_kernel(&self) -> Arc<AgentKernel> {
        Arc::new(AgentKernel::with_test_runtime(
            self.store.clone(),
            Arc::new(ContextRequestRuntime {
                evidence_type: self.evidence_type.clone(),
            }),
            Arc::new(TaskOwnerAuthorizer::new(self.store.clone())),
        ))
    }

    /// A task that waits on one pending context command and whose runtime can
    /// consume the result, with a receipt request for that command.
    async fn resumable_context_task(
        &self,
        key: &str,
    ) -> (Arc<AgentKernel>, kiteframe::UserTaskId, ResolveContext) {
        let (kernel, task_id, approval) = self.start_approval_then_context_task().await;
        kernel
            .complete_command(
                &self.owner,
                CompleteAgentCommand {
                    session_id: self.session_id.clone(),
                    task_id: task_id.clone(),
                    command_id: approval.id.clone(),
                    expected_command_revision: approval.revision,
                    idempotency_key: IdempotencyKey::new(format!("open-{key}")).unwrap(),
                    event: RuntimeEvent::ApprovalResult {
                        event_id: format!("open-{key}"),
                        command_key: approval.key,
                        answer: json!("yes"),
                    },
                },
            )
            .await
            .unwrap();
        let command_id = AgentCommandId::new(
            sqlx::query_scalar(
                "SELECT id FROM agent_commands \
                 WHERE task_id = $1 AND runtime_key = 'r2-f0-context'",
            )
            .bind(task_id.as_uuid())
            .fetch_one(self.store.pool())
            .await
            .unwrap(),
        );
        let mut request = self.request(key);
        request.task_id = task_id.clone();
        request.command_id = command_id;
        (kernel, task_id, request)
    }

    /// Registers this fixture's Context definition again under a connector
    /// that another principal owns.
    async fn register_foreign_duplicate(&self) {
        let foreign = PrincipalId::new(format!("context-foreign-{}", Uuid::now_v7())).unwrap();
        let connector_id =
            ConnectorId::new(format!("foreign-context-{}", Uuid::now_v7().simple())).unwrap();
        self.store
            .register_connector_configuration(
                &foreign,
                &context_registration(connector_id, &self.evidence_type),
            )
            .await
            .unwrap();
    }

    /// Replaces the owner's current definition with an inapplicable one.
    async fn withdraw_own_definition(&self) {
        let mut unrelated = context_registration(
            self.connector_id.clone(),
            &format!("unrelated.x{}.v1", Uuid::now_v7().simple()),
        );
        unrelated.idempotency_key = IdempotencyKey::new("withdraw-own-definition").unwrap();
        self.store
            .register_connector_configuration(&self.connector, &unrelated)
            .await
            .unwrap();
    }

    /// Leaves the durable rows as they were when selection ignored connector
    /// ownership: the task belongs to the returned principal and its
    /// reservation is pinned to the connector `self.connector` owns.
    async fn hand_task_to_another_principal(&self) -> PrincipalId {
        let new_owner = PrincipalId::new(format!("context-victim-{}", Uuid::now_v7())).unwrap();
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

    async fn dispatch_state(&self, artifact_id: Uuid) -> String {
        sqlx::query_scalar("SELECT state FROM context_result_dispatches WHERE artifact_id = $1")
            .bind(artifact_id)
            .fetch_one(self.store.pool())
            .await
            .unwrap()
    }

    async fn receipt_row_counts(&self, command_id: &AgentCommandId) -> (i64, i64) {
        let mut counts = [0; 2];
        for (count, table) in counts
            .iter_mut()
            .zip(["context_artifacts", "context_result_dispatches"])
        {
            *count = sqlx::query_scalar(&format!(
                "SELECT COUNT(*) FROM {table} WHERE command_id = $1"
            ))
            .bind(command_id.as_uuid())
            .fetch_one(self.store.pool())
            .await
            .unwrap();
        }
        (counts[0], counts[1])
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
            idempotency_key: IdempotencyKey::new(key).unwrap(),
            artifact: ContextArtifactSubmission {
                metadata: json!({"text": "review thread summary"}),
                classification: "internal".to_owned(),
                storage_reference: OpaqueStorageReference::new("context/review-thread-142")
                    .unwrap(),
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
            idempotency_key: IdempotencyKey::new(key).unwrap(),
            retry_after_seconds,
        }
    }

    async fn another_pending_context_command(&self) -> AgentCommandId {
        let original = sqlx::query(
            "SELECT transition_id, payload, payload_digest \
             FROM agent_commands WHERE id = $1",
        )
        .bind(self.command_id.as_uuid())
        .fetch_one(self.store.pool())
        .await
        .unwrap();
        let command_id = Uuid::now_v7();
        let ordinal = sqlx::query_scalar::<_, i32>(
            "SELECT COALESCE(MAX(ordinal), -1) + 1 FROM agent_commands WHERE task_id = $1",
        )
        .bind(self.task_id.as_uuid())
        .fetch_one(self.store.pool())
        .await
        .unwrap();
        let runtime_key = format!("context-{}", Uuid::now_v7().simple());
        sqlx::query(
            "INSERT INTO agent_commands \
             (id, task_id, transition_id, ordinal, schema_version, runtime_key, command_kind, \
              payload, payload_digest) \
             VALUES ($1, $2, $3, $4, 1, $5, 'request_context', $6, $7)",
        )
        .bind(command_id)
        .bind(self.task_id.as_uuid())
        .bind(original.get::<Uuid, _>("transition_id"))
        .bind(ordinal)
        .bind(runtime_key)
        .bind(original.get::<Value, _>("payload"))
        .bind(original.get::<String, _>("payload_digest"))
        .execute(self.store.pool())
        .await
        .unwrap();
        AgentCommandId::new(command_id)
    }

    /// Creates a second, fully valid immutable reservation/artifact pair for
    /// the same task without creating its result-dispatch row. This lets the
    /// migration test exercise the composite foreign key before either of the
    /// dispatch table's single-pair uniqueness constraints can fire.
    async fn cloned_context_pair(&self) -> (AgentCommandId, Uuid, Uuid) {
        let command_id = self.another_pending_context_command().await;
        let reservation_id = Uuid::now_v7();
        let source_reservation = sqlx::query_scalar::<_, Uuid>(
            "SELECT id FROM context_command_reservations WHERE task_id = $1 AND command_id = $2",
        )
        .bind(self.task_id.as_uuid())
        .bind(self.command_id.as_uuid())
        .fetch_one(self.store.pool())
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO context_command_reservations \
             (id, task_id, command_id, connector_id, configuration_version, configuration_digest, \
              context_role_id, evidence_type, request_context_digest, context_definition_digest, \
              subject_schema_digest, artifact_schema_digest, expected_task_revision, \
              expected_command_revision) \
             SELECT $1, task_id, $2, connector_id, configuration_version, configuration_digest, \
                    context_role_id, evidence_type, request_context_digest, context_definition_digest, \
                    subject_schema_digest, artifact_schema_digest, expected_task_revision, \
                    expected_command_revision \
             FROM context_command_reservations WHERE id = $3",
        )
        .bind(reservation_id)
        .bind(command_id.as_uuid())
        .bind(source_reservation)
        .execute(self.store.pool())
        .await
        .unwrap();

        let artifact_id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO context_artifacts \
             (id, task_id, command_id, connector_id, configuration_version, context_role_id, \
              evidence_type, context_definition_digest, request_context_digest, \
              resolution_request_digest, artifact_digest, owner_principal, classification, \
              artifact_schema, artifact_schema_digest, metadata, metadata_digest, expires_at, \
              source_digest, derived_digest, complete_digest, storage_reference) \
             SELECT $1, task_id, $2, connector_id, configuration_version, context_role_id, \
                    evidence_type, context_definition_digest, request_context_digest, \
                    resolution_request_digest, artifact_digest, owner_principal, classification, \
                    artifact_schema, artifact_schema_digest, metadata, metadata_digest, expires_at, \
                    source_digest, derived_digest, complete_digest, storage_reference \
             FROM context_artifacts WHERE task_id = $3 AND command_id = $4",
        )
        .bind(artifact_id)
        .bind(command_id.as_uuid())
        .bind(self.task_id.as_uuid())
        .bind(self.command_id.as_uuid())
        .execute(self.store.pool())
        .await
        .unwrap();
        (command_id, reservation_id, artifact_id)
    }

    async fn start_additional_context_task(
        &self,
    ) -> (kiteframe::UserTaskId, Result<(), kiteframe::StoreError>) {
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
                        objective: "Keep the pull request mergeable".to_owned(),
                        success: vec![SuccessCriterion {
                            id: "reviewed".to_owned(),
                            statement: "The required review is available".to_owned(),
                            evidence: self.evidence_type.clone(),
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
        let kernel = AgentKernel::with_test_runtime(
            self.store.clone(),
            Arc::new(ContextRequestRuntime {
                evidence_type: self.evidence_type.clone(),
            }),
            Arc::new(TaskOwnerAuthorizer::new(self.store.clone())),
        );
        let started = kernel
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
                    goal: GoalContract {
                        version: 1,
                        objective: "Keep the pull request mergeable".to_owned(),
                        success: vec![SuccessCriterion {
                            id: "reviewed".to_owned(),
                            statement: "The required review is available".to_owned(),
                            evidence: self.evidence_type.clone(),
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
                        .unwrap(),
                },
            )
            .await
            .unwrap();
        let command = self
            .store
            .dispatchable_agent_commands_for_task(&task.id, 64)
            .await
            .unwrap()
            .into_iter()
            .next()
            .unwrap();
        let claimed = self
            .store
            .claim_agent_command(ClaimAgentCommand {
                session_id: self.session_id.clone(),
                task_id: task.id.clone(),
                command_id: command.id,
                expected_command_revision: command.revision,
                claimant: "context-test".to_owned(),
                idempotency_key: IdempotencyKey::new(format!("claim-{}", Uuid::now_v7())).unwrap(),
            })
            .await
            .unwrap();
        (kernel, task.id, claimed)
    }
}

/// Runs recovery over every row of a database, so it needs one of its own.
struct IsolatedDatabase {
    name: String,
    admin_url: String,
    url: String,
}

impl IsolatedDatabase {
    async fn create() -> Option<Self> {
        let mut admin = url::Url::parse(&std::env::var("DATABASE_URL").ok()?).unwrap();
        admin.set_path("/postgres");
        let name = format!("kiteframe_context_{}", Uuid::now_v7().simple());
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
struct SessionClosingRuntime {
    inner: ApprovalThenContextRuntime,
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

struct ContextRequestRuntime {
    evidence_type: String,
}

impl AgentRuntime for ContextRequestRuntime {
    fn validate_agent(&self, _definition: &CompiledDefinition) -> Result<(), AgentRuntimeError> {
        Ok(())
    }

    fn start(&self, input: RuntimeStart<'_>) -> Result<RuntimeTransition, AgentRuntimeError> {
        Ok(RuntimeTransition {
            idempotency_key: "context-start".to_owned(),
            expected_task_revision: input.execution.task_revision,
            expected_goal_revision: input.execution.goal_revision,
            snapshot: RuntimeStateSnapshot::new(
                RuntimeDisposition::Running,
                json!({"waiting": "context"}),
                &RuntimeCeilings::default(),
            )?,
            commands: vec![KernelCommand {
                schema_version: 1,
                key: RuntimeCommandKey::new("context-1")?,
                payload: KernelCommandPayload::RequestContext(RequestContext {
                    evidence_type: self.evidence_type.clone(),
                    subject: json!({"repository": "acme/widgets", "pullRequest": 142}),
                }),
            }],
        })
    }

    fn handle(&self, _input: RuntimeHandle<'_>) -> Result<RuntimeTransition, AgentRuntimeError> {
        unreachable!("context resolution does not advance the runtime in Ticket 6")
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
            idempotency_key: "approval-then-context-start".to_owned(),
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
            definition_hash: "sha256:context-test".to_owned(),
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

#[test]
fn context_artifact_migration_persists_only_immutable_metadata() {
    let migration = std::fs::read_to_string("migrations/0022_context_artifact_resolution.sql")
        .expect("context artifact migration exists");
    for required in [
        "CREATE TABLE context_artifacts",
        "context_definition_digest TEXT NOT NULL",
        "request_context_digest TEXT NOT NULL",
        "owner_principal TEXT NOT NULL",
        "artifact_schema JSONB NOT NULL",
        "metadata JSONB NOT NULL",
        "source_digest TEXT NOT NULL",
        "derived_digest TEXT NOT NULL",
        "complete_digest TEXT NOT NULL",
        "storage_reference TEXT NOT NULL",
        "UNIQUE (task_id, command_id)",
        "CREATE TABLE context_plugin_waits",
        "attempt BIGINT NOT NULL CHECK (attempt BETWEEN 1 AND 3)",
        "retry_after_seconds INTEGER NOT NULL CHECK (retry_after_seconds BETWEEN 1 AND 300)",
        "state TEXT NOT NULL CHECK (state = 'waiting_for_plugin')",
        "reject_context_artifact_mutation",
        "BEFORE UPDATE OR DELETE ON context_artifacts",
    ] {
        assert!(
            migration.contains(required),
            "missing context guard: {required}"
        );
    }
    for forbidden in ["artifact_bytes", "raw_payload", "credential", "secret"] {
        assert!(
            !migration.contains(forbidden),
            "durable context artifact migration must not retain {forbidden}"
        );
    }
}

#[test]
fn context_command_reservations_migration_pins_immutable_receipt_identity() {
    let migration = std::fs::read_to_string("migrations/0024_context_command_reservations.sql")
        .expect("context command reservation migration exists");
    for required in [
        "CREATE TABLE context_command_reservations",
        "id UUID PRIMARY KEY",
        "UNIQUE (task_id, command_id)",
        "connector_id TEXT NOT NULL",
        "configuration_version BIGINT NOT NULL",
        "context_role_id TEXT NOT NULL",
        "evidence_type TEXT NOT NULL",
        "request_context_digest TEXT NOT NULL",
        "context_definition_digest TEXT NOT NULL",
        "subject_schema_digest TEXT NOT NULL",
        "artifact_schema_digest TEXT NOT NULL",
        "expected_task_revision BIGINT NOT NULL",
        "expected_command_revision BIGINT NOT NULL",
        "FOREIGN KEY (task_id, command_id) REFERENCES agent_commands(task_id, id)",
        "reject_context_command_reservation_mutation",
        "BEFORE UPDATE OR DELETE ON context_command_reservations",
    ] {
        assert!(
            migration.contains(required),
            "missing context reservation guard: {required}"
        );
    }
    for forbidden in ["subject JSONB", "credential", "secret", "storage_reference"] {
        assert!(
            !migration.contains(forbidden),
            "context reservations must not retain {forbidden}"
        );
    }
}

#[test]
fn context_result_dispatch_migration_reserves_one_immutable_artifact_handoff() {
    let migration = std::fs::read_to_string("migrations/0026_context_result_reservations.sql")
        .expect("context result dispatch migration exists");
    for required in [
        "CREATE TABLE context_result_dispatches",
        "reservation_id UUID NOT NULL",
        "artifact_id UUID NOT NULL",
        "expected_task_revision BIGINT NOT NULL",
        "expected_command_revision BIGINT NOT NULL",
        "state TEXT NOT NULL DEFAULT 'reserved'",
        "context_result_dispatches_state_timestamps",
        "state = 'reserved' AND completed_at IS NULL AND late_at IS NULL",
        "enforce_context_result_dispatch_insert_reserved",
        "BEFORE INSERT ON context_result_dispatches",
        "UNIQUE (artifact_id)",
        "UNIQUE (task_id, command_id)",
        "FOREIGN KEY (reservation_id, task_id, command_id)",
        "REFERENCES context_command_reservations(id, task_id, command_id)",
        "FOREIGN KEY (artifact_id, task_id, command_id)",
        "REFERENCES context_artifacts(id, task_id, command_id)",
        "reject_context_result_dispatch_mutation",
        "context result dispatch state transition is invalid",
    ] {
        assert!(
            migration.contains(required),
            "missing context result guard: {required}"
        );
    }
}

#[tokio::test]
async fn context_receipt_commits_one_reserved_dispatch_and_rejects_cross_pairing() {
    let Some(first) = ContextFixture::pending().await else {
        eprintln!("SKIP context-result dispatch: DATABASE_URL is not set");
        return;
    };
    let artifact = first
        .store
        .resolve_context(&first.connector, &first.request("context-result-reserved"))
        .await
        .unwrap();
    let dispatch = sqlx::query(
        "SELECT reservation_id, artifact_id, task_id, command_id, expected_task_revision, \
                expected_command_revision, state \
         FROM context_result_dispatches WHERE artifact_id = $1",
    )
    .bind(artifact.artifact_id)
    .fetch_one(first.store.pool())
    .await
    .expect("receipt commits its reserved dispatch with the artifact");
    assert_eq!(dispatch.get::<Uuid, _>("artifact_id"), artifact.artifact_id);
    assert_eq!(dispatch.get::<String, _>("state"), "reserved");
    assert_eq!(dispatch.get::<i64, _>("expected_task_revision"), 1);
    assert_eq!(dispatch.get::<i64, _>("expected_command_revision"), 0);

    let (first_command, first_reservation, _) = first.cloned_context_pair().await;
    let (_, terminal_reservation, terminal_artifact) = first.cloned_context_pair().await;
    let malformed_terminal_id = Uuid::now_v7();
    let malformed_terminal = sqlx::query(
        "INSERT INTO context_result_dispatches \
         (id, reservation_id, artifact_id, task_id, command_id, expected_task_revision, \
          expected_command_revision, state, completed_at) \
         SELECT $1, $2, $3, task_id, command_id, expected_task_revision, \
                expected_command_revision, 'completed', CURRENT_TIMESTAMP \
         FROM context_command_reservations WHERE id = $2",
    )
    .bind(malformed_terminal_id)
    .bind(terminal_reservation)
    .bind(terminal_artifact)
    .execute(first.store.pool())
    .await
    .expect_err("a result dispatch must be born reserved with no terminal timestamp");
    assert_eq!(
        malformed_terminal
            .as_database_error()
            .unwrap()
            .code()
            .as_deref(),
        Some("55000")
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM context_result_dispatches WHERE id = $1",
        )
        .bind(malformed_terminal_id)
        .fetch_one(first.store.pool())
        .await
        .unwrap(),
        0
    );
    let Some(second) = ContextFixture::pending().await else {
        unreachable!("configured database remains available");
    };
    second
        .store
        .resolve_context(
            &second.connector,
            &second.request("context-result-second-pair"),
        )
        .await
        .unwrap();
    let (_, _, second_artifact) = second.cloned_context_pair().await;
    let attempted_dispatch = Uuid::now_v7();
    let cross_pair = sqlx::query(
        "INSERT INTO context_result_dispatches \
         (id, reservation_id, artifact_id, task_id, command_id, expected_task_revision, \
          expected_command_revision) \
         VALUES ($1, $2, $3, $4, $5, 1, 0)",
    )
    .bind(attempted_dispatch)
    .bind(first_reservation)
    .bind(second_artifact)
    .bind(first.task_id.as_uuid())
    .bind(first_command.as_uuid())
    .execute(first.store.pool())
    .await
    .expect_err("dispatch cannot combine a reservation and artifact from different commands");
    assert_eq!(
        cross_pair.as_database_error().unwrap().code().as_deref(),
        Some("23503")
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM context_result_dispatches WHERE id = $1",
        )
        .bind(attempted_dispatch)
        .fetch_one(first.store.pool())
        .await
        .unwrap(),
        0
    );

    let illegal = sqlx::query(
        "UPDATE context_result_dispatches SET state = 'reserved' WHERE artifact_id = $1",
    )
    .bind(artifact.artifact_id)
    .execute(first.store.pool())
    .await
    .expect_err("reserved dispatch cannot make a no-op or arbitrary state mutation");
    assert_eq!(
        illegal.as_database_error().unwrap().code().as_deref(),
        Some("55000")
    );
}

#[tokio::test]
async fn context_result_dispatch_advances_the_pinned_context_command_and_replays_after_completion()
{
    let Some(fixture) = ContextFixture::pending().await else {
        eprintln!("SKIP context-result kernel dispatch: DATABASE_URL is not set");
        return;
    };
    let (kernel, task_id, approval) = fixture.start_approval_then_context_task().await;
    kernel
        .complete_command(
            &fixture.owner,
            CompleteAgentCommand {
                session_id: fixture.session_id.clone(),
                task_id: task_id.clone(),
                command_id: approval.id.clone(),
                expected_command_revision: approval.revision,
                idempotency_key: IdempotencyKey::new("open-context-result-dispatch").unwrap(),
                event: RuntimeEvent::ApprovalResult {
                    event_id: "open-context-result".to_owned(),
                    command_key: approval.key,
                    answer: json!("yes"),
                },
            },
        )
        .await
        .unwrap();
    let command_id = AgentCommandId::new(
        sqlx::query_scalar(
            "SELECT id FROM agent_commands WHERE task_id = $1 AND runtime_key = 'r2-f0-context'",
        )
        .bind(task_id.as_uuid())
        .fetch_one(fixture.store.pool())
        .await
        .unwrap(),
    );
    let mut request = fixture.request("complete-context-result-dispatch");
    request.task_id = task_id.clone();
    request.command_id = command_id;
    let artifact = fixture
        .store
        .resolve_context(&fixture.connector, &request)
        .await
        .unwrap();
    let after_claim_fault = Arc::new(ContextResultDispatcherTestFault::new(
        ContextResultDispatcherTestFaultPoint::AfterClaim,
    ));
    assert!(
        ContextResultDispatcher::new(kernel.clone())
            .with_test_fault(after_claim_fault)
            .dispatch_artifact(artifact.artifact_id)
            .await
            .is_err()
    );
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT state FROM agent_commands WHERE id = $1")
            .bind(request.command_id.as_uuid())
            .fetch_one(fixture.store.pool())
            .await
            .unwrap(),
        "claimed"
    );
    assert_eq!(
        sqlx::query_scalar::<_, String>(
            "SELECT state FROM context_result_dispatches WHERE artifact_id = $1",
        )
        .bind(artifact.artifact_id)
        .fetch_one(fixture.store.pool())
        .await
        .unwrap(),
        "reserved"
    );
    let dispatcher = ContextResultDispatcher::new(kernel);
    let recovery = dispatcher.clone();
    let direct = dispatcher.clone();
    let (recovered, dispatched) = tokio::join!(
        recovery.recover_for_task(&task_id, 1),
        direct.dispatch_artifact(artifact.artifact_id),
    );
    assert!(recovered.unwrap().resumed <= 1);
    dispatched.unwrap();
    dispatcher
        .dispatch_artifact(artifact.artifact_id)
        .await
        .unwrap();

    let execution = fixture
        .store
        .get_agent_execution(fixture.session_id.clone(), task_id.clone())
        .await
        .unwrap();
    assert_eq!(execution.task_revision, 3);
    assert_eq!(
        execution.operational_status,
        kiteframe::OperationalStatus::WaitingForApproval
    );
    let state = sqlx::query_scalar::<_, String>(
        "SELECT state FROM context_result_dispatches WHERE artifact_id = $1",
    )
    .bind(artifact.artifact_id)
    .fetch_one(fixture.store.pool())
    .await
    .unwrap();
    assert_eq!(state, "completed");
}

#[tokio::test]
async fn receipt_commit_recovers_once_with_a_fresh_store_kernel_and_dispatcher() {
    let Some(fixture) = ContextFixture::pending().await else {
        eprintln!("SKIP context-result receipt recovery: DATABASE_URL is not set");
        return;
    };
    let (kernel, task_id, approval) = fixture.start_approval_then_context_task().await;
    kernel
        .complete_command(
            &fixture.owner,
            CompleteAgentCommand {
                session_id: fixture.session_id.clone(),
                task_id: task_id.clone(),
                command_id: approval.id.clone(),
                expected_command_revision: approval.revision,
                idempotency_key: IdempotencyKey::new("open-context-receipt-recovery").unwrap(),
                event: RuntimeEvent::ApprovalResult {
                    event_id: "open-context-receipt-recovery".to_owned(),
                    command_key: approval.key,
                    answer: json!("yes"),
                },
            },
        )
        .await
        .unwrap();
    let command_id = AgentCommandId::new(
        sqlx::query_scalar(
            "SELECT id FROM agent_commands WHERE task_id = $1 AND runtime_key = 'r2-f0-context'",
        )
        .bind(task_id.as_uuid())
        .fetch_one(fixture.store.pool())
        .await
        .unwrap(),
    );
    let mut request = fixture.request("receipt-commit-recovery");
    request.task_id = task_id.clone();
    request.command_id = command_id.clone();
    let artifact = fixture
        .store
        .resolve_context(&fixture.connector, &request)
        .await
        .unwrap();
    assert_eq!(
        sqlx::query_scalar::<_, String>(
            "SELECT state FROM context_result_dispatches WHERE artifact_id = $1",
        )
        .bind(artifact.artifact_id)
        .fetch_one(fixture.store.pool())
        .await
        .unwrap(),
        "reserved"
    );
    let database_url = std::env::var("DATABASE_URL").unwrap();
    let reopened_store = Arc::new(PostgresStore::connect(&database_url).await.unwrap());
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
            .recover_for_task(&task_id, 1)
            .await
            .unwrap()
            .resumed,
        1
    );
    assert_eq!(
        dispatcher
            .recover_for_task(&task_id, 1)
            .await
            .unwrap()
            .resumed,
        0
    );

    let command = sqlx::query(
        "SELECT state, revision, completion_idempotency_key FROM agent_commands WHERE id = $1",
    )
    .bind(command_id.as_uuid())
    .fetch_one(reopened_store.pool())
    .await
    .unwrap();
    assert_eq!(command.get::<String, _>("state"), "completed");
    assert_eq!(command.get::<i64, _>("revision"), 2);
    assert_eq!(
        command.get::<Option<String>, _>("completion_idempotency_key"),
        Some(format!("context-result:{}", artifact.artifact_id))
    );
    let execution = reopened_store
        .get_agent_execution(fixture.session_id.clone(), task_id)
        .await
        .unwrap();
    assert_eq!(execution.task_revision, 3);
    assert_eq!(
        execution.operational_status,
        kiteframe::OperationalStatus::WaitingForApproval
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM context_artifacts WHERE id = $1",)
            .bind(artifact.artifact_id)
            .fetch_one(reopened_store.pool())
            .await
            .unwrap(),
        1,
        "recovery consumes the receipt and never replays the connector"
    );
}

#[tokio::test]
async fn cancelled_context_result_is_audited_late_without_advancing_the_task() {
    let Some(fixture) = ContextFixture::pending().await else {
        eprintln!("SKIP context-result late audit: DATABASE_URL is not set");
        return;
    };
    let artifact = fixture
        .store
        .resolve_context(&fixture.connector, &fixture.request("late-context-result"))
        .await
        .unwrap();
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
                idempotency_key: IdempotencyKey::new("cancel-late-context-result").unwrap(),
            },
        )
        .await
        .unwrap();
    ContextResultDispatcher::new(kernel)
        .dispatch_artifact(artifact.artifact_id)
        .await
        .unwrap();
    let state = sqlx::query_scalar::<_, String>(
        "SELECT state FROM context_result_dispatches WHERE artifact_id = $1",
    )
    .bind(artifact.artifact_id)
    .fetch_one(fixture.store.pool())
    .await
    .unwrap();
    assert_eq!(state, "late");
    let execution = fixture
        .store
        .get_agent_execution(fixture.session_id.clone(), fixture.task_id.clone())
        .await
        .unwrap();
    assert_eq!(execution.task_revision, cancelled.task_revision);
    assert_eq!(execution.lifecycle, kiteframe::TaskLifecycle::Cancelled);
}

#[tokio::test]
async fn receipt_for_a_closed_session_is_refused_before_anything_is_inserted() {
    let Some(fixture) = ContextFixture::pending().await else {
        eprintln!("SKIP context receipt after close: DATABASE_URL is not set");
        return;
    };
    fixture.close_session().await;

    let refused = fixture
        .store
        .resolve_context(
            &fixture.connector,
            &fixture.request("receipt-after-session-close"),
        )
        .await;

    assert!(
        matches!(refused, Err(kiteframe::StoreError::SessionClosed)),
        "unexpected receipt outcome: {refused:?}"
    );
    assert_eq!(
        fixture.receipt_row_counts(&fixture.command_id).await,
        (0, 0)
    );
}

#[tokio::test]
async fn exact_receipt_replay_survives_session_close() {
    let Some(fixture) = ContextFixture::pending().await else {
        eprintln!("SKIP context receipt replay after close: DATABASE_URL is not set");
        return;
    };
    let request = fixture.request("receipt-replayed-after-session-close");
    let stored = fixture
        .store
        .resolve_context(&fixture.connector, &request)
        .await
        .unwrap();
    fixture.close_session().await;

    assert_eq!(
        fixture
            .store
            .resolve_context(&fixture.connector, &request)
            .await
            .unwrap(),
        stored
    );
    let mut changed = request;
    changed.artifact.metadata = json!({"text": "changed"});
    assert!(matches!(
        fixture
            .store
            .resolve_context(&fixture.connector, &changed)
            .await,
        Err(kiteframe::StoreError::IdempotencyConflict)
    ));
}

#[tokio::test]
async fn session_closed_after_the_receipt_ends_the_dispatch_late_with_one_audit() {
    let Some(fixture) = ContextFixture::pending().await else {
        eprintln!("SKIP context close before dispatch: DATABASE_URL is not set");
        return;
    };
    let artifact = fixture
        .store
        .resolve_context(
            &fixture.connector,
            &fixture.request("receipt-before-session-close"),
        )
        .await
        .unwrap();
    fixture.close_session().await;
    let closed = fixture
        .store
        .get_agent_execution(fixture.session_id.clone(), fixture.task_id.clone())
        .await
        .unwrap();

    let dispatcher = ContextResultDispatcher::new(fixture.pending_context_kernel());
    dispatcher
        .dispatch_artifact(artifact.artifact_id)
        .await
        .unwrap();

    assert_eq!(fixture.dispatch_state(artifact.artifact_id).await, "late");
    let command = sqlx::query(
        "SELECT state, revision, completion_idempotency_key FROM agent_commands WHERE id = $1",
    )
    .bind(fixture.command_id.as_uuid())
    .fetch_one(fixture.store.pool())
    .await
    .unwrap();
    assert_eq!(command.get::<String, _>("state"), "cancelled");
    assert_eq!(
        command.get::<Option<String>, _>("completion_idempotency_key"),
        Some(format!("context-result:{}", artifact.artifact_id))
    );
    let execution = fixture
        .store
        .get_agent_execution(fixture.session_id.clone(), fixture.task_id.clone())
        .await
        .unwrap();
    assert_eq!(execution.task_revision, closed.task_revision);
    assert_eq!(execution.lifecycle, kiteframe::TaskLifecycle::Cancelled);

    dispatcher
        .dispatch_artifact(artifact.artifact_id)
        .await
        .unwrap();
    assert_eq!(fixture.dispatch_state(artifact.artifact_id).await, "late");
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT revision FROM agent_commands WHERE id = $1")
            .bind(fixture.command_id.as_uuid())
            .fetch_one(fixture.store.pool())
            .await
            .unwrap(),
        command.get::<i64, _>("revision"),
        "a repeated dispatch records no second audit"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_closed_after_the_claim_ends_the_dispatch_late() {
    let Some(fixture) = ContextFixture::pending().await else {
        eprintln!("SKIP context close before completion: DATABASE_URL is not set");
        return;
    };
    let (_, task_id, request) = fixture
        .resumable_context_task("claim-then-session-close")
        .await;
    let artifact = fixture
        .store
        .resolve_context(&fixture.connector, &request)
        .await
        .unwrap();
    let kernel = Arc::new(AgentKernel::with_test_runtime(
        fixture.store.clone(),
        Arc::new(SessionClosingRuntime {
            inner: ApprovalThenContextRuntime {
                evidence_type: fixture.evidence_type.clone(),
            },
            store: fixture.store.clone(),
            session_id: fixture.session_id.clone(),
            owner: fixture.owner.clone(),
        }),
        Arc::new(TaskOwnerAuthorizer::new(fixture.store.clone())),
    ));

    ContextResultDispatcher::new(kernel)
        .dispatch_artifact(artifact.artifact_id)
        .await
        .unwrap();

    assert_eq!(fixture.dispatch_state(artifact.artifact_id).await, "late");
    let command =
        sqlx::query("SELECT state, completion_idempotency_key FROM agent_commands WHERE id = $1")
            .bind(request.command_id.as_uuid())
            .fetch_one(fixture.store.pool())
            .await
            .unwrap();
    assert_eq!(command.get::<String, _>("state"), "cancelled");
    assert_eq!(
        command.get::<Option<String>, _>("completion_idempotency_key"),
        Some(format!("context-result:{}", artifact.artifact_id))
    );
    assert_eq!(
        fixture
            .store
            .get_agent_execution(fixture.session_id.clone(), task_id)
            .await
            .unwrap()
            .lifecycle,
        kiteframe::TaskLifecycle::Cancelled
    );
}

#[tokio::test]
async fn a_crash_after_the_late_audit_still_marks_the_dispatch_late() {
    let Some(fixture) = ContextFixture::pending().await else {
        eprintln!("SKIP context crash after late audit: DATABASE_URL is not set");
        return;
    };
    let artifact = fixture
        .store
        .resolve_context(&fixture.connector, &fixture.request("crash-after-audit"))
        .await
        .unwrap();
    let kernel = fixture.pending_context_kernel();
    kernel
        .cancel_task(
            &fixture.owner,
            CancelUserTask {
                session_id: fixture.session_id.clone(),
                task_id: fixture.task_id.clone(),
                expected_task_revision: 1,
                expected_goal_revision: 0,
                reason: None,
                idempotency_key: IdempotencyKey::new("cancel-before-audit-crash").unwrap(),
            },
        )
        .await
        .unwrap();
    fixture
        .store
        .audit_late_agent_command_completion(
            &fixture.owner,
            &context_completion(
                &fixture,
                &fixture.request("unused"),
                artifact.artifact_id,
                0,
            )
            .await,
        )
        .await
        .unwrap();
    assert_eq!(
        fixture.dispatch_state(artifact.artifact_id).await,
        "reserved"
    );

    ContextResultDispatcher::new(kernel)
        .dispatch_artifact(artifact.artifact_id)
        .await
        .unwrap();

    assert_eq!(fixture.dispatch_state(artifact.artifact_id).await, "late");
}

#[tokio::test]
async fn a_result_accepted_before_session_close_stays_completed() {
    let Some(fixture) = ContextFixture::pending().await else {
        eprintln!("SKIP context completion before close: DATABASE_URL is not set");
        return;
    };
    let (kernel, task_id, request) = fixture
        .resumable_context_task("completed-then-session-close")
        .await;
    let artifact = fixture
        .store
        .resolve_context(&fixture.connector, &request)
        .await
        .unwrap();
    ContextResultDispatcher::new(kernel.clone())
        .with_test_fault(Arc::new(ContextResultDispatcherTestFault::new(
            ContextResultDispatcherTestFaultPoint::AfterClaim,
        )))
        .dispatch_artifact(artifact.artifact_id)
        .await
        .expect_err("the injected fault stops after the claim");
    kernel
        .complete_command(
            &fixture.owner,
            context_completion(&fixture, &request, artifact.artifact_id, 1).await,
        )
        .await
        .unwrap();
    fixture.close_session().await;

    assert_eq!(
        ContextResultDispatcher::new(kernel)
            .recover_for_task(&task_id, 1)
            .await
            .unwrap()
            .resumed,
        1
    );

    assert_eq!(
        fixture.dispatch_state(artifact.artifact_id).await,
        "completed"
    );
}

/// The completion the dispatcher derives from one stored artifact.
async fn context_completion(
    fixture: &ContextFixture,
    request: &ResolveContext,
    artifact_id: Uuid,
    expected_command_revision: u64,
) -> CompleteAgentCommand {
    let command_key =
        sqlx::query_scalar::<_, String>("SELECT runtime_key FROM agent_commands WHERE id = $1")
            .bind(request.command_id.as_uuid())
            .fetch_one(fixture.store.pool())
            .await
            .unwrap();
    CompleteAgentCommand {
        session_id: request.session_id.clone(),
        task_id: request.task_id.clone(),
        command_id: request.command_id.clone(),
        expected_command_revision,
        idempotency_key: IdempotencyKey::new(format!("context-result:{artifact_id}")).unwrap(),
        event: RuntimeEvent::ContextResolved {
            event_id: format!("context-resolved:{artifact_id}"),
            command_key: RuntimeCommandKey::new(command_key).unwrap(),
            evidence_ids: Vec::new(),
        },
    }
}

#[tokio::test]
async fn startup_recovery_passes_bad_rows_and_reaches_later_good_rows() {
    let Some(database) = IsolatedDatabase::create().await else {
        eprintln!("SKIP context recovery paging: DATABASE_URL is not set");
        return;
    };
    let mut unreadable = Vec::new();
    for key in ["first-unreadable-row", "second-unreadable-row"] {
        let fixture = ContextFixture::pending_on(&database.url).await;
        let artifact = fixture
            .store
            .resolve_context(&fixture.connector, &fixture.request(key))
            .await
            .unwrap();
        sqlx::query("UPDATE agent_commands SET payload_digest = 'corrupt' WHERE id = $1")
            .bind(fixture.command_id.as_uuid())
            .execute(fixture.store.pool())
            .await
            .unwrap();
        unreadable.push((fixture, artifact.artifact_id));
    }
    let stuck = ContextFixture::pending_on(&database.url).await;
    let stuck_artifact = stuck
        .store
        .resolve_context(&stuck.connector, &stuck.request("closed-session-row"))
        .await
        .unwrap();
    stuck.close_session().await;
    let good = ContextFixture::pending_on(&database.url).await;
    let (kernel, good_task, request) = good.resumable_context_task("good-row").await;
    let good_artifact = good
        .store
        .resolve_context(&good.connector, &request)
        .await
        .unwrap();

    let dispatcher = ContextResultDispatcher::new(kernel);
    for pass in 0..2 {
        tokio::time::timeout(std::time::Duration::from_secs(30), dispatcher.recover(1))
            .await
            .expect("recovery terminates while rows keep failing")
            .unwrap_or_else(|error| panic!("pass {pass} aborted: {error}"));
        assert_eq!(
            good.dispatch_state(good_artifact.artifact_id).await,
            "completed"
        );
        assert_eq!(
            stuck.dispatch_state(stuck_artifact.artifact_id).await,
            "late"
        );
        for (fixture, artifact_id) in &unreadable {
            assert_eq!(fixture.dispatch_state(*artifact_id).await, "reserved");
        }
    }
    assert_eq!(
        good.store
            .get_agent_execution(good.session_id.clone(), good_task)
            .await
            .unwrap()
            .task_revision,
        3
    );
    database.drop().await;
}

#[tokio::test]
async fn startup_recovery_reports_a_database_failure_instead_of_skipping_the_row() {
    let Some(database) = IsolatedDatabase::create().await else {
        eprintln!("SKIP context recovery database failure: DATABASE_URL is not set");
        return;
    };
    let fixture = ContextFixture::pending_on(&database.url).await;
    let artifact = fixture
        .store
        .resolve_context(
            &fixture.connector,
            &fixture.request("row-behind-database-failure"),
        )
        .await
        .unwrap();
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
    let recovering = Arc::new(PostgresStore::connect(&database.url).await.unwrap());
    let kernel = Arc::new(AgentKernel::with_test_runtime(
        recovering.clone(),
        Arc::new(ContextRequestRuntime {
            evidence_type: fixture.evidence_type.clone(),
        }),
        Arc::new(TaskOwnerAuthorizer::new(recovering)),
    ));

    let recovered = ContextResultDispatcher::new(kernel).recover(1).await;

    assert!(
        matches!(recovered, Err(kiteframe::StoreError::Database(_))),
        "unexpected recovery outcome: {recovered:?}"
    );
    blocker.rollback().await.unwrap();
    assert_eq!(
        fixture.dispatch_state(artifact.artifact_id).await,
        "reserved"
    );
    database.drop().await;
}

#[tokio::test]
async fn server_starts_on_a_database_with_a_receipt_stuck_behind_a_closed_session() {
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

    let Some(database) = IsolatedDatabase::create().await else {
        eprintln!("SKIP server start on a stuck receipt: DATABASE_URL is not set");
        return;
    };
    let fixture = ContextFixture::pending_on(&database.url).await;
    let artifact = fixture
        .store
        .resolve_context(
            &fixture.connector,
            &fixture.request("server-start-stuck-receipt"),
        )
        .await
        .unwrap();
    fixture.close_session().await;

    let mut server = tokio::process::Command::new(env!("CARGO_BIN_EXE_kiteframe-harness"))
        .env("KITEFRAME_DATABASE_URL", &database.url)
        .env("KITEFRAME_PRINCIPAL", fixture.owner.as_str())
        .env("KITEFRAME_RESPONSES_BASE_URL", "http://127.0.0.1:9/v1")
        .env("KITEFRAME_RESPONSES_API_KEY", "startup-recovery-test")
        .env("KITEFRAME_RESPONSES_MODEL", "test-model")
        .env_remove("KITEFRAME_MODEL_CONFIG")
        .env("RUST_LOG", "warn")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut stdin = server.stdin.take().unwrap();
    let mut stdout = BufReader::new(server.stdout.take().unwrap()).lines();
    // A server that failed recovery has exited, and its closed stdin refuses this write.
    let _ = stdin
        .write_all(
            b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":1,\"clientCapabilities\":{},\"clientInfo\":{\"name\":\"startup\",\"version\":\"1\"}}}\n",
        )
        .await;
    let response = tokio::time::timeout(std::time::Duration::from_secs(30), stdout.next_line())
        .await
        .expect("the server answers or exits")
        .unwrap()
        .expect("the server survives startup recovery");
    assert!(
        response.contains("\"result\""),
        "unexpected response: {response}"
    );
    assert_eq!(fixture.dispatch_state(artifact.artifact_id).await, "late");
    drop(stdin);
    tokio::time::timeout(std::time::Duration::from_secs(10), server.wait())
        .await
        .expect("the server exits when its client leaves")
        .unwrap();
    database.drop().await;
}

#[tokio::test]
async fn request_context_start_pins_one_immutable_context_reservation() {
    let Some(fixture) = ContextFixture::pending().await else {
        eprintln!("SKIP context reservation start: DATABASE_URL is not set");
        return;
    };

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
        .unwrap()
    );
    let mutation = sqlx::query(
        "UPDATE context_command_reservations SET evidence_type = 'changed.v1' WHERE id = $1",
    )
    .bind(reservation.get::<Uuid, _>("id"))
    .execute(fixture.store.pool())
    .await
    .expect_err("context reservations are immutable");
    assert_eq!(
        mutation.as_database_error().unwrap().code().as_deref(),
        Some("55000")
    );
}

#[tokio::test]
async fn context_receipts_use_the_creation_time_reservation_after_configuration_drift() {
    let Some(fixture) = ContextFixture::pending().await else {
        eprintln!("SKIP context reservation receipt: DATABASE_URL is not set");
        return;
    };
    let mut reregistered =
        context_registration(fixture.connector_id.clone(), &fixture.evidence_type);
    reregistered.idempotency_key = IdempotencyKey::new("register-context-role-v2").unwrap();
    assert_eq!(
        fixture
            .store
            .register_connector_configuration(&fixture.connector, &reregistered)
            .await
            .unwrap()
            .version,
        2
    );

    let mut drifted_resolution = fixture.request("context-reservation-drift-resolution");
    drifted_resolution.configuration_version = 2;
    assert!(matches!(
        fixture
            .store
            .resolve_context(&fixture.connector, &drifted_resolution)
            .await,
        Err(kiteframe::StoreError::AgentTransitionInvalid(message))
            if message == "context receipt does not match the pinned reservation"
    ));
    let mut drifted_unavailable = fixture.unavailable("context-reservation-drift-unavailable", 30);
    drifted_unavailable.configuration_version = 2;
    assert!(matches!(
        fixture
            .store
            .record_context_plugin_unavailable(&fixture.connector, &drifted_unavailable)
            .await,
        Err(kiteframe::StoreError::AgentTransitionInvalid(message))
            if message == "context receipt does not match the pinned reservation"
    ));

    let exact = fixture.request("context-reservation-exact");
    let first = fixture
        .store
        .resolve_context(&fixture.connector, &exact)
        .await
        .unwrap();
    assert_eq!(
        fixture
            .store
            .resolve_context(&fixture.connector, &exact)
            .await
            .unwrap(),
        first
    );
}

#[tokio::test]
async fn zero_or_ambiguous_current_context_definitions_roll_back_request_context_creation() {
    let Some(zero_fixture) = ContextFixture::pending().await else {
        eprintln!("SKIP context reservation selection: DATABASE_URL is not set");
        return;
    };
    let mut no_longer_applicable = context_registration(
        zero_fixture.connector_id.clone(),
        &format!("unrelated.x{}.v1", Uuid::now_v7().simple()),
    );
    no_longer_applicable.idempotency_key =
        IdempotencyKey::new("register-context-role-no-match").unwrap();
    assert_eq!(
        zero_fixture
            .store
            .register_connector_configuration(&zero_fixture.connector, &no_longer_applicable)
            .await
            .unwrap()
            .version,
        2
    );
    let (zero_task, zero_start) = zero_fixture.start_additional_context_task().await;
    assert!(matches!(
        zero_start,
        Err(kiteframe::StoreError::AgentTransitionInvalid(message))
            if message == "RequestContext must resolve to exactly one current applicable Context definition"
    ));
    assert_no_context_command_or_reservation(&zero_fixture, &zero_task).await;

    let Some(ambiguous_fixture) = ContextFixture::pending().await else {
        unreachable!("configured database remains available");
    };
    let second_connector =
        ConnectorId::new(format!("review-context-{}", Uuid::now_v7().simple())).unwrap();
    ambiguous_fixture
        .store
        .register_connector_configuration(
            &ambiguous_fixture.owner,
            &context_registration(second_connector, &ambiguous_fixture.evidence_type),
        )
        .await
        .unwrap();
    let (ambiguous_task, ambiguous_start) = ambiguous_fixture.start_additional_context_task().await;
    assert!(matches!(
        ambiguous_start,
        Err(kiteframe::StoreError::AgentTransitionInvalid(message))
            if message == "RequestContext must resolve to exactly one current applicable Context definition"
    ));
    assert_no_context_command_or_reservation(&ambiguous_fixture, &ambiguous_task).await;
}

#[tokio::test]
async fn a_foreign_context_connector_is_as_good_as_absent() {
    let Some(fixture) = ContextFixture::pending().await else {
        eprintln!("SKIP foreign context selection: DATABASE_URL is not set");
        return;
    };
    fixture.withdraw_own_definition().await;
    let (_, absent) = fixture.start_additional_context_task().await;
    let absent = absent.expect_err("no connector defines the requested evidence");
    fixture.register_foreign_duplicate().await;

    let (task_id, foreign) = fixture.start_additional_context_task().await;

    let foreign = foreign.expect_err("a foreign connector is never selected");
    assert_eq!(format!("{foreign:?}"), format!("{absent:?}"));
    assert_no_context_command_or_reservation(&fixture, &task_id).await;
}

#[tokio::test]
async fn a_foreign_duplicate_context_definition_leaves_the_owner_selection_unambiguous() {
    let Some(fixture) = ContextFixture::pending().await else {
        eprintln!("SKIP foreign context duplicate: DATABASE_URL is not set");
        return;
    };
    fixture.register_foreign_duplicate().await;

    let (task_id, started) = fixture.start_additional_context_task().await;

    started.unwrap();
    assert_eq!(
        sqlx::query_scalar::<_, String>(
            "SELECT connector_id FROM context_command_reservations WHERE task_id = $1",
        )
        .bind(task_id.as_uuid())
        .fetch_one(fixture.store.pool())
        .await
        .unwrap(),
        fixture.connector_id.as_str()
    );
}

#[tokio::test]
async fn a_reservation_pinned_to_a_foreign_connector_is_refused_like_an_absent_one() {
    let Some(fixture) = ContextFixture::pending().await else {
        eprintln!("SKIP foreign context receipt: DATABASE_URL is not set");
        return;
    };
    let task_owner = fixture.hand_task_to_another_principal().await;

    for principal in [&fixture.connector, &task_owner] {
        let refused = fixture
            .store
            .resolve_context(principal, &fixture.request("foreign-pinned-receipt"))
            .await;
        assert!(
            matches!(
                &refused,
                Err(kiteframe::StoreError::AgentTransitionInvalid(message))
                    if message == "context command reservation is absent"
            ),
            "unexpected receipt outcome: {refused:?}"
        );
        let refused = fixture
            .store
            .record_context_plugin_unavailable(
                principal,
                &fixture.unavailable("foreign-pinned-unavailable", 30),
            )
            .await;
        assert!(
            matches!(
                &refused,
                Err(kiteframe::StoreError::AgentTransitionInvalid(message))
                    if message == "context command reservation is absent"
            ),
            "unexpected unavailable outcome: {refused:?}"
        );
    }
    assert_eq!(
        fixture.receipt_row_counts(&fixture.command_id).await,
        (0, 0)
    );
}

#[tokio::test]
async fn an_artifact_from_a_foreign_connector_is_not_audited_on_a_cancelled_command() {
    let Some(fixture) = ContextFixture::pending().await else {
        eprintln!("SKIP foreign context late audit: DATABASE_URL is not set");
        return;
    };
    let artifact = fixture
        .store
        .resolve_context(&fixture.connector, &fixture.request("foreign-late-context"))
        .await
        .unwrap();
    let kernel = Arc::new(AgentKernel::with_test_runtime(
        fixture.store.clone(),
        Arc::new(ContextRequestRuntime {
            evidence_type: fixture.evidence_type.clone(),
        }),
        Arc::new(TaskOwnerAuthorizer::new(fixture.store.clone())),
    ));
    kernel
        .cancel_task(
            &fixture.owner,
            CancelUserTask {
                session_id: fixture.session_id.clone(),
                task_id: fixture.task_id.clone(),
                expected_task_revision: 1,
                expected_goal_revision: 0,
                reason: Some("operator cancellation wins".to_owned()),
                idempotency_key: IdempotencyKey::new("cancel-foreign-context").unwrap(),
            },
        )
        .await
        .unwrap();
    fixture.hand_task_to_another_principal().await;

    ContextResultDispatcher::new(kernel)
        .dispatch_artifact(artifact.artifact_id)
        .await
        .unwrap();

    assert_eq!(fixture.dispatch_state(artifact.artifact_id).await, "late");
    assert_eq!(
        sqlx::query_scalar::<_, Option<String>>(
            "SELECT completion_idempotency_key FROM agent_commands WHERE id = $1",
        )
        .bind(fixture.command_id.as_uuid())
        .fetch_one(fixture.store.pool())
        .await
        .unwrap(),
        None
    );
}

#[tokio::test]
async fn an_artifact_from_a_foreign_connector_ends_late_without_advancing_the_task() {
    let Some(fixture) = ContextFixture::pending().await else {
        eprintln!("SKIP foreign context result: DATABASE_URL is not set");
        return;
    };
    let (kernel, task_id, mut request) = fixture.resumable_context_task("foreign-artifact").await;
    request.artifact.complete_digest = canonical_sha256(&request.artifact.metadata).unwrap();
    let artifact = fixture
        .store
        .resolve_context(&fixture.connector, &request)
        .await
        .unwrap();
    let task_owner = fixture.hand_task_to_another_principal().await;

    ContextResultDispatcher::new(kernel)
        .recover_for_task(&task_id, 1)
        .await
        .unwrap();

    assert_eq!(fixture.dispatch_state(artifact.artifact_id).await, "late");
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT state FROM agent_commands WHERE id = $1")
            .bind(request.command_id.as_uuid())
            .fetch_one(fixture.store.pool())
            .await
            .unwrap(),
        "pending"
    );
    assert_eq!(
        fixture
            .store
            .get_agent_execution(fixture.session_id.clone(), task_id.clone())
            .await
            .unwrap()
            .task_revision,
        2
    );
    let materialized = fixture
        .store
        .materialize_context_bundle(
            &task_owner,
            ContextBundleRequest {
                task_id,
                artifact_id: artifact.artifact_id,
                content: ContextArtifactContent::Json(request.artifact.metadata.clone()),
                max_input_bytes: 16_384,
                truncation: ContextTruncation::CompleteEvidence,
            },
        )
        .await;
    assert!(
        matches!(
            &materialized,
            Err(kiteframe::StoreError::AgentTransitionInvalid(message))
                if message == "context artifact is not available"
        ),
        "unexpected bundle outcome: {materialized:?}"
    );
}

#[tokio::test]
async fn completion_created_request_context_is_reserved_in_its_transition() {
    let Some(fixture) = ContextFixture::pending().await else {
        eprintln!("SKIP context reservation completion: DATABASE_URL is not set");
        return;
    };
    let (kernel, task_id, approval) = fixture.start_approval_then_context_task().await;
    kernel
        .complete_command(
            &fixture.owner,
            CompleteAgentCommand {
                session_id: fixture.session_id.clone(),
                task_id: task_id.clone(),
                command_id: approval.id.clone(),
                expected_command_revision: approval.revision,
                idempotency_key: IdempotencyKey::new("complete-approval-then-context").unwrap(),
                event: RuntimeEvent::ApprovalResult {
                    event_id: "approval-result".to_owned(),
                    command_key: approval.key,
                    answer: json!("yes"),
                },
            },
        )
        .await
        .unwrap();
    let row = sqlx::query(
        "SELECT reservations.expected_task_revision, reservations.expected_command_revision \
         FROM context_command_reservations AS reservations \
         JOIN agent_commands AS commands \
           ON commands.task_id = reservations.task_id AND commands.id = reservations.command_id \
         WHERE reservations.task_id = $1 AND commands.runtime_key = 'r2-f0-context'",
    )
    .bind(task_id.as_uuid())
    .fetch_one(fixture.store.pool())
    .await
    .expect("completion-created RequestContext has a reservation");
    assert_eq!(row.get::<i64, _>("expected_task_revision"), 2);
    assert_eq!(row.get::<i64, _>("expected_command_revision"), 0);
}

#[tokio::test]
async fn blocked_resume_created_request_context_is_reserved_in_its_transition() {
    let Some(fixture) = ContextFixture::pending().await else {
        eprintln!("SKIP context reservation blocked resume: DATABASE_URL is not set");
        return;
    };
    let (kernel, task_id, approval) = fixture.start_approval_then_context_task().await;
    let blocker_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO goal_blockers \
         (id, task_id, blocked_when_index, reason_code, explanation, evidence_ids, \
          unlock_conditions, goal_revision) \
         VALUES ($1, $2, 0, 'context_wait', 'fixture setup', '[]'::jsonb, '[]'::jsonb, 1)",
    )
    .bind(blocker_id)
    .bind(task_id.as_uuid())
    .execute(fixture.store.pool())
    .await
    .unwrap();
    sqlx::query(
        "UPDATE goal_states SET phase = 'blocked', revision = 1, current_blocker_id = $1 \
         WHERE task_id = $2",
    )
    .bind(blocker_id)
    .bind(task_id.as_uuid())
    .execute(fixture.store.pool())
    .await
    .unwrap();
    sqlx::query("UPDATE agent_commands SET state = 'cancelled' WHERE id = $1")
        .bind(approval.id.as_uuid())
        .execute(fixture.store.pool())
        .await
        .unwrap();
    let blocked_snapshot = context_runtime_snapshot(
        RuntimeDisposition::Blocked,
        KiteFrameState::Returned {
            result: json!({"blocked": true}),
        },
    )
    .unwrap();
    let blocked_bytes = blocked_snapshot
        .canonical_bytes(&RuntimeCeilings::default())
        .unwrap();
    sqlx::query(
        "UPDATE agent_runtime_snapshots SET disposition = 'blocked', payload = $1, \
                ceiling_bytes = $2, canonical_bytes = $3, snapshot_digest = $4 \
         WHERE task_id = $5",
    )
    .bind(&blocked_snapshot.payload)
    .bind(i32::try_from(blocked_snapshot.ceiling_bytes).unwrap())
    .bind(i32::try_from(blocked_bytes.len()).unwrap())
    .bind(&blocked_snapshot.snapshot_digest)
    .bind(task_id.as_uuid())
    .execute(fixture.store.pool())
    .await
    .unwrap();
    sqlx::query("UPDATE user_tasks SET operational_status = 'blocked' WHERE id = $1")
        .bind(task_id.as_uuid())
        .execute(fixture.store.pool())
        .await
        .unwrap();

    kernel
        .resume_task(
            &fixture.owner,
            ResumeUserTask {
                session_id: fixture.session_id.clone(),
                task_id: task_id.clone(),
                expected_task_revision: 1,
                expected_goal_revision: 1,
                idempotency_key: IdempotencyKey::new("resume-context-reservation").unwrap(),
            },
        )
        .await
        .unwrap();
    let row = sqlx::query(
        "SELECT reservations.expected_task_revision, reservations.expected_command_revision \
         FROM context_command_reservations AS reservations \
         JOIN agent_commands AS commands \
           ON commands.task_id = reservations.task_id AND commands.id = reservations.command_id \
         WHERE reservations.task_id = $1 AND commands.runtime_key = 'r2-f0-context'",
    )
    .bind(task_id.as_uuid())
    .fetch_one(fixture.store.pool())
    .await
    .expect("blocked-resume RequestContext has a reservation");
    assert_eq!(row.get::<i64, _>("expected_task_revision"), 2);
    assert_eq!(row.get::<i64, _>("expected_command_revision"), 0);
}

async fn assert_no_context_command_or_reservation(
    fixture: &ContextFixture,
    task_id: &kiteframe::UserTaskId,
) {
    let command_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM agent_commands WHERE task_id = $1 AND command_kind = 'request_context'",
    )
    .bind(task_id.as_uuid())
    .fetch_one(fixture.store.pool())
    .await
    .unwrap();
    let reservation_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM context_command_reservations WHERE task_id = $1")
            .bind(task_id.as_uuid())
            .fetch_one(fixture.store.pool())
            .await
            .unwrap();
    assert_eq!(command_count, 0);
    assert_eq!(reservation_count, 0);
}

#[tokio::test]
async fn authenticated_context_resolution_is_idempotent_immutable_and_metadata_only() {
    let Some(fixture) = ContextFixture::pending().await else {
        eprintln!("SKIP context_resolution: DATABASE_URL is not set");
        return;
    };
    let request = fixture.request("context-receipt");
    let first = fixture
        .store
        .resolve_context(&fixture.connector, &request)
        .await
        .unwrap();
    let replay = fixture
        .store
        .resolve_context(&fixture.connector, &request)
        .await
        .unwrap();
    assert_eq!(replay, first);

    let new_command_id = fixture.another_pending_context_command().await;
    let mut fresh_command = request.clone();
    fresh_command.command_id = new_command_id.clone();
    fresh_command.idempotency_key = IdempotencyKey::new("context-receipt-new-command").unwrap();
    assert!(matches!(
        fixture
            .store
            .resolve_context(&fixture.connector, &fresh_command)
            .await,
        Err(kiteframe::StoreError::AgentTransitionInvalid(message))
            if message == "context command reservation is absent"
    ));

    let mut changed = request.clone();
    changed.artifact.metadata = json!({"text": "changed"});
    assert!(matches!(
        fixture
            .store
            .resolve_context(&fixture.connector, &changed)
            .await,
        Err(kiteframe::StoreError::IdempotencyConflict)
    ));
    let outsider = PrincipalId::new(format!("context-outsider-{}", Uuid::now_v7())).unwrap();
    assert!(matches!(
        fixture.store.resolve_context(&outsider, &request).await,
        Err(kiteframe::StoreError::PrincipalMismatch)
    ));

    let row = sqlx::query(
        "SELECT owner_principal, classification, artifact_schema, metadata, storage_reference, \
                source_digest, derived_digest, complete_digest \
         FROM context_artifacts WHERE id = $1",
    )
    .bind(first.artifact_id)
    .fetch_one(fixture.store.pool())
    .await
    .unwrap();
    assert_eq!(
        row.get::<String, _>("owner_principal"),
        fixture.owner.as_str()
    );
    assert_eq!(row.get::<String, _>("classification"), "internal");
    assert_eq!(row.get::<Value, _>("metadata"), request.artifact.metadata);
    assert_eq!(
        row.get::<String, _>("storage_reference"),
        request.artifact.storage_reference.as_str()
    );
    assert_eq!(row.get::<String, _>("source_digest"), digest('a'));
    assert_eq!(row.get::<String, _>("derived_digest"), digest('b'));
    assert_eq!(row.get::<String, _>("complete_digest"), digest('c'));
    assert_eq!(
        row.get::<Value, _>("artifact_schema"),
        ClosedSchema::object(
            "review.thread.v1 artifact",
            BTreeMap::from([("text".to_owned(), ClosedSchema::string())]),
        )
        .normalized_json()
    );
    let update =
        sqlx::query("UPDATE context_artifacts SET classification = 'public' WHERE id = $1")
            .bind(first.artifact_id)
            .execute(fixture.store.pool())
            .await
            .expect_err("immutable artifact records reject direct mutation");
    assert_eq!(
        update.as_database_error().unwrap().code().as_deref(),
        Some("55000")
    );
}

#[tokio::test]
async fn context_receipt_rejects_a_foreign_session_without_persisting_artifact_or_dispatch() {
    let Some(fixture) = ContextFixture::pending().await else {
        eprintln!("SKIP context_resolution: DATABASE_URL is not set");
        return;
    };
    let mut request = fixture.request("context-receipt-foreign-session");
    request.session_id = kiteframe::SessionId::new(Uuid::now_v7());

    assert!(matches!(
        fixture
            .store
            .resolve_context(&fixture.connector, &request)
            .await,
        Err(kiteframe::StoreError::RevisionConflict)
    ));

    let artifact_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM context_artifacts WHERE task_id = $1 AND command_id = $2",
    )
    .bind(fixture.task_id.as_uuid())
    .bind(fixture.command_id.as_uuid())
    .fetch_one(fixture.store.pool())
    .await
    .unwrap();
    let dispatch_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM context_result_dispatches WHERE task_id = $1 AND command_id = $2",
    )
    .bind(fixture.task_id.as_uuid())
    .bind(fixture.command_id.as_uuid())
    .fetch_one(fixture.store.pool())
    .await
    .unwrap();
    assert_eq!(artifact_count, 0);
    assert_eq!(dispatch_count, 0);
}

#[tokio::test]
async fn restart_replays_one_immutable_context_artifact_without_a_second_delivery() {
    let Some(fixture) = ContextFixture::pending().await else {
        eprintln!("SKIP context_resolution restart replay: DATABASE_URL is not set");
        return;
    };
    let request = fixture.request("context-restart-receipt");
    let first = fixture
        .store
        .resolve_context(&fixture.connector, &request)
        .await
        .unwrap();

    let database_url = std::env::var("DATABASE_URL").unwrap();
    let restarted_store = PostgresStore::connect(&database_url).await.unwrap();
    let replay = restarted_store
        .resolve_context(&fixture.connector, &request)
        .await
        .unwrap();

    assert_eq!(replay, first, "restart must replay the original receipt");
    let artifact_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM context_artifacts WHERE task_id = $1 AND command_id = $2",
    )
    .bind(fixture.task_id.as_uuid())
    .bind(fixture.command_id.as_uuid())
    .fetch_one(restarted_store.pool())
    .await
    .unwrap();
    assert_eq!(
        artifact_count, 1,
        "restart must not create another artifact"
    );
}

#[tokio::test]
async fn temporary_context_plugin_unavailability_is_bounded_without_task_failure_or_blockage() {
    let Some(fixture) = ContextFixture::pending().await else {
        eprintln!("SKIP context_resolution: DATABASE_URL is not set");
        return;
    };
    let first_request = fixture.unavailable("plugin-unavailable-1", 15);
    let first = fixture
        .store
        .record_context_plugin_unavailable(&fixture.connector, &first_request)
        .await
        .unwrap();
    assert_eq!(first.attempt, 1);
    assert_eq!(
        first.retry_after_seconds,
        ContextRetrySchedule::for_command(&fixture.command_id, 1)
            .unwrap()
            .retry_after_seconds
    );
    assert_eq!(
        fixture
            .store
            .record_context_plugin_unavailable(&fixture.connector, &first_request)
            .await
            .unwrap(),
        first
    );
    for (attempt, retry_after_seconds) in [(2, 30), (3, 60)] {
        let receipt = fixture
            .store
            .record_context_plugin_unavailable(
                &fixture.connector,
                &fixture.unavailable(
                    &format!("plugin-unavailable-{attempt}"),
                    retry_after_seconds,
                ),
            )
            .await
            .unwrap();
        assert_eq!(receipt.attempt, attempt);
        assert_eq!(
            receipt.retry_after_seconds,
            ContextRetrySchedule::for_command(&fixture.command_id, attempt)
                .unwrap()
                .retry_after_seconds
        );
    }
    assert!(matches!(
        fixture
            .store
            .record_context_plugin_unavailable(
                &fixture.connector,
                &fixture.unavailable("plugin-unavailable-4", 120),
            )
            .await,
        Err(kiteframe::StoreError::AgentTransitionInvalid(message))
            if message == "context plugin retry limit is exhausted"
    ));
    let state = sqlx::query(
        "SELECT t.operational_status, c.state \
         FROM user_tasks t JOIN agent_commands c ON c.task_id = t.id \
         WHERE t.id = $1 AND c.id = $2",
    )
    .bind(fixture.task_id.as_uuid())
    .bind(fixture.command_id.as_uuid())
    .fetch_one(fixture.store.pool())
    .await
    .unwrap();
    assert_eq!(
        state.get::<String, _>("operational_status"),
        "waiting_for_context"
    );
    assert_eq!(state.get::<String, _>("state"), "pending");
}

#[tokio::test]
async fn context_bundle_is_owner_authorized_expiry_checked_and_capability_free() {
    let Some(fixture) = ContextFixture::pending().await else {
        eprintln!("SKIP context_bundle: DATABASE_URL is not set");
        return;
    };
    let mut resolution = fixture.request("bundle-materialization");
    resolution.artifact.complete_digest = canonical_sha256(&resolution.artifact.metadata).unwrap();
    let artifact = fixture
        .store
        .resolve_context(&fixture.connector, &resolution)
        .await
        .unwrap();
    let request = ContextBundleRequest {
        task_id: fixture.task_id.clone(),
        artifact_id: artifact.artifact_id,
        content: ContextArtifactContent::Json(resolution.artifact.metadata.clone()),
        max_input_bytes: 16_384,
        truncation: ContextTruncation::CompleteEvidence,
    };
    let bundle = fixture
        .store
        .materialize_context_bundle(&fixture.owner, request.clone())
        .await
        .unwrap();
    let wire = serde_json::to_value(bundle).unwrap();
    assert_eq!(
        wire["artifacts"][0]["content"],
        resolution.artifact.metadata
    );
    for forbidden in ["connectorId", "storageReference", "credential", "secret"] {
        assert!(
            wire.get(forbidden).is_none(),
            "bundle must not expose {forbidden}"
        );
    }
    let outsider = PrincipalId::new(format!("bundle-outsider-{}", Uuid::now_v7())).unwrap();
    assert!(matches!(
        fixture
            .store
            .materialize_context_bundle(&outsider, request)
            .await,
        Err(kiteframe::StoreError::PrincipalMismatch)
    ));

    let Some(expired_fixture) = ContextFixture::pending().await else {
        unreachable!("a configured database remains available for this test");
    };
    let mut expired_resolution = expired_fixture.request("expired-bundle-materialization");
    expired_resolution.artifact.expires_at = "2020-01-01T00:00:00Z".to_owned();
    expired_resolution.artifact.complete_digest =
        canonical_sha256(&expired_resolution.artifact.metadata).unwrap();
    let expired = expired_fixture
        .store
        .resolve_context(&expired_fixture.connector, &expired_resolution)
        .await
        .unwrap();
    assert!(matches!(
        expired_fixture
            .store
            .materialize_context_bundle(
                &expired_fixture.owner,
                ContextBundleRequest {
                    task_id: expired_fixture.task_id.clone(),
                    artifact_id: expired.artifact_id,
                    content: ContextArtifactContent::Json(
                        expired_resolution.artifact.metadata.clone()
                    ),
                    max_input_bytes: 16_384,
                    truncation: ContextTruncation::CompleteEvidence,
                },
            )
            .await,
        Err(kiteframe::StoreError::AgentTransitionInvalid(message))
            if message == "context_artifact_expired"
    ));
}

fn context_registration(
    connector_id: ConnectorId,
    evidence_type: &str,
) -> RegisterConnectorConfiguration {
    RegisterConnectorConfiguration {
        connector_id,
        idempotency_key: IdempotencyKey::new("register-context-role").unwrap(),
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
    let name = format!("context_agent_{}", Uuid::now_v7().simple());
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
