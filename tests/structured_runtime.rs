use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use kiteframe::dsl::{Limits, compile};
use kiteframe::{
    AnswerQuestion, CreateSession, Engine, EngineConfig, IdempotencyKey, InProcessToolRegistry,
    PolicyDecision, PolicyRequest, PostgresStore, PrincipalId, SessionAuthorizer, StartRun,
    ToolCatalogSnapshot,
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

struct RecordingModel {
    responses: Mutex<VecDeque<Vec<Value>>>,
    requests: Mutex<Vec<ModelRequest>>,
}

struct FailingModel(Mutex<Option<ModelError>>);

#[async_trait]
impl ModelClient for FailingModel {
    async fn respond(&self, _request: ModelRequest) -> Result<ModelResponse, ModelError> {
        Err(self.0.lock().unwrap().take().expect("one model call"))
    }
}

struct SlowModel;

#[async_trait]
impl ModelClient for SlowModel {
    async fn respond(&self, _request: ModelRequest) -> Result<ModelResponse, ModelError> {
        tokio::time::sleep(std::time::Duration::from_millis(1_100)).await;
        Ok(ModelResponse { items: vec![] })
    }
}

#[async_trait]
impl ModelClient for RecordingModel {
    async fn respond(&self, request: ModelRequest) -> Result<ModelResponse, ModelError> {
        self.requests.lock().unwrap().push(request);
        Ok(ModelResponse {
            items: self
                .responses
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

#[tokio::test]
async fn response_item_ceiling_durably_fails_the_run() {
    let Ok(database_url) = std::env::var("DATABASE_URL") else {
        return;
    };
    let store = Arc::new(PostgresStore::connect(&database_url).await.unwrap());
    let session = store
        .create_session(CreateSession {
            principal: PrincipalId::new(format!("response-limit-{}", Uuid::now_v7())).unwrap(),
            working_directory: "/work".to_owned(),
            retention_until: OffsetDateTime::now_utc() + Duration::days(1),
        })
        .await
        .unwrap();
    let catalog = ToolCatalogSnapshot::new(session.id.clone(), Uuid::now_v7(), []).unwrap();
    store.append_catalog_epoch(&catalog).await.unwrap();
    let name = format!("responselimit{}", Uuid::now_v7().simple());
    let source = format!(
        "workflow {name}() -> string {{ limits {{ response_item_bytes: 1 }} start t() }} task t() -> string {{ prompt \"\"\"x\"\"\" tools [] on ok() {{ done \"ok\" }} }}"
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
            json!({"unexpected":"oversized"}),
        ]])))),
        tools: Arc::new(InProcessToolRegistry::new()),
        authorizer: Arc::new(AllowAll),
        config: EngineConfig::default(),
    };

    assert_eq!(engine.tick_run(run.id.clone()).await.unwrap(), 1);
    let row = sqlx::query("SELECT state, failure FROM runs WHERE id = $1")
        .bind(*run.id.as_uuid())
        .fetch_one(store.pool())
        .await
        .unwrap();
    assert_eq!(row.get::<String, _>("state"), "failed");
    assert_eq!(
        row.get::<Value, _>("failure")["code"],
        "response_item_limit_exceeded"
    );
}

#[tokio::test]
async fn active_execution_ceiling_times_out_model_io_and_releases_its_lease() {
    let Ok(database_url) = std::env::var("DATABASE_URL") else {
        return;
    };
    let store = Arc::new(PostgresStore::connect(&database_url).await.unwrap());
    let session = store
        .create_session(CreateSession {
            principal: PrincipalId::new(format!("active-limit-{}", Uuid::now_v7())).unwrap(),
            working_directory: "/work".to_owned(),
            retention_until: OffsetDateTime::now_utc() + Duration::days(1),
        })
        .await
        .unwrap();
    let catalog = ToolCatalogSnapshot::new(session.id.clone(), Uuid::now_v7(), []).unwrap();
    store.append_catalog_epoch(&catalog).await.unwrap();
    let name = format!("activelimit{}", Uuid::now_v7().simple());
    let source = format!(
        "workflow {name}() -> string {{ limits {{ active_execution_seconds: 1 }} start t() }} task t() -> string {{ prompt \"\"\"x\"\"\" tools [] on ok() {{ done \"ok\" }} }}"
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
        model: Arc::new(SlowModel),
        tools: Arc::new(InProcessToolRegistry::new()),
        authorizer: Arc::new(AllowAll),
        config: EngineConfig::default(),
    };

    assert_eq!(engine.tick_run(run.id.clone()).await.unwrap(), 1);
    let row = sqlx::query("SELECT state, failure, active_execution_count, active_execution_started_at FROM runs WHERE id = $1")
        .bind(*run.id.as_uuid())
        .fetch_one(store.pool())
        .await
        .unwrap();
    assert_eq!(row.get::<String, _>("state"), "failed");
    assert_eq!(
        row.get::<Value, _>("failure")["code"],
        "active_execution_limit_exceeded"
    );
    assert_eq!(row.get::<i32, _>("active_execution_count"), 0);
    assert!(
        row.get::<Option<time::OffsetDateTime>, _>("active_execution_started_at")
            .is_none()
    );
}

#[tokio::test]
async fn parallel_children_complete_before_the_parent_resumes() {
    let Ok(database_url) = std::env::var("DATABASE_URL") else {
        return;
    };
    let store = Arc::new(PostgresStore::connect(&database_url).await.unwrap());
    let session = store
        .create_session(CreateSession {
            principal: PrincipalId::new(format!("parallel-{}", Uuid::now_v7())).unwrap(),
            working_directory: "/work".to_owned(),
            retention_until: OffsetDateTime::now_utc() + Duration::days(1),
        })
        .await
        .unwrap();
    let catalog = ToolCatalogSnapshot::new(session.id.clone(), Uuid::now_v7(), []).unwrap();
    store.append_catalog_epoch(&catalog).await.unwrap();
    let name = format!("parallel{}", Uuid::now_v7().simple());
    let source = format!(
        "workflow {name}() -> string {{ start root() }} \
         task root() -> string {{ prompt \"\"\"x\"\"\" tools [] on split() {{ parallel {{ left = call leaf(value: \"left\") right = call leaf(value: \"right\") }} done \"joined\" }} }} \
         task leaf(value: string) -> string {{ prompt \"\"\"x\"\"\" tools [] on ok() {{ done value }} }}"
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
    let model = Arc::new(RecordingModel {
        responses: Mutex::new(VecDeque::from([
            vec![
                json!({"type":"function_call","call_id":"root","name":"complete_task","arguments":{"outcome":"split","fields":{}}}),
            ],
            vec![
                json!({"type":"function_call","call_id":"left","name":"complete_task","arguments":{"outcome":"ok","fields":{}}}),
            ],
            vec![
                json!({"type":"function_call","call_id":"right","name":"complete_task","arguments":{"outcome":"ok","fields":{}}}),
            ],
        ])),
        requests: Mutex::new(Vec::new()),
    });
    let engine = Engine {
        store: store.clone(),
        model: model.clone(),
        tools: Arc::new(InProcessToolRegistry::new()),
        authorizer: Arc::new(AllowAll),
        config: EngineConfig::default(),
    };
    for _ in 0..6 {
        engine.tick_run(run.id.clone()).await.unwrap();
    }
    let output: Option<Value> = sqlx::query("SELECT output FROM runs WHERE id = $1")
        .bind(*run.id.as_uuid())
        .fetch_one(store.pool())
        .await
        .unwrap()
        .get("output");
    assert_eq!(output, Some(json!("joined")));
    let requests = model.requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    for child in &requests[1..] {
        assert!(
            !child.input.iter().any(|item| item["call_id"] == "root"),
            "child transcript must not inherit parent model history"
        );
    }
}

#[tokio::test]
async fn parallel_questions_remain_independently_answerable_until_all_children_resume() {
    let Ok(database_url) = std::env::var("DATABASE_URL") else {
        return;
    };
    let store = Arc::new(PostgresStore::connect(&database_url).await.unwrap());
    let session = store
        .create_session(CreateSession {
            principal: PrincipalId::new(format!("parallel-questions-{}", Uuid::now_v7())).unwrap(),
            working_directory: "/work".to_owned(),
            retention_until: OffsetDateTime::now_utc() + Duration::days(1),
        })
        .await
        .unwrap();
    let catalog = ToolCatalogSnapshot::new(session.id.clone(), Uuid::now_v7(), []).unwrap();
    store.append_catalog_epoch(&catalog).await.unwrap();
    let name = format!("parallelquestions{}", Uuid::now_v7().simple());
    let source = format!(
        "workflow {name}() -> string {{ start root() }} \
         task root() -> string {{ prompt \"\"\"x\"\"\" tools [] on split() {{ parallel {{ left = call leaf(value: \"left\") right = call leaf(value: \"right\") }} done \"joined\" }} }} \
         task leaf(value: string) -> string {{ prompt \"\"\"x\"\"\" tools [] on ask_one(question: string) {{ answer = ask string question done answer }} }}"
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
                json!({"type":"function_call","call_id":"root","name":"complete_task","arguments":{"outcome":"split","fields":{}}}),
            ],
            vec![
                json!({"type":"function_call","call_id":"left","name":"complete_task","arguments":{"outcome":"ask_one","fields":{"question":"left?"}}}),
            ],
            vec![
                json!({"type":"function_call","call_id":"right","name":"complete_task","arguments":{"outcome":"ask_one","fields":{"question":"right?"}}}),
            ],
        ])))),
        tools: Arc::new(InProcessToolRegistry::new()),
        authorizer: Arc::new(AllowAll),
        config: EngineConfig::default(),
    };
    for _ in 0..8 {
        engine.tick_run(run.id.clone()).await.unwrap();
    }
    let questions = sqlx::query("SELECT questions.id, questions.frame_id, frames.revision, questions.text, questions.state FROM questions JOIN frames ON frames.id = questions.frame_id WHERE questions.run_id = $1 ORDER BY questions.text")
        .bind(*run.id.as_uuid()).fetch_all(store.pool()).await.unwrap();
    assert_eq!(questions.len(), 2);
    let first_id: Uuid = questions[0].get("id");
    let second_id: Uuid = questions[1].get("id");
    engine
        .answer_question(AnswerQuestion {
            session_id: session.id.clone(),
            run_id: run.id.clone(),
            question_id: first_id,
            answer: json!("first answer"),
            idempotency_key: IdempotencyKey::new(format!("answer-{}", Uuid::now_v7())).unwrap(),
        })
        .await
        .unwrap();
    let second_state: String = sqlx::query_scalar("SELECT state FROM questions WHERE id = $1")
        .bind(second_id)
        .fetch_one(store.pool())
        .await
        .unwrap();
    assert_eq!(second_state, "pending");
    assert_ne!(
        store
            .get_run(session.id.clone(), run.id.clone())
            .await
            .unwrap()
            .state,
        kiteframe::RunState::Completed
    );
    engine
        .answer_question(AnswerQuestion {
            session_id: session.id.clone(),
            run_id: run.id.clone(),
            question_id: second_id,
            answer: json!("second answer"),
            idempotency_key: IdempotencyKey::new(format!("answer-{}", Uuid::now_v7())).unwrap(),
        })
        .await
        .unwrap();
    for _ in 0..6 {
        engine.tick_run(run.id.clone()).await.unwrap();
    }
    let output: Option<Value> = sqlx::query("SELECT output FROM runs WHERE id = $1")
        .bind(*run.id.as_uuid())
        .fetch_one(store.pool())
        .await
        .unwrap()
        .get("output");
    assert_eq!(output, Some(json!("joined")));
}

#[tokio::test]
async fn durable_step_ceiling_fails_a_goto_loop_across_model_turns() {
    let Ok(database_url) = std::env::var("DATABASE_URL") else {
        return;
    };
    let store = Arc::new(PostgresStore::connect(&database_url).await.unwrap());
    let session = store
        .create_session(CreateSession {
            principal: PrincipalId::new(format!("step-limit-{}", Uuid::now_v7())).unwrap(),
            working_directory: "/work".to_owned(),
            retention_until: OffsetDateTime::now_utc() + Duration::days(1),
        })
        .await
        .unwrap();
    let catalog = ToolCatalogSnapshot::new(session.id.clone(), Uuid::now_v7(), []).unwrap();
    store.append_catalog_epoch(&catalog).await.unwrap();
    let name = format!("steps{}", Uuid::now_v7().simple());
    let source = format!(
        "workflow {name}() -> string {{ limits {{ steps: 1 }} start t() }} \
         task t() -> string {{ prompt \"\"\"x\"\"\" tools [] \
         on again() {{ goto t() }} on done(answer: string) {{ done answer }} }}"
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
                json!({"type":"function_call","call_id":"again","name":"complete_task","arguments":{"outcome":"again","fields":{}}}),
            ],
            vec![
                json!({"type":"function_call","call_id":"done","name":"complete_task","arguments":{"outcome":"done","fields":{"answer":"never"}}}),
            ],
        ])))),
        tools: Arc::new(InProcessToolRegistry::new()),
        authorizer: Arc::new(AllowAll),
        config: EngineConfig::default(),
    };
    for _ in 0..4 {
        engine.tick_run(run.id.clone()).await.unwrap();
    }
    let failure: Value = sqlx::query("SELECT failure FROM runs WHERE id = $1")
        .bind(*run.id.as_uuid())
        .fetch_one(store.pool())
        .await
        .unwrap()
        .get("failure");
    assert_eq!(failure["code"], "step_limit_exceeded");
}

/// Publishes `source` (whose workflow is named `name`) and starts one run.
async fn start_workflow(
    store: &Arc<PostgresStore>,
    principal: &str,
    name: &str,
    source: &str,
) -> kiteframe::RunId {
    let session = store
        .create_session(CreateSession {
            principal: PrincipalId::new(format!("{principal}-{}", Uuid::now_v7())).unwrap(),
            working_directory: "/work".to_owned(),
            retention_until: OffsetDateTime::now_utc() + Duration::days(1),
        })
        .await
        .unwrap();
    let catalog = ToolCatalogSnapshot::new(session.id.clone(), Uuid::now_v7(), []).unwrap();
    store.append_catalog_epoch(&catalog).await.unwrap();
    let workflow = compile(source, &catalog, &Limits::default()).unwrap();
    let definition = store
        .publish(session.id.clone(), &workflow, source)
        .await
        .unwrap();
    assert_eq!(definition.name, name);
    store
        .start_run(StartRun {
            session_id: session.id,
            workflow_name: definition.name,
            version: Some(definition.version),
            input: json!({}),
            idempotency_key: IdempotencyKey::new(format!("run-{}", Uuid::now_v7())).unwrap(),
        })
        .await
        .unwrap()
        .id
}

fn scripted_engine(store: &Arc<PostgresStore>, responses: Vec<Vec<Value>>) -> Engine {
    Engine {
        store: store.clone(),
        model: Arc::new(ScriptedModel(Mutex::new(VecDeque::from(responses)))),
        tools: Arc::new(InProcessToolRegistry::new()),
        authorizer: Arc::new(AllowAll),
        config: EngineConfig::default(),
    }
}

#[tokio::test]
async fn goto_another_task_runs_that_task_from_a_fresh_model_turn() {
    let Ok(database_url) = std::env::var("DATABASE_URL") else {
        return;
    };
    let store = Arc::new(PostgresStore::connect(&database_url).await.unwrap());
    let name = format!("handoff{}", Uuid::now_v7().simple());
    let source = format!(
        "workflow {name}() -> string {{ start first() }} \
         task first() -> string {{ prompt \"\"\"x\"\"\" tools [] \
         on hand_off(topic: string) {{ goto second(topic: topic) }} }} \
         task second(topic: string) -> string {{ prompt \"\"\"y\"\"\" tools [] \
         on answered(answer: string) {{ done answer }} }}"
    );
    let run = start_workflow(&store, "goto", &name, &source).await;
    let model = Arc::new(RecordingModel {
        responses: Mutex::new(VecDeque::from([
            vec![
                json!({"type":"function_call","call_id":"c1","name":"complete_task","arguments":{"outcome":"hand_off","fields":{"topic":"rust"}}}),
            ],
            vec![
                json!({"type":"function_call","call_id":"c2","name":"complete_task","arguments":{"outcome":"answered","fields":{"answer":"second answered"}}}),
            ],
        ])),
        requests: Mutex::new(Vec::new()),
    });
    let engine = Engine {
        model: model.clone(),
        ..scripted_engine(&store, Vec::new())
    };

    for _ in 0..6 {
        engine.tick_run(run.clone()).await.unwrap();
    }

    let row = sqlx::query("SELECT state, output FROM runs WHERE id = $1")
        .bind(*run.as_uuid())
        .fetch_one(store.pool())
        .await
        .unwrap();
    assert_eq!(row.get::<String, _>("state"), "completed");
    assert_eq!(
        row.get::<Option<Value>, _>("output"),
        Some(json!("second answered"))
    );
    // The second task starts a new conversation with its own bindings; the
    // first task's complete_task call has no output a provider would accept.
    let requests = model.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1].instructions, "y");
    assert_eq!(
        requests[1].input,
        vec![
            json!({"type":"message","role":"user","content":[{"type":"input_text","text":"{\"bindings\":{\"topic\":\"rust\"}}"}]})
        ]
    );
}

#[tokio::test]
async fn unusable_model_output_fails_the_run_instead_of_stalling_it() {
    let Ok(database_url) = std::env::var("DATABASE_URL") else {
        return;
    };
    let store = Arc::new(PostgresStore::connect(&database_url).await.unwrap());
    let cases = [
        (
            vec![
                json!({"type":"function_call","call_id":"c1","name":"complete_task","arguments":{"outcome":"answered","fields":{"answer":7}}}),
            ],
            "invalid_model_completion",
        ),
        (
            vec![json!({"type":"message","role":"assistant","content":[]})],
            "invalid_model_response",
        ),
        (
            vec![
                json!({"type":"function_call","call_id":"c1","name":"docs/search","arguments":"{}"}),
            ],
            "invalid_model_response",
        ),
    ];
    for (response, code) in cases {
        let name = format!("unusable{}", Uuid::now_v7().simple());
        let source = format!(
            "workflow {name}() -> string {{ start t() }} \
             task t() -> string {{ prompt \"\"\"x\"\"\" tools [] \
             on answered(answer: string) {{ done answer }} }}"
        );
        let run = start_workflow(&store, "unusable", &name, &source).await;
        let engine = scripted_engine(&store, vec![response]);

        engine.tick_run(run.clone()).await.unwrap();

        let row = sqlx::query("SELECT state, failure FROM runs WHERE id = $1")
            .bind(*run.as_uuid())
            .fetch_one(store.pool())
            .await
            .unwrap();
        assert_eq!(row.get::<String, _>("state"), "failed", "{code}");
        assert_eq!(row.get::<Value, _>("failure")["code"], code);
    }
}

#[tokio::test]
async fn failed_model_call_fails_the_run_with_its_kind_code_instead_of_stranding_it() {
    let Ok(database_url) = std::env::var("DATABASE_URL") else {
        return;
    };
    let store = Arc::new(PostgresStore::connect(&database_url).await.unwrap());
    let cases = [
        (ModelError::RateLimited, "model_rate_limited"),
        (
            ModelError::Unavailable("offline".to_owned()),
            "model_unavailable",
        ),
        (ModelError::Timeout, "model_timeout"),
        (
            ModelError::Protocol("bad body".to_owned()),
            "model_protocol_error",
        ),
        (
            ModelError::Configuration("no key".to_owned()),
            "model_configuration_error",
        ),
    ];
    for (error, code) in cases {
        let name = format!("modelerror{}", Uuid::now_v7().simple());
        let source = format!(
            "workflow {name}() -> string {{ start t() }} \
             task t() -> string {{ prompt \"\"\"x\"\"\" tools [] \
             on answered(answer: string) {{ done answer }} }}"
        );
        let run = start_workflow(&store, "modelerror", &name, &source).await;
        let engine = Engine {
            model: Arc::new(FailingModel(Mutex::new(Some(error)))),
            ..scripted_engine(&store, Vec::new())
        };

        assert_eq!(engine.tick_run(run.clone()).await.unwrap(), 1, "{code}");

        let row = sqlx::query(
            "SELECT r.state, r.failure, f.state AS frame_state FROM runs r \
             JOIN frames f ON f.run_id = r.id WHERE r.id = $1",
        )
        .bind(*run.as_uuid())
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert_eq!(row.get::<String, _>("state"), "failed", "{code}");
        assert_eq!(row.get::<String, _>("frame_state"), "failed", "{code}");
        assert_eq!(row.get::<Value, _>("failure"), json!({"code": code}));
        let failed_events: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM events WHERE run_id = $1 AND kind = 'run.failed' \
             AND metadata->>'code' = $2",
        )
        .bind(*run.as_uuid())
        .bind(code)
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert_eq!(failed_events, 1, "{code}");
    }
}

#[tokio::test]
async fn recovery_requeues_a_model_call_interrupted_after_a_goto() {
    let Ok(database_url) = std::env::var("DATABASE_URL") else {
        return;
    };
    let store = Arc::new(PostgresStore::connect(&database_url).await.unwrap());
    let name = format!("recovergoto{}", Uuid::now_v7().simple());
    let source = format!(
        "workflow {name}() -> string {{ start first() }} \
         task first() -> string {{ prompt \"\"\"x\"\"\" tools [] \
         on hand_off(topic: string) {{ goto second(topic: topic) }} }} \
         task second(topic: string) -> string {{ prompt \"\"\"y\"\"\" tools [] \
         on answered(answer: string) {{ done answer }} }}"
    );
    let run = start_workflow(&store, "recovergoto", &name, &source).await;
    let engine = scripted_engine(
        &store,
        vec![
            vec![
                json!({"type":"function_call","call_id":"c1","name":"complete_task","arguments":{"outcome":"hand_off","fields":{"topic":"rust"}}}),
            ],
            vec![
                json!({"type":"function_call","call_id":"c2","name":"complete_task","arguments":{"outcome":"answered","fields":{"answer":"recovered"}}}),
            ],
        ],
    );
    // The first model turn completes `first`, and the next tick applies its
    // goto, leaving the same frame runnable in `second`.
    assert_eq!(engine.tick_run(run.clone()).await.unwrap(), 1);
    assert_eq!(engine.tick_run(run.clone()).await.unwrap(), 1);
    let frame = store
        .runnable_frames_for_run(run.clone(), 8)
        .await
        .unwrap()
        .pop()
        .expect("frame runnable after goto");
    assert_eq!(frame.task_name, "second");
    assert_eq!(frame.outcome_name, None);
    // The process dies during the second task's model call: the attempt's
    // input is durable and its output never arrives.
    let attempt = store
        .begin_model_attempt(frame.id.clone(), frame.revision, json!({}))
        .await
        .unwrap();
    assert_eq!(attempt.attempt, 2);
    assert!(
        store
            .runnable_frames_for_run(run.clone(), 8)
            .await
            .unwrap()
            .is_empty()
    );

    // Each page requeues what it finds, so paging ends once one comes back
    // short; other tests' interrupted frames may share the page.
    while store.requeue_uncommitted_model_attempts(256).await.unwrap() == 256 {}

    let requeued = store
        .runnable_frames_for_run(run.clone(), 8)
        .await
        .unwrap()
        .pop()
        .expect("interrupted frame requeued");
    assert_eq!(requeued.id, frame.id);
    assert_eq!(requeued.task_name, "second");
    assert_eq!(engine.tick_run(run.clone()).await.unwrap(), 1);
    assert_eq!(engine.tick_run(run.clone()).await.unwrap(), 1);
    let row = sqlx::query("SELECT state, output FROM runs WHERE id = $1")
        .bind(*run.as_uuid())
        .fetch_one(store.pool())
        .await
        .unwrap();
    assert_eq!(row.get::<String, _>("state"), "completed");
    assert_eq!(
        row.get::<Option<Value>, _>("output"),
        Some(json!("recovered"))
    );
}
