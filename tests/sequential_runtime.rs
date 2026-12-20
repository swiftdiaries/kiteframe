use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use kiteframe::dsl::{Limits, compile};
use kiteframe::{
    AnswerQuestion, CatalogTool, ClosedSchema, CreateSession, EffectKind, Engine, EngineConfig,
    IdempotencyKey, InProcessToolRegistry, PermissionChoice, PolicyDecision, PolicyRequest,
    PostgresStore, PrincipalId, RecoverySupport, ResolvePermission, SessionAuthorizer, StartRun,
    ToolCall, ToolCatalogSnapshot, ToolError, ToolResolver, ToolStatus, TrustedTool, bind_tool,
};
use kiteframe_ai::{ModelClient, ModelError, ModelRequest, ModelResponse};
use serde_json::{Value, json};
use sqlx::Row;
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

struct ScriptedModel(Mutex<VecDeque<Vec<Value>>>);

#[async_trait]
impl ModelClient for ScriptedModel {
    async fn respond(&self, _request: ModelRequest) -> Result<ModelResponse, ModelError> {
        Ok(ModelResponse {
            items: self
                .0
                .lock()
                .unwrap()
                .pop_front()
                .expect("scripted response"),
        })
    }
}

struct AllowAll;

#[async_trait]
impl SessionAuthorizer for AllowAll {
    async fn authorize(
        &self,
        _request: &PolicyRequest,
    ) -> Result<kiteframe::PolicyEvaluation, kiteframe::PolicyError> {
        Ok(kiteframe::PolicyEvaluation {
            decision: PolicyDecision::Allow,
            policy_revision: kiteframe::PolicyRevision::new(0),
        })
    }
}

struct RequirePermission;

#[async_trait]
impl SessionAuthorizer for RequirePermission {
    async fn authorize(
        &self,
        _request: &PolicyRequest,
    ) -> Result<kiteframe::PolicyEvaluation, kiteframe::PolicyError> {
        Ok(kiteframe::PolicyEvaluation {
            decision: PolicyDecision::NeedsPermission,
            policy_revision: kiteframe::PolicyRevision::new(0),
        })
    }
}

/// Asks for permission and stamps the session's current policy revision,
/// for tests that change the policy while requests are pending.
struct RequirePermissionAtCurrentRevision(Arc<PostgresStore>);

#[async_trait]
impl SessionAuthorizer for RequirePermissionAtCurrentRevision {
    async fn authorize(
        &self,
        request: &PolicyRequest,
    ) -> Result<kiteframe::PolicyEvaluation, kiteframe::PolicyError> {
        Ok(kiteframe::PolicyEvaluation {
            decision: PolicyDecision::NeedsPermission,
            policy_revision: self
                .0
                .policy_revision(request.session.clone())
                .await
                .map_err(|error| kiteframe::PolicyError::Cedar(error.to_string()))?,
        })
    }
}

struct DenyAll;

#[async_trait]
impl SessionAuthorizer for DenyAll {
    async fn authorize(
        &self,
        _request: &PolicyRequest,
    ) -> Result<kiteframe::PolicyEvaluation, kiteframe::PolicyError> {
        Ok(kiteframe::PolicyEvaluation {
            decision: PolicyDecision::Forbid { rule_ids: vec![] },
            policy_revision: kiteframe::PolicyRevision::new(0),
        })
    }
}

struct SearchTool {
    descriptor: CatalogTool,
}

struct FailingTool {
    descriptor: CatalogTool,
}

struct SlowTool {
    descriptor: CatalogTool,
}

struct ChangedResolver;

#[async_trait]
impl ToolResolver for ChangedResolver {
    fn bound_tool(
        &self,
        _session: kiteframe::SessionId,
        qualified_name: &str,
        _descriptor_digest: &str,
    ) -> Result<Arc<dyn kiteframe::BoundTool>, ToolError> {
        Err(ToolError::ToolContractChanged {
            qualified_name: qualified_name.to_owned(),
        })
    }

    async fn invoke(
        &self,
        _session: kiteframe::SessionId,
        _qualified_name: &str,
        _descriptor_digest: &str,
        _call: ToolCall,
    ) -> Result<Value, ToolError> {
        unreachable!("scheduler resolves before invoking")
    }
}

#[async_trait]
impl TrustedTool for SearchTool {
    fn descriptor(&self) -> &CatalogTool {
        &self.descriptor
    }
    async fn invoke(&self, _call: ToolCall) -> Result<Value, ToolError> {
        Ok(json!({"result":"found"}))
    }
    async fn status(&self, _key: &IdempotencyKey) -> Result<ToolStatus, ToolError> {
        Ok(ToolStatus::Succeeded { result: json!({}) })
    }
}

#[async_trait]
impl TrustedTool for FailingTool {
    fn descriptor(&self) -> &CatalogTool {
        &self.descriptor
    }

    async fn invoke(&self, _call: ToolCall) -> Result<Value, ToolError> {
        Err(ToolError::InvocationFailed)
    }

    async fn status(&self, _key: &IdempotencyKey) -> Result<ToolStatus, ToolError> {
        Ok(ToolStatus::Failed {
            error: json!({"code":"tool_failed"}),
        })
    }
}

#[async_trait]
impl TrustedTool for SlowTool {
    fn descriptor(&self) -> &CatalogTool {
        &self.descriptor
    }

    async fn invoke(&self, _call: ToolCall) -> Result<Value, ToolError> {
        tokio::time::sleep(std::time::Duration::from_millis(1_100)).await;
        Ok(json!({}))
    }

    async fn status(&self, _key: &IdempotencyKey) -> Result<ToolStatus, ToolError> {
        Ok(ToolStatus::Unknown)
    }
}

#[tokio::test]
async fn active_execution_tool_timeout_is_durably_outcome_unknown() {
    let Ok(database_url) = std::env::var("DATABASE_URL") else {
        return;
    };
    let store = Arc::new(PostgresStore::connect(&database_url).await.unwrap());
    let session = store
        .create_session(CreateSession {
            principal: PrincipalId::new(format!("tool-active-limit-{}", Uuid::now_v7())).unwrap(),
            working_directory: "/work".to_owned(),
            retention_until: OffsetDateTime::now_utc() + Duration::days(1),
        })
        .await
        .unwrap();
    let descriptor = CatalogTool::new(
        "docs/search",
        "docs",
        "search",
        ClosedSchema::object("input", BTreeMap::new()),
        ClosedSchema::object("output", BTreeMap::new()),
        BTreeSet::new(),
        EffectKind::ReadOnly,
        RecoverySupport::NotRequired,
    )
    .unwrap();
    let tools = Arc::new(InProcessToolRegistry::new());
    tools
        .register(bind_tool(Arc::new(SlowTool {
            descriptor: descriptor.clone(),
        })))
        .unwrap();
    let catalog = tools
        .snapshot(
            session.id.clone(),
            Uuid::now_v7(),
            &BTreeSet::from(["docs/search".to_owned()]),
            &BTreeMap::from([(
                "docs/search".to_owned(),
                descriptor.descriptor_digest().to_owned(),
            )]),
        )
        .unwrap();
    store.append_catalog_epoch(&catalog).await.unwrap();
    let name = format!("toolactivelimit{}", Uuid::now_v7().simple());
    let source = format!(
        "workflow {name}() -> string {{ limits {{ active_execution_seconds: 1 }} start t() }} task t() -> string {{ prompt \"\"\"x\"\"\" tools [search] on ok() {{ done \"ok\" }} }}"
    );
    let workflow = compile(&source, &catalog, &Limits::default()).unwrap();
    let definition = store
        .publish(session.id.clone(), &workflow, &source)
        .await
        .unwrap();
    let run = store
        .start_run(StartRun {
            session_id: session.id.clone(),
            workflow_name: definition.name,
            version: Some(definition.version),
            input: json!({}),
            idempotency_key: IdempotencyKey::new(format!("run-{}", Uuid::now_v7())).unwrap(),
        })
        .await
        .unwrap();
    let engine = Engine {
        store: store.clone(),
        model: Arc::new(ScriptedModel(Mutex::new(VecDeque::from([vec![json!(
            {
                "type":"function_call",
                "call_id":"slow-call",
                "name":"docs/search",
                "arguments":{}
            }
        )]])))),
        tools,
        authorizer: Arc::new(AllowAll),
        config: EngineConfig::default(),
    };

    assert_eq!(engine.tick_run(run.id.clone()).await.unwrap(), 1);
    let state: String = sqlx::query("SELECT state FROM runs WHERE id = $1")
        .bind(*run.id.as_uuid())
        .fetch_one(store.pool())
        .await
        .unwrap()
        .get("state");
    assert_eq!(state, "outcome_unknown");
}

#[tokio::test]
async fn permitted_model_tool_call_replays_output_then_completes() {
    let Ok(database_url) = std::env::var("DATABASE_URL") else {
        return;
    };
    let store = Arc::new(PostgresStore::connect(&database_url).await.expect("store"));
    let session = store
        .create_session(CreateSession {
            principal: PrincipalId::new(format!("runtime-{}", Uuid::now_v7())).unwrap(),
            working_directory: "/work".to_owned(),
            retention_until: OffsetDateTime::now_utc() + Duration::days(1),
        })
        .await
        .expect("session");
    let descriptor = CatalogTool::new(
        "docs/search",
        "docs",
        "search",
        ClosedSchema::object("input", BTreeMap::new()),
        ClosedSchema::object("output", BTreeMap::new()),
        BTreeSet::new(),
        EffectKind::ReadOnly,
        RecoverySupport::NotRequired,
    )
    .unwrap();
    let registry = Arc::new(InProcessToolRegistry::new());
    registry
        .register(bind_tool(Arc::new(SearchTool {
            descriptor: descriptor.clone(),
        })))
        .unwrap();
    let catalog = registry
        .snapshot(
            session.id.clone(),
            Uuid::now_v7(),
            &BTreeSet::from(["docs/search".to_owned()]),
            &BTreeMap::from([(
                "docs/search".to_owned(),
                descriptor.descriptor_digest().to_owned(),
            )]),
        )
        .unwrap();
    store.append_catalog_epoch(&catalog).await.unwrap();
    let name = format!("w{}", Uuid::now_v7().simple());
    let source = format!(
        "workflow {name}() -> string {{ start t() }} \
         task t() -> string {{ prompt \"\"\"x\"\"\" tools [search] \
         on ok(answer: string) {{ child = call finish(value: answer) done child }} }} \
         task finish(value: string) -> string {{ prompt \"\"\"finish\"\"\" tools [] \
         on ok(answer: string) {{ done answer }} }}"
    );
    let workflow = compile(&source, &catalog, &Limits::default()).unwrap();
    let definition = store
        .publish(session.id.clone(), &workflow, &source)
        .await
        .unwrap();
    let run = store
        .start_run(StartRun {
            session_id: session.id.clone(),
            workflow_name: definition.name.clone(),
            version: Some(definition.version),
            input: json!({}),
            idempotency_key: IdempotencyKey::new(format!("run-{}", Uuid::now_v7())).unwrap(),
        })
        .await
        .unwrap();
    assert_eq!(
        store
            .runnable_frames_for_run(run.id.clone(), 16)
            .await
            .unwrap()
            .into_iter()
            .find(|frame| frame.id == run.root_frame_id)
            .unwrap()
            .session_id,
        session.id
    );
    registry
        .bound_tool(
            session.id.clone(),
            "docs/search",
            descriptor.descriptor_digest(),
        )
        .unwrap();
    let model = Arc::new(ScriptedModel(Mutex::new(VecDeque::from([
        vec![
            json!({"type":"function_call","call_id":"call-1","name":"docs/search","arguments":{}}),
        ],
        vec![
            json!({"type":"function_call","call_id":"complete-1","name":"complete_task","arguments":{"outcome":"ok","fields":{"answer":"done"}}}),
        ],
        vec![
            json!({"type":"function_call","call_id":"complete-child","name":"complete_task","arguments":{"outcome":"ok","fields":{"answer":"done"}}}),
        ],
    ]))));
    let engine = Engine {
        store: store.clone(),
        model,
        tools: registry,
        authorizer: Arc::new(AllowAll),
        config: EngineConfig::default(),
    };
    assert_eq!(engine.tick_run(run.id.clone()).await.unwrap(), 1);
    assert_eq!(engine.tick_run(run.id.clone()).await.unwrap(), 1);
    assert_eq!(engine.tick_run(run.id.clone()).await.unwrap(), 1);
    let root_output: Option<Value> = sqlx::query("SELECT output FROM runs WHERE id = $1")
        .bind(*run.id.as_uuid())
        .fetch_one(store.pool())
        .await
        .unwrap()
        .get("output");
    assert_eq!(root_output, None);

    assert_eq!(engine.tick_run(run.id.clone()).await.unwrap(), 1);
    assert_eq!(engine.tick_run(run.id.clone()).await.unwrap(), 1);
    let child_state: String =
        sqlx::query("SELECT state FROM frames WHERE run_id = $1 AND parent_frame_id = $2")
            .bind(*run.id.as_uuid())
            .bind(*run.root_frame_id.as_uuid())
            .fetch_one(store.pool())
            .await
            .unwrap()
            .get("state");
    let root_output: Option<Value> = sqlx::query("SELECT output FROM runs WHERE id = $1")
        .bind(*run.id.as_uuid())
        .fetch_one(store.pool())
        .await
        .unwrap()
        .get("output");
    assert_eq!(child_state, "completed");
    assert_eq!(root_output, None);

    assert_eq!(engine.tick_run(run.id.clone()).await.unwrap(), 1);
    let row = sqlx::query("SELECT state, output FROM runs WHERE id = $1")
        .bind(*run.id.as_uuid())
        .fetch_one(store.pool())
        .await
        .unwrap();
    assert_eq!(row.get::<String, _>("state"), "completed");
    assert_eq!(row.get::<Option<Value>, _>("output"), Some(json!("done")));
}

#[tokio::test]
async fn legacy_fail_statement_durably_fails_the_run() {
    let Ok(database_url) = std::env::var("DATABASE_URL") else {
        return;
    };
    let store = Arc::new(PostgresStore::connect(&database_url).await.unwrap());
    let session = store
        .create_session(CreateSession {
            principal: PrincipalId::new(format!("legacy-fail-{}", Uuid::now_v7())).unwrap(),
            working_directory: "/work".to_owned(),
            retention_until: OffsetDateTime::now_utc() + Duration::days(1),
        })
        .await
        .unwrap();
    let catalog = ToolCatalogSnapshot::new(session.id.clone(), Uuid::now_v7(), []).unwrap();
    store.append_catalog_epoch(&catalog).await.unwrap();
    let name = format!("legacyfail{}", Uuid::now_v7().simple());
    let source = format!(
        "workflow {name}() -> string {{ start t() }} \
         task t() -> string {{ prompt \"\"\"x\"\"\" tools [] \
         on rejected() {{ fail \"legacy_failure\" \"expected\" }} }}"
    );
    let workflow = compile(&source, &catalog, &Limits::default()).unwrap();
    let definition = store
        .publish(session.id.clone(), &workflow, &source)
        .await
        .unwrap();
    let run = store
        .start_run(StartRun {
            session_id: session.id.clone(),
            workflow_name: definition.name,
            version: Some(definition.version),
            input: json!({}),
            idempotency_key: IdempotencyKey::new(format!("run-{}", Uuid::now_v7())).unwrap(),
        })
        .await
        .unwrap();
    let engine = Engine {
        store: store.clone(),
        model: Arc::new(ScriptedModel(Mutex::new(VecDeque::from([vec![json!({
            "type":"function_call",
            "call_id":"reject",
            "name":"complete_task",
            "arguments":{"outcome":"rejected","fields":{}}
        })]])))),
        tools: Arc::new(InProcessToolRegistry::new()),
        authorizer: Arc::new(AllowAll),
        config: EngineConfig::default(),
    };

    assert_eq!(engine.tick_run(run.id.clone()).await.unwrap(), 1);
    assert_eq!(engine.tick_run(run.id.clone()).await.unwrap(), 1);
    let row = sqlx::query("SELECT state, failure FROM runs WHERE id = $1")
        .bind(*run.id.as_uuid())
        .fetch_one(store.pool())
        .await
        .unwrap();
    assert_eq!(row.get::<String, _>("state"), "failed");
    assert_eq!(
        row.get::<Value, _>("failure"),
        json!({"code":"legacy_failure","message":"expected"}),
    );
}

#[tokio::test]
async fn changed_descriptor_becomes_a_durable_tool_contract_failure() {
    let Ok(database_url) = std::env::var("DATABASE_URL") else {
        return;
    };
    let store = Arc::new(PostgresStore::connect(&database_url).await.expect("store"));
    let session = store
        .create_session(CreateSession {
            principal: PrincipalId::new(format!("changed-{}", Uuid::now_v7())).unwrap(),
            working_directory: "/work".to_owned(),
            retention_until: OffsetDateTime::now_utc() + Duration::days(1),
        })
        .await
        .expect("session");
    let descriptor = CatalogTool::new(
        "docs/search",
        "docs",
        "search",
        ClosedSchema::object("input", BTreeMap::new()),
        ClosedSchema::object("output", BTreeMap::new()),
        BTreeSet::new(),
        EffectKind::ReadOnly,
        RecoverySupport::NotRequired,
    )
    .unwrap();
    let catalog =
        ToolCatalogSnapshot::new(session.id.clone(), Uuid::now_v7(), [descriptor.clone()]).unwrap();
    store.append_catalog_epoch(&catalog).await.unwrap();
    let name = format!("changed{}", Uuid::now_v7().simple());
    let source = format!(
        "workflow {name}() -> string {{ start t() }} task t() -> string {{ prompt \"\"\"x\"\"\" tools [search] on ok(answer: string) {{ done answer }} }}"
    );
    let workflow = compile(&source, &catalog, &Limits::default()).unwrap();
    let definition = store
        .publish(session.id.clone(), &workflow, &source)
        .await
        .unwrap();
    let run = store
        .start_run(StartRun {
            session_id: session.id.clone(),
            workflow_name: definition.name,
            version: Some(definition.version),
            input: json!({}),
            idempotency_key: IdempotencyKey::new(format!("run-{}", Uuid::now_v7())).unwrap(),
        })
        .await
        .unwrap();
    let engine = Engine {
        store: store.clone(),
        model: Arc::new(ScriptedModel(Mutex::new(VecDeque::from([vec![
            json!({"type":"function_call","call_id":"changed-call","name":"docs/search","arguments":{}}),
        ]])))),
        tools: Arc::new(ChangedResolver),
        authorizer: Arc::new(AllowAll),
        config: EngineConfig::default(),
    };
    engine
        .tick_run(run.id.clone())
        .await
        .expect("scheduler survives changed descriptor");
    let error: Value = sqlx::query("SELECT error FROM tool_calls WHERE frame_id = $1")
        .bind(*run.root_frame_id.as_uuid())
        .fetch_one(store.pool())
        .await
        .unwrap()
        .get("error");
    assert_eq!(error["code"], "tool_contract_changed");
}

#[tokio::test]
async fn failed_tool_invocation_becomes_a_durable_tool_failed_output() {
    let Ok(database_url) = std::env::var("DATABASE_URL") else {
        return;
    };
    let store = Arc::new(PostgresStore::connect(&database_url).await.expect("store"));
    let session = store
        .create_session(CreateSession {
            principal: PrincipalId::new(format!("tool-failure-{}", Uuid::now_v7())).unwrap(),
            working_directory: "/work".to_owned(),
            retention_until: OffsetDateTime::now_utc() + Duration::days(1),
        })
        .await
        .expect("session");
    let descriptor = CatalogTool::new(
        "docs/search",
        "docs",
        "search",
        ClosedSchema::object("input", BTreeMap::new()),
        ClosedSchema::object("output", BTreeMap::new()),
        BTreeSet::new(),
        EffectKind::ReadOnly,
        RecoverySupport::NotRequired,
    )
    .unwrap();
    let registry = Arc::new(InProcessToolRegistry::new());
    registry
        .register(bind_tool(Arc::new(FailingTool {
            descriptor: descriptor.clone(),
        })))
        .unwrap();
    let catalog = registry
        .snapshot(
            session.id.clone(),
            Uuid::now_v7(),
            &BTreeSet::from(["docs/search".to_owned()]),
            &BTreeMap::from([(
                "docs/search".to_owned(),
                descriptor.descriptor_digest().to_owned(),
            )]),
        )
        .unwrap();
    store.append_catalog_epoch(&catalog).await.unwrap();
    let name = format!("toolfailure{}", Uuid::now_v7().simple());
    let source = format!(
        "workflow {name}() -> string {{ start t() }} task t() -> string {{ prompt \"\"\"x\"\"\" tools [search] on ok(answer: string) {{ done answer }} }}"
    );
    let workflow = compile(&source, &catalog, &Limits::default()).unwrap();
    let definition = store
        .publish(session.id.clone(), &workflow, &source)
        .await
        .unwrap();
    let run = store
        .start_run(StartRun {
            session_id: session.id.clone(),
            workflow_name: definition.name,
            version: Some(definition.version),
            input: json!({}),
            idempotency_key: IdempotencyKey::new(format!("run-{}", Uuid::now_v7())).unwrap(),
        })
        .await
        .unwrap();
    let engine = Engine {
        store: store.clone(),
        model: Arc::new(ScriptedModel(Mutex::new(VecDeque::from([
            vec![
                json!({"type":"function_call","call_id":"failed-call","name":"docs/search","arguments":{}}),
            ],
            vec![
                json!({"type":"function_call","call_id":"complete-after-failure","name":"complete_task","arguments":{"outcome":"ok","fields":{"answer":"handled"}}}),
            ],
        ])))),
        tools: registry,
        authorizer: Arc::new(AllowAll),
        config: EngineConfig::default(),
    };
    engine.tick_run(run.id.clone()).await.unwrap();
    let error: Value = sqlx::query("SELECT error FROM tool_calls WHERE frame_id = $1")
        .bind(*run.root_frame_id.as_uuid())
        .fetch_one(store.pool())
        .await
        .unwrap()
        .get("error");
    assert_eq!(error["code"], "tool_failed");
    engine.tick_run(run.id.clone()).await.unwrap();
    engine.tick_run(run.id.clone()).await.unwrap();
    let state: String = sqlx::query("SELECT state FROM runs WHERE id = $1")
        .bind(*run.id.as_uuid())
        .fetch_one(store.pool())
        .await
        .unwrap()
        .get("state");
    assert_eq!(state, "completed");
}

#[tokio::test]
async fn policy_denial_is_durable_without_invoking_or_prompting() {
    let Ok(database_url) = std::env::var("DATABASE_URL") else {
        return;
    };
    let store = Arc::new(PostgresStore::connect(&database_url).await.expect("store"));
    let session = store
        .create_session(CreateSession {
            principal: PrincipalId::new(format!("denied-{}", Uuid::now_v7())).unwrap(),
            working_directory: "/work".to_owned(),
            retention_until: OffsetDateTime::now_utc() + Duration::days(1),
        })
        .await
        .unwrap();
    let descriptor = CatalogTool::new(
        "docs/search",
        "docs",
        "search",
        ClosedSchema::object("input", BTreeMap::new()),
        ClosedSchema::object("output", BTreeMap::new()),
        BTreeSet::new(),
        EffectKind::ReadOnly,
        RecoverySupport::NotRequired,
    )
    .unwrap();
    let registry = Arc::new(InProcessToolRegistry::new());
    registry
        .register(bind_tool(Arc::new(FailingTool {
            descriptor: descriptor.clone(),
        })))
        .unwrap();
    let catalog = registry
        .snapshot(
            session.id.clone(),
            Uuid::now_v7(),
            &BTreeSet::from(["docs/search".to_owned()]),
            &BTreeMap::from([(
                "docs/search".to_owned(),
                descriptor.descriptor_digest().to_owned(),
            )]),
        )
        .unwrap();
    store.append_catalog_epoch(&catalog).await.unwrap();
    let name = format!("denied{}", Uuid::now_v7().simple());
    let source = format!(
        "workflow {name}() -> string {{ start t() }} task t() -> string {{ prompt \"\"\"x\"\"\" tools [search] on ok(answer: string) {{ done answer }} }}"
    );
    let workflow = compile(&source, &catalog, &Limits::default()).unwrap();
    let definition = store
        .publish(session.id.clone(), &workflow, &source)
        .await
        .unwrap();
    let run = store
        .start_run(StartRun {
            session_id: session.id.clone(),
            workflow_name: definition.name,
            version: Some(definition.version),
            input: json!({}),
            idempotency_key: IdempotencyKey::new(format!("run-{}", Uuid::now_v7())).unwrap(),
        })
        .await
        .unwrap();
    let engine = Engine {
        store: store.clone(),
        model: Arc::new(ScriptedModel(Mutex::new(VecDeque::from([vec![
            json!({"type":"function_call","call_id":"denied-call","name":"docs/search","arguments":{}}),
        ]])))),
        tools: registry,
        authorizer: Arc::new(DenyAll),
        config: EngineConfig::default(),
    };
    engine.tick_run(run.id.clone()).await.unwrap();
    let error: Value = sqlx::query("SELECT error FROM tool_calls WHERE frame_id = $1")
        .bind(*run.root_frame_id.as_uuid())
        .fetch_one(store.pool())
        .await
        .unwrap()
        .get("error");
    assert_eq!(error["code"], "policy_denied");
    let prompts: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM permission_requests WHERE run_id = $1")
            .bind(*run.id.as_uuid())
            .fetch_one(store.pool())
            .await
            .unwrap();
    assert_eq!(prompts, 0);
}

#[tokio::test]
async fn allow_once_resolves_and_invokes_the_pending_durable_call() {
    let Ok(database_url) = std::env::var("DATABASE_URL") else {
        return;
    };
    let store = Arc::new(PostgresStore::connect(&database_url).await.expect("store"));
    let session = store
        .create_session(CreateSession {
            principal: PrincipalId::new(format!("permission-{}", Uuid::now_v7())).unwrap(),
            working_directory: "/work".to_owned(),
            retention_until: OffsetDateTime::now_utc() + Duration::days(1),
        })
        .await
        .unwrap();
    let descriptor = CatalogTool::new(
        "docs/search",
        "docs",
        "search",
        ClosedSchema::object("input", BTreeMap::new()),
        ClosedSchema::object("output", BTreeMap::new()),
        BTreeSet::new(),
        EffectKind::ReadOnly,
        RecoverySupport::NotRequired,
    )
    .unwrap();
    let registry = Arc::new(InProcessToolRegistry::new());
    registry
        .register(bind_tool(Arc::new(SearchTool {
            descriptor: descriptor.clone(),
        })))
        .unwrap();
    let catalog = registry
        .snapshot(
            session.id.clone(),
            Uuid::now_v7(),
            &BTreeSet::from(["docs/search".to_owned()]),
            &BTreeMap::from([(
                "docs/search".to_owned(),
                descriptor.descriptor_digest().to_owned(),
            )]),
        )
        .unwrap();
    store.append_catalog_epoch(&catalog).await.unwrap();
    let name = format!("p{}", Uuid::now_v7().simple());
    let source = format!(
        "workflow {name}() -> string {{ start t() }} task t() -> string {{ prompt \"\"\"x\"\"\" tools [search] on ok(answer: string) {{ done answer }} }}"
    );
    let workflow = compile(&source, &catalog, &Limits::default()).unwrap();
    let definition = store
        .publish(session.id.clone(), &workflow, &source)
        .await
        .unwrap();
    let run = store
        .start_run(StartRun {
            session_id: session.id.clone(),
            workflow_name: definition.name,
            version: Some(definition.version),
            input: json!({}),
            idempotency_key: IdempotencyKey::new(format!("run-{}", Uuid::now_v7())).unwrap(),
        })
        .await
        .unwrap();
    let engine = Engine {
        store: store.clone(),
        model: Arc::new(ScriptedModel(Mutex::new(VecDeque::from([
            vec![
                json!({"type":"function_call","call_id":"call-1","name":"docs/search","arguments":{}}),
            ],
            vec![
                json!({"type":"function_call","call_id":"complete-1","name":"complete_task","arguments":{"outcome":"ok","fields":{"answer":"done"}}}),
            ],
        ])))),
        tools: registry,
        authorizer: Arc::new(RequirePermission),
        config: EngineConfig::default(),
    };
    engine.tick_run(run.id.clone()).await.unwrap();
    let request_id: Uuid = sqlx::query("SELECT id FROM permission_requests WHERE run_id = $1")
        .bind(*run.id.as_uuid())
        .fetch_one(store.pool())
        .await
        .unwrap()
        .get("id");
    let approval_key = IdempotencyKey::new(format!("approval-{}", Uuid::now_v7())).unwrap();
    let approval = ResolvePermission {
        session_id: session.id.clone(),
        run_id: run.id.clone(),
        permission_request_id: kiteframe::PermissionRequestId::new(request_id),
        choice: PermissionChoice::AllowOnce,
        idempotency_key: approval_key.clone(),
    };
    engine.resolve_permission(approval.clone()).await.unwrap();
    engine.resolve_permission(approval).await.unwrap();
    let conflict = engine
        .resolve_permission(ResolvePermission {
            session_id: session.id.clone(),
            run_id: run.id.clone(),
            permission_request_id: kiteframe::PermissionRequestId::new(request_id),
            choice: PermissionChoice::DenyToolForSession,
            idempotency_key: approval_key,
        })
        .await
        .expect_err("same key with a conflicting permission choice must be rejected");
    assert!(matches!(
        conflict,
        kiteframe::EngineError::Store(kiteframe::StoreError::IdempotencyConflict)
    ));
    assert_eq!(
        store
            .policy_revision(session.id.clone())
            .await
            .unwrap()
            .get(),
        0
    );
    engine.tick_run(run.id.clone()).await.unwrap();
    engine.tick_run(run.id.clone()).await.unwrap();
    let state: String = sqlx::query("SELECT state FROM runs WHERE id = $1")
        .bind(*run.id.as_uuid())
        .fetch_one(store.pool())
        .await
        .unwrap()
        .get("state");
    assert_eq!(state, "completed");
}

#[tokio::test]
async fn conflicting_session_permission_choices_commit_one_matching_policy_atomically() {
    let Ok(database_url) = std::env::var("DATABASE_URL") else {
        return;
    };
    let store = Arc::new(PostgresStore::connect(&database_url).await.unwrap());
    let session = store
        .create_session(CreateSession {
            principal: PrincipalId::new(format!("permission-race-{}", Uuid::now_v7())).unwrap(),
            working_directory: "/work".to_owned(),
            retention_until: OffsetDateTime::now_utc() + Duration::days(1),
        })
        .await
        .unwrap();
    let descriptor = CatalogTool::new(
        "docs/search",
        "docs",
        "search",
        ClosedSchema::object("input", BTreeMap::new()),
        ClosedSchema::object("output", BTreeMap::new()),
        BTreeSet::new(),
        EffectKind::ReadOnly,
        RecoverySupport::NotRequired,
    )
    .unwrap();
    let registry = Arc::new(InProcessToolRegistry::new());
    registry
        .register(bind_tool(Arc::new(SearchTool {
            descriptor: descriptor.clone(),
        })))
        .unwrap();
    let catalog = registry
        .snapshot(
            session.id.clone(),
            Uuid::now_v7(),
            &BTreeSet::from(["docs/search".to_owned()]),
            &BTreeMap::from([(
                "docs/search".to_owned(),
                descriptor.descriptor_digest().to_owned(),
            )]),
        )
        .unwrap();
    store.append_catalog_epoch(&catalog).await.unwrap();
    let name = format!("pr{}", Uuid::now_v7().simple());
    let source = format!(
        "workflow {name}() -> string {{ start t() }} task t() -> string {{ prompt \"\"\"x\"\"\" tools [search] on ok(answer: string) {{ done answer }} }}"
    );
    let workflow = compile(&source, &catalog, &Limits::default()).unwrap();
    let definition = store
        .publish(session.id.clone(), &workflow, &source)
        .await
        .unwrap();
    let workflow_name = definition.name.clone();
    let run = store
        .start_run(StartRun {
            session_id: session.id.clone(),
            workflow_name: definition.name.clone(),
            version: Some(definition.version),
            input: json!({}),
            idempotency_key: IdempotencyKey::new(format!("run-{}", Uuid::now_v7())).unwrap(),
        })
        .await
        .unwrap();
    let second_run = store
        .start_run(StartRun {
            session_id: session.id.clone(),
            workflow_name: definition.name,
            version: Some(definition.version),
            input: json!({}),
            idempotency_key: IdempotencyKey::new(format!("run-{}", Uuid::now_v7())).unwrap(),
        })
        .await
        .unwrap();
    let engine = Engine {
        store: store.clone(),
        model: Arc::new(ScriptedModel(Mutex::new(VecDeque::from([
            vec![
                json!({"type":"function_call","call_id":"race-call-a","name":"docs/search","arguments":{}}),
            ],
            vec![
                json!({"type":"function_call","call_id":"race-call-b","name":"docs/search","arguments":{}}),
            ],
            vec![
                json!({"type":"function_call","call_id":"close-race-call","name":"docs/search","arguments":{}}),
            ],
        ])))),
        tools: registry,
        authorizer: Arc::new(RequirePermissionAtCurrentRevision(store.clone())),
        config: EngineConfig::default(),
    };
    let (first_tick, second_tick) = tokio::join!(
        engine.tick_run(run.id.clone()),
        engine.tick_run(second_run.id.clone())
    );
    first_tick.unwrap();
    second_tick.unwrap();
    let request_id: Uuid =
        sqlx::query_scalar("SELECT id FROM permission_requests WHERE run_id = $1")
            .bind(*run.id.as_uuid())
            .fetch_one(store.pool())
            .await
            .unwrap();
    let second_request_id: Uuid =
        sqlx::query_scalar("SELECT id FROM permission_requests WHERE run_id = $1")
            .bind(*second_run.id.as_uuid())
            .fetch_one(store.pool())
            .await
            .unwrap();
    let key = IdempotencyKey::new(format!("permission-race-{}", Uuid::now_v7())).unwrap();
    let allow = ResolvePermission {
        session_id: session.id.clone(),
        run_id: run.id.clone(),
        permission_request_id: kiteframe::PermissionRequestId::new(request_id),
        choice: PermissionChoice::AllowToolForSession,
        idempotency_key: key.clone(),
    };
    let deny = ResolvePermission {
        session_id: session.id.clone(),
        run_id: second_run.id.clone(),
        permission_request_id: kiteframe::PermissionRequestId::new(second_request_id),
        choice: PermissionChoice::DenyToolForSession,
        idempotency_key: key,
    };
    let (allow_result, deny_result) = tokio::join!(
        engine.resolve_permission(allow),
        engine.resolve_permission(deny)
    );
    let committed = allow_result.is_ok() as usize + deny_result.is_ok() as usize;
    assert!(
        committed >= 1,
        "at least one concurrent decision must commit"
    );
    for failure in [allow_result.as_ref().err(), deny_result.as_ref().err()]
        .into_iter()
        .flatten()
    {
        assert!(
            matches!(
                failure,
                kiteframe::EngineError::Store(kiteframe::StoreError::PolicyRevisionConflict)
            ),
            "unexpected losing decision result: {failure:?}"
        );
    }
    let policy = store
        .current_session_policy(session.id.clone())
        .await
        .unwrap();
    assert_eq!(
        policy.rules.len(),
        committed,
        "no committed policy rule may be overwritten"
    );
    for (result, permission_id, expected_effect) in [
        (&allow_result, request_id, kiteframe::PolicyEffect::Permit),
        (
            &deny_result,
            second_request_id,
            kiteframe::PolicyEffect::Forbid,
        ),
    ] {
        if result.is_ok() {
            assert!(
                policy
                    .rules
                    .iter()
                    .any(|rule| rule.rule_id == format!("permission-{permission_id}")
                        && rule.effect == expected_effect)
            );
        }
    }
    assert_eq!(
        store
            .policy_revision(session.id.clone())
            .await
            .unwrap()
            .get(),
        committed as u64
    );

    let close_race_run = store
        .start_run(StartRun {
            session_id: session.id.clone(),
            workflow_name,
            version: Some(definition.version),
            input: json!({}),
            idempotency_key: IdempotencyKey::new(format!("run-{}", Uuid::now_v7())).unwrap(),
        })
        .await
        .unwrap();
    engine.tick_run(close_race_run.id.clone()).await.unwrap();
    let close_race_request: Uuid =
        sqlx::query_scalar("SELECT id FROM permission_requests WHERE run_id = $1")
            .bind(*close_race_run.id.as_uuid())
            .fetch_one(store.pool())
            .await
            .unwrap();
    let resolution = engine.resolve_permission(ResolvePermission {
        session_id: session.id.clone(),
        run_id: close_race_run.id,
        permission_request_id: kiteframe::PermissionRequestId::new(close_race_request),
        choice: PermissionChoice::AllowToolForSession,
        idempotency_key: IdempotencyKey::new(format!("close-race-{}", Uuid::now_v7())).unwrap(),
    });
    let closing = store.close_session_and_cancel_work(session.id.clone(), &session.principal);
    let (resolution, closing) = tokio::time::timeout(std::time::Duration::from_secs(3), async {
        tokio::join!(resolution, closing)
    })
    .await
    .expect("session close and permission response must not deadlock");
    closing.unwrap();
    assert!(
        resolution.is_ok()
            || matches!(
                resolution,
                Err(kiteframe::EngineError::Store(
                    kiteframe::StoreError::SessionClosed | kiteframe::StoreError::RevisionConflict
                ))
            ),
        "unexpected concurrent resolution result: {resolution:?}"
    );
}

#[tokio::test]
async fn scoped_answer_resumes_a_durable_question() {
    let Ok(database_url) = std::env::var("DATABASE_URL") else {
        return;
    };
    let store = Arc::new(PostgresStore::connect(&database_url).await.expect("store"));
    let session = store
        .create_session(CreateSession {
            principal: PrincipalId::new(format!("question-{}", Uuid::now_v7())).unwrap(),
            working_directory: "/work".to_owned(),
            retention_until: OffsetDateTime::now_utc() + Duration::days(1),
        })
        .await
        .unwrap();
    let registry = Arc::new(InProcessToolRegistry::new());
    let catalog = ToolCatalogSnapshot::new(session.id.clone(), Uuid::now_v7(), []).unwrap();
    store.append_catalog_epoch(&catalog).await.unwrap();
    let name = format!("q{}", Uuid::now_v7().simple());
    let source = format!(
        "workflow {name}() -> string {{ start t() }} task t() -> string {{ prompt \"\"\"x\"\"\" tools [] on ask_one(question: string) {{ answer = ask string question done answer }} }}"
    );
    let workflow = compile(&source, &catalog, &Limits::default()).unwrap();
    let definition = store
        .publish(session.id.clone(), &workflow, &source)
        .await
        .unwrap();
    let run = store
        .start_run(StartRun {
            session_id: session.id.clone(),
            workflow_name: definition.name,
            version: Some(definition.version),
            input: json!({}),
            idempotency_key: IdempotencyKey::new(format!("run-{}", Uuid::now_v7())).unwrap(),
        })
        .await
        .unwrap();
    let engine = Engine {
        store: store.clone(),
        model: Arc::new(ScriptedModel(Mutex::new(VecDeque::from([vec![
            json!({"type":"function_call","call_id":"complete-1","name":"complete_task","arguments":{"outcome":"ask_one","fields":{"question":"Continue?"}}}),
        ]])))),
        tools: registry,
        authorizer: Arc::new(AllowAll),
        config: EngineConfig::default(),
    };
    engine.tick_run(run.id.clone()).await.unwrap();
    engine.tick_run(run.id.clone()).await.unwrap();
    let question_id: Uuid = sqlx::query("SELECT id FROM questions WHERE run_id = $1")
        .bind(*run.id.as_uuid())
        .fetch_one(store.pool())
        .await
        .unwrap()
        .get("id");
    engine
        .answer_question(AnswerQuestion {
            session_id: session.id.clone(),
            run_id: run.id.clone(),
            question_id,
            answer: json!("yes"),
            idempotency_key: IdempotencyKey::new(format!("answer-{}", Uuid::now_v7())).unwrap(),
        })
        .await
        .unwrap();
    engine.tick_run(run.id.clone()).await.unwrap();
    let state: String = sqlx::query("SELECT state FROM runs WHERE id = $1")
        .bind(*run.id.as_uuid())
        .fetch_one(store.pool())
        .await
        .unwrap()
        .get("state");
    assert_eq!(state, "completed");
}

struct RecordingTool {
    descriptor: CatalogTool,
    invocations: Arc<Mutex<Vec<kiteframe::PolicyRevision>>>,
    hangs: bool,
}

#[async_trait]
impl TrustedTool for RecordingTool {
    fn descriptor(&self) -> &CatalogTool {
        &self.descriptor
    }
    async fn invoke(&self, call: ToolCall) -> Result<Value, ToolError> {
        self.invocations.lock().unwrap().push(call.policy_revision);
        if self.hangs {
            std::future::pending::<()>().await;
        }
        Ok(json!({"result":"found"}))
    }
    async fn status(&self, _key: &IdempotencyKey) -> Result<ToolStatus, ToolError> {
        Ok(ToolStatus::NotStarted)
    }
}

async fn append_search_policy(
    store: &PostgresStore,
    session: &kiteframe::SessionId,
    catalog: &ToolCatalogSnapshot,
    expected: u64,
    effect: kiteframe::PolicyEffect,
) {
    let policy = kiteframe::SessionPolicy {
        version: 1,
        rules: vec![kiteframe::PolicyRule {
            rule_id: format!("{effect:?}-search"),
            effect,
            target: kiteframe::PolicyTarget::Tool {
                names: BTreeSet::from(["docs/search".to_owned()]),
            },
            input: BTreeMap::new(),
        }],
    };
    store
        .append_session_policy(
            session.clone(),
            kiteframe::PolicyRevision::new(expected),
            format!("policy-{}", Uuid::now_v7()),
            &policy,
            catalog,
        )
        .await
        .unwrap();
}

struct PermitLandsMidCall {
    store: Arc<PostgresStore>,
    session: kiteframe::SessionId,
    catalog: ToolCatalogSnapshot,
}

#[async_trait]
impl SessionAuthorizer for PermitLandsMidCall {
    async fn authorize(
        &self,
        request: &PolicyRequest,
    ) -> Result<kiteframe::PolicyEvaluation, kiteframe::PolicyError> {
        append_search_policy(
            &self.store,
            &self.session,
            &self.catalog,
            0,
            kiteframe::PolicyEffect::Permit,
        )
        .await;
        kiteframe::PersistedAuthorizer::new(self.store.clone())
            .authorize(request)
            .await
    }
}

struct PolicyFixture {
    store: Arc<PostgresStore>,
    session: kiteframe::SessionId,
    catalog: ToolCatalogSnapshot,
    registry: Arc<InProcessToolRegistry>,
    run: kiteframe::RunView,
    invocations: Arc<Mutex<Vec<kiteframe::PolicyRevision>>>,
}

impl PolicyFixture {
    async fn new(database_url: &str) -> Self {
        Self::with(database_url, "", false).await
    }

    /// A run whose only tool call reaches a tool that never returns when
    /// `tool_hangs`, under the workflow `limits` clause given.
    async fn with(database_url: &str, limits: &str, tool_hangs: bool) -> Self {
        Self::with_workflow(database_url, tool_hangs, |name| format!(
            "workflow {name}() -> string {{ {limits} start t() }} task t() -> string {{ prompt \"\"\"x\"\"\" tools [search] on ok(answer: string) {{ done answer }} }}"
        ))
        .await
    }

    /// A run of the workflow `source` builds from a unique workflow name,
    /// with `docs/search` in its catalog.
    async fn with_workflow(
        database_url: &str,
        tool_hangs: bool,
        source: impl FnOnce(&str) -> String,
    ) -> Self {
        let store = Arc::new(PostgresStore::connect(database_url).await.unwrap());
        let session = store
            .create_session(CreateSession {
                principal: PrincipalId::new(format!("policy-{}", Uuid::now_v7())).unwrap(),
                working_directory: "/work".to_owned(),
                retention_until: OffsetDateTime::now_utc() + Duration::days(1),
            })
            .await
            .unwrap();
        let descriptor = CatalogTool::new(
            "docs/search",
            "docs",
            "search",
            ClosedSchema::object("input", BTreeMap::new()),
            ClosedSchema::object("output", BTreeMap::new()),
            BTreeSet::new(),
            EffectKind::ReadOnly,
            RecoverySupport::NotRequired,
        )
        .unwrap();
        let invocations = Arc::new(Mutex::new(Vec::new()));
        let registry = Arc::new(InProcessToolRegistry::new());
        registry
            .register(bind_tool(Arc::new(RecordingTool {
                descriptor: descriptor.clone(),
                invocations: invocations.clone(),
                hangs: tool_hangs,
            })))
            .unwrap();
        let catalog = registry
            .snapshot(
                session.id.clone(),
                Uuid::now_v7(),
                &BTreeSet::from(["docs/search".to_owned()]),
                &BTreeMap::from([(
                    "docs/search".to_owned(),
                    descriptor.descriptor_digest().to_owned(),
                )]),
            )
            .unwrap();
        store.append_catalog_epoch(&catalog).await.unwrap();
        let name = format!("policy{}", Uuid::now_v7().simple());
        let source = source(&name);
        let workflow = compile(&source, &catalog, &Limits::default()).unwrap();
        let definition = store
            .publish(session.id.clone(), &workflow, &source)
            .await
            .unwrap();
        let run = store
            .start_run(StartRun {
                session_id: session.id.clone(),
                workflow_name: definition.name,
                version: Some(definition.version),
                input: json!({}),
                idempotency_key: IdempotencyKey::new(format!("run-{}", Uuid::now_v7())).unwrap(),
            })
            .await
            .unwrap();
        Self {
            store,
            session: session.id,
            catalog,
            registry,
            run,
            invocations,
        }
    }

    fn engine(&self, authorizer: Arc<dyn SessionAuthorizer>) -> Engine {
        Engine {
            store: self.store.clone(),
            model: Arc::new(ScriptedModel(Mutex::new(VecDeque::from([vec![
                json!({"type":"function_call","call_id":"call-1","name":"docs/search","arguments":{}}),
            ]])))),
            tools: self.registry.clone(),
            authorizer,
            config: EngineConfig::default(),
        }
    }

    async fn set_policy(&self, expected: u64, effect: kiteframe::PolicyEffect) {
        append_search_policy(&self.store, &self.session, &self.catalog, expected, effect).await;
    }

    async fn pending_permission_request(&self) -> ResolvePermission {
        let request_id: Uuid =
            sqlx::query_scalar("SELECT id FROM permission_requests WHERE run_id = $1")
                .bind(*self.run.id.as_uuid())
                .fetch_one(self.store.pool())
                .await
                .unwrap();
        ResolvePermission {
            session_id: self.session.clone(),
            run_id: self.run.id.clone(),
            permission_request_id: kiteframe::PermissionRequestId::new(request_id),
            choice: PermissionChoice::AllowOnce,
            idempotency_key: IdempotencyKey::new(format!("approve-{}", Uuid::now_v7())).unwrap(),
        }
    }

    async fn spend_active_execution_budget(&self) {
        sqlx::query("UPDATE runs SET active_execution_millis = 1000 WHERE id = $1")
            .bind(*self.run.id.as_uuid())
            .execute(self.store.pool())
            .await
            .unwrap();
    }

    async fn run_outcome(&self) -> (String, Option<Value>, i32) {
        let row =
            sqlx::query("SELECT state, failure, active_execution_count FROM runs WHERE id = $1")
                .bind(*self.run.id.as_uuid())
                .fetch_one(self.store.pool())
                .await
                .unwrap();
        (
            row.get("state"),
            row.get("failure"),
            row.get("active_execution_count"),
        )
    }

    async fn tool_call_states(&self) -> Vec<String> {
        sqlx::query_scalar("SELECT state FROM tool_calls WHERE frame_id = $1")
            .bind(*self.run.root_frame_id.as_uuid())
            .fetch_all(self.store.pool())
            .await
            .unwrap()
    }

    async fn tool_error(&self) -> Option<Value> {
        sqlx::query("SELECT error FROM tool_calls WHERE frame_id = $1")
            .bind(*self.run.root_frame_id.as_uuid())
            .fetch_one(self.store.pool())
            .await
            .unwrap()
            .get("error")
    }
}

#[tokio::test]
async fn forbid_added_while_waiting_for_approval_overrides_the_approval() {
    let Ok(database_url) = std::env::var("DATABASE_URL") else {
        return;
    };
    let fixture = PolicyFixture::new(&database_url).await;
    let engine = fixture.engine(Arc::new(kiteframe::PersistedAuthorizer::new(
        fixture.store.clone(),
    )));
    engine.tick_run(fixture.run.id.clone()).await.unwrap();
    let request_id: Uuid =
        sqlx::query_scalar("SELECT id FROM permission_requests WHERE run_id = $1")
            .bind(*fixture.run.id.as_uuid())
            .fetch_one(fixture.store.pool())
            .await
            .unwrap();
    fixture.set_policy(0, kiteframe::PolicyEffect::Forbid).await;
    engine
        .resolve_permission(ResolvePermission {
            session_id: fixture.session.clone(),
            run_id: fixture.run.id.clone(),
            permission_request_id: kiteframe::PermissionRequestId::new(request_id),
            choice: PermissionChoice::AllowOnce,
            idempotency_key: IdempotencyKey::new(format!("approve-{}", Uuid::now_v7())).unwrap(),
        })
        .await
        .unwrap();
    assert!(
        fixture.invocations.lock().unwrap().is_empty(),
        "approved tool ran despite a forbid added while it waited"
    );
    assert_eq!(fixture.tool_error().await.unwrap()["code"], "policy_denied");
}

#[tokio::test]
async fn tool_call_records_the_policy_revision_that_was_evaluated() {
    let Ok(database_url) = std::env::var("DATABASE_URL") else {
        return;
    };
    let fixture = PolicyFixture::new(&database_url).await;
    let engine = fixture.engine(Arc::new(PermitLandsMidCall {
        store: fixture.store.clone(),
        session: fixture.session.clone(),
        catalog: fixture.catalog.clone(),
    }));
    engine.tick_run(fixture.run.id.clone()).await.unwrap();
    assert_eq!(
        *fixture.invocations.lock().unwrap(),
        vec![kiteframe::PolicyRevision::new(1)],
        "the permit at revision 1 allowed the call, so the call must carry revision 1"
    );
}

struct NeedsPermissionThenFails(std::sync::atomic::AtomicBool);

#[async_trait]
impl SessionAuthorizer for NeedsPermissionThenFails {
    async fn authorize(
        &self,
        _request: &PolicyRequest,
    ) -> Result<kiteframe::PolicyEvaluation, kiteframe::PolicyError> {
        if self.0.swap(true, std::sync::atomic::Ordering::SeqCst) {
            Err(kiteframe::PolicyError::Cedar(
                "evaluation failed".to_owned(),
            ))
        } else {
            Ok(kiteframe::PolicyEvaluation {
                decision: PolicyDecision::NeedsPermission,
                policy_revision: kiteframe::PolicyRevision::new(0),
            })
        }
    }
}

#[tokio::test]
async fn approved_call_finishes_when_its_policy_recheck_fails() {
    let Ok(database_url) = std::env::var("DATABASE_URL") else {
        return;
    };
    let fixture = PolicyFixture::new(&database_url).await;
    let engine = fixture.engine(Arc::new(NeedsPermissionThenFails(Default::default())));
    engine.tick_run(fixture.run.id.clone()).await.unwrap();
    let request_id: Uuid =
        sqlx::query_scalar("SELECT id FROM permission_requests WHERE run_id = $1")
            .bind(*fixture.run.id.as_uuid())
            .fetch_one(fixture.store.pool())
            .await
            .unwrap();
    let approval = ResolvePermission {
        session_id: fixture.session.clone(),
        run_id: fixture.run.id.clone(),
        permission_request_id: kiteframe::PermissionRequestId::new(request_id),
        choice: PermissionChoice::AllowOnce,
        idempotency_key: IdempotencyKey::new(format!("approve-{}", Uuid::now_v7())).unwrap(),
    };
    engine
        .resolve_permission(approval)
        .await
        .expect("the resolution committed and the call has its outcome");
    assert!(fixture.invocations.lock().unwrap().is_empty());
    assert_eq!(
        fixture.tool_error().await.unwrap()["code"],
        "policy_evaluation_failed"
    );
}

const ONE_SECOND_ACTIVE_BUDGET: &str = "limits { active_execution_seconds: 1 }";

#[tokio::test]
async fn approved_call_whose_tool_hangs_is_cut_off_at_the_active_execution_limit() {
    let Ok(database_url) = std::env::var("DATABASE_URL") else {
        return;
    };
    let fixture = PolicyFixture::with(&database_url, ONE_SECOND_ACTIVE_BUDGET, true).await;
    let engine = fixture.engine(Arc::new(RequirePermission));
    engine.tick_run(fixture.run.id.clone()).await.unwrap();
    let approval = fixture.pending_permission_request().await;

    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        engine.resolve_permission(approval),
    )
    .await
    .expect("an approved call must not outlive the run's active-execution limit")
    .unwrap();

    assert_eq!(fixture.invocations.lock().unwrap().len(), 1);
    let (state, _, active_executions) = fixture.run_outcome().await;
    assert_eq!(
        state, "outcome_unknown",
        "a tool cut off mid-call may or may not have taken effect"
    );
    assert_eq!(active_executions, 0, "the active-execution lease leaked");
}

#[tokio::test]
async fn approved_call_does_not_run_once_the_active_execution_budget_is_spent() {
    let Ok(database_url) = std::env::var("DATABASE_URL") else {
        return;
    };
    let fixture = PolicyFixture::with(&database_url, ONE_SECOND_ACTIVE_BUDGET, false).await;
    let engine = fixture.engine(Arc::new(RequirePermission));
    engine.tick_run(fixture.run.id.clone()).await.unwrap();
    let approval = fixture.pending_permission_request().await;
    fixture.spend_active_execution_budget().await;

    engine.resolve_permission(approval).await.unwrap();

    assert!(
        fixture.invocations.lock().unwrap().is_empty(),
        "approval let a call run past the run's active-execution limit"
    );
    assert_eq!(
        fixture.tool_error().await.unwrap()["code"],
        "active_execution_limit_exceeded"
    );
    let (state, failure, _) = fixture.run_outcome().await;
    assert_eq!(state, "failed");
    assert_eq!(failure.unwrap()["code"], "active_execution_limit_exceeded");
}

#[tokio::test]
async fn recovery_retry_does_not_run_once_the_active_execution_budget_is_spent() {
    let Ok(database_url) = std::env::var("DATABASE_URL") else {
        return;
    };
    let fixture = PolicyFixture::with(&database_url, ONE_SECOND_ACTIVE_BUDGET, false).await;
    let frame = fixture.run.root_frame_id.clone();
    let attempt = fixture
        .store
        .begin_model_attempt(frame.clone(), 0, json!({}))
        .await
        .unwrap();
    fixture
        .store
        .commit_model_attempt(frame.clone(), attempt.attempt, attempt.revision, vec![])
        .await
        .unwrap();
    let intent = fixture
        .store
        .begin_tool_call(
            frame,
            attempt.revision + 1,
            "call-1".to_owned(),
            "docs/search".to_owned(),
            fixture.catalog.tools()["docs/search"]
                .descriptor_digest()
                .to_owned(),
            json!({}),
            "original-effect-key".to_owned(),
        )
        .await
        .unwrap();
    fixture.spend_active_execution_budget().await;

    fixture
        .engine(Arc::new(AllowAll))
        .retry_recovery(kiteframe::RetryRecovery {
            session_id: fixture.session.clone(),
            run_id: fixture.run.id.clone(),
            tool_call_id: intent.id,
        })
        .await
        .unwrap();

    assert!(
        fixture.invocations.lock().unwrap().is_empty(),
        "a recovery retry ran past the run's active-execution limit"
    );
    let (state, failure, _) = fixture.run_outcome().await;
    assert_eq!(state, "failed");
    assert_eq!(failure.unwrap()["code"], "active_execution_limit_exceeded");
}

struct EvaluationFails;

#[async_trait]
impl SessionAuthorizer for EvaluationFails {
    async fn authorize(
        &self,
        _request: &PolicyRequest,
    ) -> Result<kiteframe::PolicyEvaluation, kiteframe::PolicyError> {
        Err(kiteframe::PolicyError::Cedar(
            "evaluation failed".to_owned(),
        ))
    }
}

#[tokio::test]
async fn tool_call_finishes_when_its_policy_evaluation_fails() {
    let Ok(database_url) = std::env::var("DATABASE_URL") else {
        return;
    };
    let fixture = PolicyFixture::new(&database_url).await;
    let engine = fixture.engine(Arc::new(EvaluationFails));

    assert_eq!(
        engine
            .tick_run(fixture.run.id.clone())
            .await
            .expect("a durably failed call is a tick result, not a tick error"),
        1
    );

    assert!(fixture.invocations.lock().unwrap().is_empty());
    assert_eq!(fixture.tool_call_states().await, vec!["failed".to_owned()]);
    assert_eq!(
        fixture.tool_error().await.unwrap()["code"],
        "policy_evaluation_failed"
    );
}

/// Fails the first evaluation it sees and allows every later one.
struct FirstEvaluationFails(std::sync::atomic::AtomicBool);

#[async_trait]
impl SessionAuthorizer for FirstEvaluationFails {
    async fn authorize(
        &self,
        _request: &PolicyRequest,
    ) -> Result<kiteframe::PolicyEvaluation, kiteframe::PolicyError> {
        if self.0.swap(true, std::sync::atomic::Ordering::SeqCst) {
            Ok(kiteframe::PolicyEvaluation {
                decision: PolicyDecision::Allow,
                policy_revision: kiteframe::PolicyRevision::new(0),
            })
        } else {
            Err(kiteframe::PolicyError::Cedar(
                "evaluation failed".to_owned(),
            ))
        }
    }
}

#[tokio::test]
async fn policy_evaluation_failure_on_one_frame_does_not_stall_its_sibling() {
    let Ok(database_url) = std::env::var("DATABASE_URL") else {
        return;
    };
    let fixture = PolicyFixture::with_workflow(&database_url, false, |name| format!(
        "workflow {name}() -> string {{ start root() }} \
         task root() -> string {{ prompt \"\"\"x\"\"\" tools [] on split() {{ parallel {{ left = call leaf() right = call leaf() }} done \"joined\" }} }} \
         task leaf() -> string {{ prompt \"\"\"x\"\"\" tools [search] on ok(answer: string) {{ done answer }} }}"
    ))
    .await;
    let search = || {
        vec![json!({"type":"function_call","call_id":"call-1","name":"docs/search","arguments":{}})]
    };
    let engine = Engine {
        model: Arc::new(ScriptedModel(Mutex::new(VecDeque::from([
            vec![
                json!({"type":"function_call","call_id":"root","name":"complete_task","arguments":{"outcome":"split","fields":{}}}),
            ],
            search(),
            search(),
        ])))),
        ..fixture.engine(Arc::new(FirstEvaluationFails(Default::default())))
    };
    engine.tick_run(fixture.run.id.clone()).await.unwrap();
    engine.tick_run(fixture.run.id.clone()).await.unwrap();
    assert_eq!(
        engine
            .tick_run(fixture.run.id.clone())
            .await
            .expect("one frame's failed call must not fail the tick"),
        2,
        "both leaf frames take their turn in one tick"
    );

    let calls = sqlx::query(
        "SELECT t.state, t.error FROM tool_calls t JOIN frames f ON f.id = t.frame_id WHERE f.run_id = $1 ORDER BY t.state",
    )
    .bind(*fixture.run.id.as_uuid())
    .fetch_all(fixture.store.pool())
    .await
    .unwrap()
    .into_iter()
    .map(|row| {
        let error: Option<Value> = row.get("error");
        (row.get::<String, _>("state"), error.map(|error| error["code"].clone()))
    })
    .collect::<Vec<_>>();
    assert_eq!(
        calls,
        vec![
            ("completed".to_owned(), None),
            ("failed".to_owned(), Some(json!("policy_evaluation_failed"))),
        ]
    );
    assert_eq!(fixture.invocations.lock().unwrap().len(), 1);
}

struct UnreachableResolver;

#[async_trait]
impl ToolResolver for UnreachableResolver {
    fn bound_tool(
        &self,
        session: kiteframe::SessionId,
        _qualified_name: &str,
        _descriptor_digest: &str,
    ) -> Result<Arc<dyn kiteframe::BoundTool>, ToolError> {
        Err(ToolError::UnknownSession(session))
    }

    async fn invoke(
        &self,
        _session: kiteframe::SessionId,
        _qualified_name: &str,
        _descriptor_digest: &str,
        _call: ToolCall,
    ) -> Result<Value, ToolError> {
        unreachable!("scheduler resolves before invoking")
    }
}

#[tokio::test]
async fn tool_call_finishes_when_its_tool_is_unreachable() {
    let Ok(database_url) = std::env::var("DATABASE_URL") else {
        return;
    };
    let fixture = PolicyFixture::new(&database_url).await;
    let engine = Engine {
        tools: Arc::new(UnreachableResolver),
        ..fixture.engine(Arc::new(AllowAll))
    };

    assert_eq!(
        engine
            .tick_run(fixture.run.id.clone())
            .await
            .expect("a durably failed call is a tick result, not a tick error"),
        1
    );

    assert_eq!(fixture.tool_call_states().await, vec!["failed".to_owned()]);
    assert_eq!(
        fixture.tool_error().await.unwrap()["code"],
        "tool_unavailable"
    );
}

/// Asks for permission, and cancels the run when it re-checks an approval:
/// the window between the approval committing and the call starting.
struct CancelOnRecheck {
    store: Arc<PostgresStore>,
    session: kiteframe::SessionId,
    run: kiteframe::RunId,
    asked: std::sync::atomic::AtomicBool,
}

#[async_trait]
impl SessionAuthorizer for CancelOnRecheck {
    async fn authorize(
        &self,
        _request: &PolicyRequest,
    ) -> Result<kiteframe::PolicyEvaluation, kiteframe::PolicyError> {
        if self.asked.swap(true, std::sync::atomic::Ordering::SeqCst) {
            let revision = self
                .store
                .run_revision(self.session.clone(), self.run.clone())
                .await
                .unwrap();
            self.store
                .cancel_run(
                    self.run.clone(),
                    revision,
                    None,
                    format!("cancel-{}", Uuid::now_v7()),
                )
                .await
                .unwrap();
        }
        Ok(kiteframe::PolicyEvaluation {
            decision: PolicyDecision::NeedsPermission,
            policy_revision: kiteframe::PolicyRevision::new(0),
        })
    }
}

#[tokio::test]
async fn approved_call_on_a_run_cancelled_before_it_starts_is_finished_without_running() {
    approved_call_on_a_cancelled_run_never_runs(ONE_SECOND_ACTIVE_BUDGET).await;
}

#[tokio::test]
async fn approved_call_on_a_cancelled_run_without_an_active_budget_never_runs() {
    approved_call_on_a_cancelled_run_never_runs("").await;
}

/// Cancels the run while the approved call's policy is re-checked, under the
/// workflow `limits` clause given. Run liveness must not depend on a budget.
async fn approved_call_on_a_cancelled_run_never_runs(limits: &str) {
    let Ok(database_url) = std::env::var("DATABASE_URL") else {
        return;
    };
    let fixture = PolicyFixture::with(&database_url, limits, false).await;
    let engine = fixture.engine(Arc::new(CancelOnRecheck {
        store: fixture.store.clone(),
        session: fixture.session.clone(),
        run: fixture.run.id.clone(),
        asked: Default::default(),
    }));
    engine.tick_run(fixture.run.id.clone()).await.unwrap();
    let approval = fixture.pending_permission_request().await;

    engine
        .resolve_permission(approval)
        .await
        .expect("the resolution committed and the call has its outcome");

    assert!(
        fixture.invocations.lock().unwrap().is_empty(),
        "an approved call ran on a cancelled run"
    );
    assert_eq!(
        fixture.tool_call_states().await,
        vec!["failed".to_owned()],
        "the call's intent was left open on a cancelled run, where recovery never finds it"
    );
    assert_eq!(fixture.tool_error().await.unwrap()["code"], "run_ended");
    let (state, _, active_executions) = fixture.run_outcome().await;
    assert_eq!(state, "cancelled");
    assert_eq!(active_executions, 0);
}

#[tokio::test]
async fn goto_gives_the_next_task_its_full_model_turn_budget() {
    let Ok(database_url) = std::env::var("DATABASE_URL") else {
        return;
    };
    let search = |id: &str| {
        vec![json!({"type":"function_call","call_id":id,"name":"docs/search","arguments":{}})]
    };
    let complete = |id: &str, outcome: &str, fields: Value| {
        vec![
            json!({"type":"function_call","call_id":id,"name":"complete_task","arguments":{"outcome":outcome,"fields":fields}}),
        ]
    };
    // `classify` spends two of its three turns, then hands off. `summarize`
    // still has three turns of its own, and a fourth exceeds them.
    for (summarize_searches, expected_state, expected_code) in [
        (2, "completed", None),
        (3, "failed", Some("model_turn_limit_exceeded")),
    ] {
        let fixture = PolicyFixture::with_workflow(&database_url, false, |name| {
            format!(
                "workflow {name}() -> string {{ limits {{ model_turns_per_task: 3 }} start classify() }} \
                 task classify() -> string {{ prompt \"\"\"c\"\"\" tools [search] \
                 on classified(topic: string) {{ goto summarize(topic: topic) }} }} \
                 task summarize(topic: string) -> string {{ prompt \"\"\"s\"\"\" tools [search] \
                 on summarized(summary: string) {{ done summary }} }}"
            )
        })
        .await;
        let mut responses = vec![
            search("classify-search"),
            complete("classify-done", "classified", json!({"topic":"rust"})),
        ];
        responses
            .extend((0..summarize_searches).map(|index| search(&format!("summarize-{index}"))));
        responses.push(complete(
            "summarize-done",
            "summarized",
            json!({"summary":"short"}),
        ));
        let engine = Engine {
            store: fixture.store.clone(),
            model: Arc::new(ScriptedModel(Mutex::new(VecDeque::from(responses)))),
            tools: fixture.registry.clone(),
            authorizer: Arc::new(AllowAll),
            config: EngineConfig::default(),
        };

        for _ in 0..16 {
            if engine.tick_run(fixture.run.id.clone()).await.unwrap() == 0 {
                break;
            }
        }

        let (state, failure, _) = fixture.run_outcome().await;
        assert_eq!(state, expected_state, "{failure:?}");
        assert_eq!(
            failure.map(|failure| failure["code"].clone()),
            expected_code.map(|code| json!(code))
        );
    }
}
