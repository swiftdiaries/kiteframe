#![cfg(feature = "test-support")]

use std::collections::BTreeMap;
use std::sync::Arc;

use kiteframe::dsl::{CompiledDefinition, Limits, compile};
use kiteframe::ingress::{
    ContextArtifactSubmission, ContextDefinition, ContextPluginUnavailable, ContextRetrySchedule,
    ContextRole, OpaqueStorageReference, ResolveContext,
};
use kiteframe::{
    AgentCommandId, AgentKernel, AgentRuntime, AgentRuntimeError, AgentSelector, CatalogTool,
    ClosedSchema, ConnectorConfiguration, ConnectorId, ConnectorLimits, ConnectorRole,
    ContextArtifactContent, ContextBundleRequest, ContextTruncation, CreateSession, EffectKind,
    GoalContract, IdempotencyKey, KernelCommand, KernelCommandPayload, PostgresStore, PrincipalId,
    RecoverySupport, RegisterConnectorConfiguration, RequestContext, RuntimeCeilings,
    RuntimeCommandKey, RuntimeDisposition, RuntimeHandle, RuntimeStart, RuntimeStateSnapshot,
    RuntimeTransition, StartAgent, SuccessCriterion, TaskOwnerAuthorizer, TaskPreferences,
    TaskTarget, ToolCatalogSnapshot, canonical_sha256,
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
    session_id: kiteframe::SessionId,
    task_id: kiteframe::UserTaskId,
    command_id: AgentCommandId,
}

impl ContextFixture {
    async fn pending() -> Option<Self> {
        let database_url = std::env::var("DATABASE_URL").ok()?;
        let store = Arc::new(PostgresStore::connect(&database_url).await.unwrap());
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
        let definition = compiled_agent(&catalog);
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
                        objective: "Keep the pull request mergeable".to_owned(),
                        success: vec![SuccessCriterion {
                            id: "reviewed".to_owned(),
                            statement: "The required review is available".to_owned(),
                            evidence: "review.thread.v1".to_owned(),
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
            store.clone(),
            Arc::new(ContextRequestRuntime),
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
        let connector = PrincipalId::new(format!("context-connector-{}", Uuid::now_v7())).unwrap();
        let connector_id =
            ConnectorId::new(format!("review-context-{}", Uuid::now_v7().simple())).unwrap();
        store
            .register_connector_configuration(
                &connector,
                &context_registration(connector_id.clone()),
            )
            .await
            .unwrap();
        Some(Self {
            store,
            owner,
            connector,
            connector_id,
            session_id: session.id,
            task_id: task.id,
            command_id,
        })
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
                expires_at: "2026-12-01T00:00:00Z".to_owned(),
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
        sqlx::query(
            "INSERT INTO agent_commands \
             (id, task_id, transition_id, ordinal, schema_version, runtime_key, command_kind, \
              payload, payload_digest) \
             VALUES ($1, $2, $3, 1, 1, 'context-2', 'request_context', $4, $5)",
        )
        .bind(command_id)
        .bind(self.task_id.as_uuid())
        .bind(original.get::<Uuid, _>("transition_id"))
        .bind(original.get::<Value, _>("payload"))
        .bind(original.get::<String, _>("payload_digest"))
        .execute(self.store.pool())
        .await
        .unwrap();
        AgentCommandId::new(command_id)
    }
}

struct ContextRequestRuntime;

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
                    evidence_type: "review.thread.v1".to_owned(),
                    subject: json!({"repository": "acme/widgets", "pullRequest": 142}),
                }),
            }],
        })
    }

    fn handle(&self, _input: RuntimeHandle<'_>) -> Result<RuntimeTransition, AgentRuntimeError> {
        unreachable!("context resolution does not advance the runtime in Ticket 6")
    }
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
    let fresh_artifact = fixture
        .store
        .resolve_context(&fixture.connector, &fresh_command)
        .await
        .unwrap();
    assert_ne!(fresh_artifact.artifact_id, first.artifact_id);
    assert_eq!(fresh_artifact.command_id, new_command_id);

    let mut changed = request.clone();
    changed.artifact.metadata = json!({"text": "changed"});
    assert!(matches!(
        fixture
            .store
            .resolve_context(&fixture.connector, &changed)
            .await,
        Err(kiteframe::StoreError::IdempotencyConflict)
    ));
    assert!(matches!(
        fixture
            .store
            .resolve_context(&fixture.owner, &request)
            .await,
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

fn context_registration(connector_id: ConnectorId) -> RegisterConnectorConfiguration {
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
                    evidence_type: "review.thread.v1".to_owned(),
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

fn compiled_agent(catalog: &ToolCatalogSnapshot) -> CompiledDefinition {
    let name = format!("context_agent_{}", Uuid::now_v7().simple());
    compile(
        &format!(
            r#"agent {name}(repository: string, pull_request: integer) -> string {{
  entry inspect(repository = repository, pull_request = pull_request)
  events ["review.thread.v1"]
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
