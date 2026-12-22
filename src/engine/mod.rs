mod harness;
mod recovery;
mod tool_call;
mod transition;

pub use crate::harness::{HarnessExecutionError, HarnessExecutionResult};
pub use harness::{AgentCommandDispatcher, HarnessDispatcherError, HarnessRecoveryReport};
#[cfg(feature = "test-support")]
pub use harness::{
    HarnessDispatcherTestBarrier, HarnessDispatcherTestBarrierPoint, HarnessDispatcherTestFault,
    HarnessDispatcherTestFaultPoint,
};
pub use recovery::RecoveryReport;
pub use transition::{FrameSnapshot, TransitionError, next_command};

use std::collections::BTreeSet;
use std::sync::Arc;

use serde::Deserialize;
use serde_json::{Value, json};
use thiserror::Error;

use crate::{
    PolicyDecision, PolicyRequest, PolicyRevision, PostgresStore, RecoverySupport,
    SessionAuthorizer, StoreError, ToolResolver, ToolStatus,
};
use kiteframe_ai::{ModelClient, ModelErrorKind, ModelRequest};

use crate::agent::completion_result_schema;
use crate::harness::{
    completion_tool_from_schema, parse_completion_item, validate_schema_completion,
};
use tool_call::{Approval, Metered, OpenCall, active_execution_limit_millis, metered};

pub struct Engine {
    pub store: Arc<PostgresStore>,
    pub model: Arc<dyn ModelClient>,
    pub tools: Arc<dyn ToolResolver>,
    pub authorizer: Arc<dyn SessionAuthorizer>,
    pub config: EngineConfig,
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionChoice {
    AllowOnce,
    AllowToolForSession,
    DenyOnce,
    DenyToolForSession,
}

#[derive(Clone, Debug, Deserialize)]
pub struct ResolvePermission {
    pub session_id: crate::SessionId,
    pub run_id: crate::RunId,
    pub permission_request_id: crate::PermissionRequestId,
    pub choice: PermissionChoice,
    pub idempotency_key: crate::IdempotencyKey,
}

#[derive(Clone, Debug, Deserialize)]
pub struct AnswerQuestion {
    pub session_id: crate::SessionId,
    pub run_id: crate::RunId,
    pub question_id: uuid::Uuid,
    pub answer: Value,
    pub idempotency_key: crate::IdempotencyKey,
}

#[derive(Clone, Debug, Deserialize)]
pub struct CancelRun {
    pub session_id: crate::SessionId,
    pub run_id: crate::RunId,
    pub reason: Option<String>,
    pub idempotency_key: crate::IdempotencyKey,
}

/// A direct user authorization to repeat a status-proven unstarted tool call.
#[derive(Clone, Debug, Deserialize)]
pub struct RetryRecovery {
    pub session_id: crate::SessionId,
    pub run_id: crate::RunId,
    pub tool_call_id: uuid::Uuid,
}

#[derive(Clone, Copy, Debug)]
pub struct EngineConfig {
    pub scheduler_batch_size: i64,
    pub status_poll_retry_budget: u32,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            scheduler_batch_size: 32,
            status_poll_retry_budget: 3,
        }
    }
}

#[derive(Debug, Error)]
pub enum EngineError {
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Transition(#[from] TransitionError),
}

impl Engine {
    pub async fn recover(&self) -> Result<RecoveryReport, EngineError> {
        let mut report = recovery::recover_model_attempts(&self.store).await?;
        let tools = recovery::recover_tool_statuses(
            &self.store,
            self.tools.as_ref(),
            self.config.status_poll_retry_budget,
        )
        .await?;
        report.tools_recovered = tools.tools_recovered;
        report.tools_requeued = tools.tools_requeued;
        report.sessions_waiting_for_mcp = tools.sessions_waiting_for_mcp;
        report.outcomes_unknown = tools.outcomes_unknown;
        Ok(report)
    }

    pub async fn cancel_run(&self, request: CancelRun) -> Result<(), EngineError> {
        let revision = self
            .store
            .run_revision(request.session_id, request.run_id.clone())
            .await?;
        self.store
            .cancel_run(
                request.run_id,
                revision,
                request.reason,
                request.idempotency_key.as_str().to_owned(),
            )
            .await?;
        Ok(())
    }

    /// Retries only a provider-confirmed `not_started` intent using its original key.
    pub async fn retry_recovery(&self, request: RetryRecovery) -> Result<(), EngineError> {
        let call = self
            .store
            .recoverable_tool_call(
                request.session_id.clone(),
                request.run_id,
                request.tool_call_id,
            )
            .await?;
        let tool = self
            .tools
            .bound_tool(
                call.session_id.clone(),
                &call.qualified_name,
                &call.descriptor_digest,
            )
            .map_err(|error| StoreError::InvalidData(error.to_string()))?;
        if !matches!(
            tool.status(&call.idempotency_key).await,
            Ok(ToolStatus::NotStarted)
        ) {
            return Err(StoreError::InvalidData(
                "recovery retry requires provider status not_started".to_owned(),
            )
            .into());
        }
        if !matches!(tool.descriptor().effect(), crate::EffectKind::ReadOnly)
            && !matches!(tool.descriptor().recovery(), RecoverySupport::Idempotent)
        {
            return Err(StoreError::InvalidData(
                "recovery retry requires a read-only or idempotent tool".to_owned(),
            )
            .into());
        }
        let (decision, policy_revision) = self
            .evaluate_policy(PolicyRequest {
                session: call.session_id.clone(),
                qualified_name: call.qualified_name.clone(),
                descriptor_digest: call.descriptor_digest.clone(),
                capabilities: tool.descriptor().capabilities().iter().cloned().collect(),
                arguments: call.arguments.clone(),
            })
            .await?;
        match decision {
            PolicyDecision::Allow => {}
            PolicyDecision::Forbid { .. } | PolicyDecision::NeedsPermission => {
                return Err(StoreError::InvalidData(
                    "recovery retry is not currently authorized by session policy".to_owned(),
                )
                .into());
            }
        }
        let limits = self.store.run_limits(call.run_id.clone()).await?;
        let Some(revision) = self
            .store
            .claim_tool_recovery_retry(
                call.frame_id.clone(),
                call.id,
                call.revision,
                self.config.status_poll_retry_budget,
            )
            .await?
        else {
            return Err(
                StoreError::InvalidData("recovery retry budget is exhausted".to_owned()).into(),
            );
        };
        self.invoke_bound(
            OpenCall {
                session_id: call.session_id,
                run_id: call.run_id,
                frame_id: call.frame_id,
                tool_call_id: call.id,
                revision,
                qualified_name: call.qualified_name,
                descriptor_digest: call.descriptor_digest,
                arguments: call.arguments,
                idempotency_key: call.idempotency_key.as_str().to_owned(),
                active_limit_millis: active_execution_limit_millis(&limits),
            },
            tool,
            policy_revision,
        )
        .await
    }

    async fn evaluate_policy(
        &self,
        request: PolicyRequest,
    ) -> Result<(PolicyDecision, PolicyRevision), EngineError> {
        let evaluation = self
            .authorizer
            .authorize(&request)
            .await
            .map_err(|error| StoreError::InvalidData(error.to_string()))?;
        Ok((evaluation.decision, evaluation.policy_revision))
    }

    pub async fn resolve_permission(&self, request: ResolvePermission) -> Result<(), EngineError> {
        let resolution_key = permission_resolution_key(&request.idempotency_key, request.choice)?;
        let pending = self
            .store
            .pending_permission(
                request.session_id.clone(),
                request.run_id.clone(),
                request.permission_request_id.clone(),
            )
            .await?;
        if pending.resolved {
            return if pending.resolution_idempotency_key.as_deref() == Some(resolution_key.as_str())
            {
                Ok(())
            } else {
                Err(StoreError::IdempotencyConflict.into())
            };
        }
        let session_rule_effect = match request.choice {
            PermissionChoice::AllowToolForSession => Some(crate::PolicyEffect::Permit),
            PermissionChoice::DenyToolForSession => Some(crate::PolicyEffect::Forbid),
            PermissionChoice::AllowOnce | PermissionChoice::DenyOnce => None,
        };
        let policy_update = if let Some(effect) = session_rule_effect {
            let catalog = self
                .store
                .current_catalog(request.session_id.clone())
                .await?;
            catalog
                .resolve(&pending.qualified_name, &pending.descriptor_digest)
                .map_err(|error| StoreError::InvalidData(error.to_string()))?;
            let (mut policy, revision) = self
                .store
                .current_session_policy_snapshot(request.session_id.clone())
                .await?;
            let rule_id = format!("permission-{}", request.permission_request_id.as_uuid());
            if policy.rules.iter().any(|rule| rule.rule_id == rule_id) {
                let resolved = self
                    .store
                    .pending_permission(
                        request.session_id.clone(),
                        request.run_id.clone(),
                        request.permission_request_id.clone(),
                    )
                    .await?;
                return if resolved.resolution_idempotency_key.as_deref()
                    == Some(resolution_key.as_str())
                {
                    Ok(())
                } else {
                    Err(StoreError::IdempotencyConflict.into())
                };
            }
            policy.rules.push(crate::PolicyRule {
                rule_id,
                effect,
                target: crate::PolicyTarget::Tool {
                    names: BTreeSet::from([pending.qualified_name.clone()]),
                },
                input: Default::default(),
            });
            let compiled = crate::policy::compile(&policy, &catalog)
                .map_err(|error| StoreError::InvalidData(error.to_string()))?;
            Some(crate::PolicyUpdate {
                session: request.session_id.clone(),
                expected_revision: revision,
                idempotency_key: resolution_key.clone(),
                typed_source: serde_json::to_value(policy)
                    .map_err(|error| StoreError::InvalidData(error.to_string()))?,
                compiled_cedar: serde_json::to_string(&compiled)
                    .map_err(|error| StoreError::InvalidData(error.to_string()))?,
            })
        } else {
            None
        };
        // Read what an approved call needs before the resolution commits: a
        // failed read then leaves the request pending and retryable, not
        // resolved with its tool call still open.
        let approved = match request.choice {
            PermissionChoice::AllowOnce | PermissionChoice::AllowToolForSession => Some((
                self.store
                    .run_tool_binding(request.run_id.clone(), &pending.qualified_name)
                    .await?,
                self.store.run_limits(request.run_id.clone()).await?,
            )),
            PermissionChoice::DenyOnce | PermissionChoice::DenyToolForSession => None,
        };
        let applied = self.store.resolve_permission_with_policy(
            pending.frame_id.clone(), request.permission_request_id, pending.revision,
            json!({"choice": match request.choice { PermissionChoice::AllowOnce => "allow_once", PermissionChoice::AllowToolForSession => "allow_tool_for_session", PermissionChoice::DenyOnce => "deny_once", PermissionChoice::DenyToolForSession => "deny_tool_for_session" }}),
            resolution_key,
            policy_update,
        ).await?;
        if !applied {
            return Ok(());
        }
        let revision = pending.revision + 1;
        let Some((binding, limits)) = approved else {
            self.store
                .finish_tool_call(
                    pending.frame_id,
                    pending.tool_call_id,
                    revision,
                    Err(json!({"code":"permission_denied","message":"Tool invocation denied by user"})),
                )
                .await?;
            return Ok(());
        };
        self.authorize_and_run(
            OpenCall {
                idempotency_key: format!(
                    "{}:{}",
                    pending.frame_id.as_uuid(),
                    pending.provider_call_id
                ),
                session_id: request.session_id,
                run_id: request.run_id,
                frame_id: pending.frame_id,
                tool_call_id: pending.tool_call_id,
                revision,
                qualified_name: binding.qualified_name,
                descriptor_digest: binding.descriptor_digest,
                arguments: pending.arguments,
                active_limit_millis: active_execution_limit_millis(&limits),
            },
            binding.capabilities,
            Approval::Granted,
        )
        .await
    }

    pub async fn answer_question(&self, request: AnswerQuestion) -> Result<(), EngineError> {
        let suspension = self
            .store
            .question_suspension(request.session_id, request.run_id, request.question_id)
            .await?;
        self.store
            .answer(
                suspension.frame_id,
                request.question_id,
                suspension.revision,
                request.answer,
                request.idempotency_key.as_str().to_owned(),
            )
            .await?;
        Ok(())
    }

    pub async fn tick_until_idle(&self) -> Result<usize, EngineError> {
        let frames = self
            .store
            .runnable_frames(self.config.scheduler_batch_size)
            .await?;
        self.tick_frames(frames).await
    }

    pub async fn tick_run(&self, run_id: crate::RunId) -> Result<usize, EngineError> {
        let frames = self
            .store
            .runnable_frames_for_run(run_id, self.config.scheduler_batch_size)
            .await?;
        self.tick_frames(frames).await
    }

    async fn tick_frames(&self, frames: Vec<crate::RunnableFrame>) -> Result<usize, EngineError> {
        let mut applied = 0;
        for frame in frames {
            let Some(outcome) = frame.outcome_name else {
                self.run_model_turn(frame).await?;
                applied += 1;
                continue;
            };
            let bindings = frame
                .bindings
                .as_object()
                .cloned()
                .ok_or_else(|| {
                    StoreError::InvalidData("runnable frame bindings are malformed".to_owned())
                })?
                .into_iter()
                .collect();
            let command = next_command(
                &frame.workflow,
                &FrameSnapshot {
                    task_name: frame.task_name,
                    outcome,
                    statement_index: frame.statement_index,
                    bindings,
                },
            )?;
            let step_limit = frame
                .workflow
                .limits
                .get("steps")
                .copied()
                .unwrap_or(u64::MAX);
            self.store
                .apply_frame_command_with_step_limit(frame.id, frame.revision, command, step_limit)
                .await?;
            applied += 1;
        }
        Ok(applied)
    }

    async fn run_model_turn(&self, frame: crate::RunnableFrame) -> Result<(), EngineError> {
        let task = frame.workflow.tasks.get(&frame.task_name).ok_or_else(|| {
            StoreError::InvalidData("runnable frame task is absent from workflow".to_owned())
        })?;
        let limit = frame
            .workflow
            .limits
            .get("model_turns_per_task")
            .copied()
            .unwrap_or(u64::MAX);
        if self
            .store
            .task_model_attempt_count(frame.id.clone())
            .await?
            >= limit
        {
            self.store
                .fail_frame_with_code(frame.id, frame.revision, "model_turn_limit_exceeded")
                .await?;
            return Ok(());
        }
        let completion = completion_result_schema(&task.completion, &frame.workflow)
            .map_err(|error| StoreError::InvalidData(error.to_string()))?;
        let attempt = self
            .store
            .begin_model_attempt(
                frame.id.clone(),
                frame.revision,
                json!({"bindings": frame.bindings}),
            )
            .await?;
        let history = self.store.frame_history(frame.id.clone()).await?;
        let run_tools = match self.store.run_tool_bindings(frame.run_id.clone()).await {
            Ok(bindings) => bindings,
            Err(StoreError::InvalidData(message)) if message == "run tool descriptor is absent" => {
                self.store
                    .fail_frame_with_code(frame.id, attempt.revision, "run_tool_descriptor_missing")
                    .await?;
                return Ok(());
            }
            Err(error) => return Err(error.into()),
        };
        let request = model_request(&completion, task, &frame.bindings, history, run_tools);
        let metered = metered(
            &self.store,
            &frame.run_id,
            active_execution_limit_millis(&frame.workflow.limits),
            self.model.respond(request),
        )
        .await?;
        let response = match metered {
            Metered::RunEnded => return Ok(()),
            // The attempt's input is already durable, so returning the provider
            // error would leave the frame running with no output for good:
            // the scheduler never picks it up again. The frame fails instead.
            Metered::Done {
                value: Err(error),
                exhausted: false,
            } => {
                self.store
                    .fail_frame_with_code(
                        frame.id,
                        attempt.revision,
                        model_error_code(error.kind()),
                    )
                    .await?;
                return Ok(());
            }
            Metered::Done {
                value: Ok(response),
                exhausted: false,
            } => response,
            Metered::Exhausted
            | Metered::TimedOut
            | Metered::Done {
                exhausted: true, ..
            } => {
                self.fail_active_execution_limit(frame.id, attempt.revision)
                    .await?;
                return Ok(());
            }
        };
        let item_limit = frame
            .workflow
            .limits
            .get("response_item_bytes")
            .copied()
            .unwrap_or(u64::MAX);
        if response.items.iter().any(|item| {
            serde_json::to_vec(item).map_or(true, |bytes| bytes.len() as u64 > item_limit)
        }) {
            self.store
                .fail_frame_with_code(frame.id, attempt.revision, "response_item_limit_exceeded")
                .await?;
            return Ok(());
        }
        let tool_limit = frame
            .workflow
            .limits
            .get("tool_calls_per_response")
            .copied()
            .unwrap_or(u64::MAX);
        let tool_calls = response
            .items
            .iter()
            .filter(|item| tool_call_from_item(item).is_some())
            .count() as u64;
        if tool_calls > tool_limit {
            self.store
                .fail_frame_with_code(frame.id, attempt.revision, "tool_call_limit_exceeded")
                .await?;
            return Ok(());
        }
        let applied = self
            .store
            .commit_model_attempt(
                frame.id.clone(),
                attempt.attempt,
                attempt.revision,
                response.items.clone(),
            )
            .await?;
        if !applied {
            return Ok(());
        }
        let calls = response
            .items
            .iter()
            .filter_map(action_from_item)
            .collect::<Vec<_>>();
        // The attempt is committed, so returning an error here would leave the
        // frame running with an output, which the scheduler never picks up
        // and startup recovery skips: the run would hang for good. Output the
        // engine cannot act on fails the frame instead.
        let [call] = calls.as_slice() else {
            self.store
                .fail_frame_with_code(frame.id, attempt.revision + 1, "invalid_model_response")
                .await?;
            return Ok(());
        };
        match call {
            ModelAction::Completion(outcome, fields) => {
                let fields = chosen_outcome_fields(task, outcome, fields);
                if validate_schema_completion(&completion, outcome, &fields).is_err() {
                    self.store
                        .fail_frame_with_code(
                            frame.id,
                            attempt.revision + 1,
                            "invalid_model_completion",
                        )
                        .await?;
                    return Ok(());
                }
                self.store
                    .record_completion(frame.id, attempt.revision + 1, outcome.clone(), fields)
                    .await?;
            }
            ModelAction::ToolCall(provider_call_id, qualified_name, arguments) => {
                self.dispatch_tool_call(
                    &frame,
                    attempt.revision + 1,
                    provider_call_id.clone(),
                    qualified_name.clone(),
                    arguments.clone(),
                )
                .await?;
            }
        }
        Ok(())
    }

    /// Persists the intent for a model-requested tool call, then hands it
    /// to the path that owes that intent an outcome.
    async fn dispatch_tool_call(
        &self,
        frame: &crate::RunnableFrame,
        expected_revision: u64,
        provider_call_id: String,
        qualified_name: String,
        arguments: Value,
    ) -> Result<(), EngineError> {
        let binding = match self
            .store
            .run_tool_binding(frame.run_id.clone(), &qualified_name)
            .await
        {
            Ok(binding) => binding,
            // The model named a tool this run does not bind, and its attempt
            // is already committed, so the frame fails instead of hanging.
            Err(StoreError::CatalogScopeViolation) => {
                self.store
                    .fail_frame_with_code(
                        frame.id.clone(),
                        expected_revision,
                        "invalid_model_response",
                    )
                    .await?;
                return Ok(());
            }
            Err(error) => return Err(error.into()),
        };
        let idempotency_key = format!("{}:{}", frame.id.as_uuid(), provider_call_id);
        let intent = self
            .store
            .begin_tool_call(
                frame.id.clone(),
                expected_revision,
                provider_call_id.clone(),
                qualified_name,
                binding.descriptor_digest.clone(),
                arguments.clone(),
                idempotency_key.clone(),
            )
            .await?;
        self.authorize_and_run(
            OpenCall {
                session_id: frame.session_id.clone(),
                run_id: frame.run_id.clone(),
                frame_id: frame.id.clone(),
                tool_call_id: intent.id,
                revision: intent.revision,
                qualified_name: binding.qualified_name,
                descriptor_digest: binding.descriptor_digest,
                arguments,
                idempotency_key,
                active_limit_millis: active_execution_limit_millis(&frame.workflow.limits),
            },
            binding.capabilities,
            Approval::Ask { provider_call_id },
        )
        .await
    }
}

/// The failure code a frame and its run record when the model call fails.
/// These strings are persisted in `failure`, so renaming one is a migration.
fn model_error_code(kind: ModelErrorKind) -> &'static str {
    match kind {
        ModelErrorKind::Configuration => "model_configuration_error",
        ModelErrorKind::RateLimited => "model_rate_limited",
        ModelErrorKind::Unavailable => "model_unavailable",
        ModelErrorKind::Timeout => "model_timeout",
        ModelErrorKind::Protocol => "model_protocol_error",
    }
}

fn permission_resolution_key(
    base: &crate::IdempotencyKey,
    choice: PermissionChoice,
) -> Result<String, StoreError> {
    let choice = match choice {
        PermissionChoice::AllowOnce => "allow_once",
        PermissionChoice::AllowToolForSession => "allow_tool_for_session",
        PermissionChoice::DenyOnce => "deny_once",
        PermissionChoice::DenyToolForSession => "deny_tool_for_session",
    };
    Ok(format!("{}:{choice}", base.as_str()))
}

/// Builds one model turn for a task frame. A Responses provider rejects an
/// input item without a `type` and `role`, and drops tool fields outside
/// `parameters`, so the bindings travel as JSON text in a user message and
/// `complete_task` lists the declared outcomes in its schema.
fn model_request(
    completion: &crate::ClosedSchema,
    task: &kiteframe_dsl::CompiledTask,
    bindings: &Value,
    history: Vec<Value>,
    run_tools: Vec<crate::RunToolBinding>,
) -> ModelRequest {
    let bindings = json!({"bindings": bindings}).to_string();
    ModelRequest {
        instructions: task.prompt.clone(),
        input: std::iter::once(json!({
            "type": "message",
            "role": "user",
            "content": [{"type": "input_text", "text": bindings}],
        }))
        .chain(current_task_history(history))
        .collect(),
        tools: std::iter::once(completion_tool_from_schema(completion))
            .chain(run_tools.into_iter().map(model_tool))
            .collect(),
    }
}

/// A frame keeps one history across `goto`, but a `complete_task` call ends a
/// task's conversation: the next task gets what it needs through its `goto`
/// arguments, and a provider rejects the old call because it has no output.
/// This keeps the items after the last `complete_task` call and puts each tool
/// output right after its call, since the store lists all outputs after all
/// model items.
fn current_task_history(history: Vec<Value>) -> Vec<Value> {
    let is_output = |item: &Value| item["type"] == "function_call_output";
    let (outputs, items): (Vec<Value>, Vec<Value>) = history.into_iter().partition(is_output);
    let mut outputs = outputs
        .into_iter()
        .filter_map(|output| Some((output["call_id"].as_str()?.to_owned(), output)))
        .collect::<std::collections::HashMap<_, _>>();
    let start = items
        .iter()
        .rposition(|item| item["type"] == "function_call" && item["name"] == "complete_task")
        .map_or(0, |index| index + 1);
    let mut current = Vec::new();
    for item in items.into_iter().skip(start) {
        let output = tool_call_from_item(&item).and_then(|(id, _, _)| outputs.remove(&id));
        current.push(item);
        current.extend(output);
    }
    current
}

/// `complete_task` offers every outcome's fields in one object, so a model
/// may send another outcome's field as null or leave out an optional field of
/// the outcome it chose. This keeps the chosen outcome's fields, with absent
/// optional fields as null, so the schema check judges only what that outcome
/// declares. A non-null field from another outcome, and any field no outcome
/// declares, is kept, and the check rejects it.
fn chosen_outcome_fields(
    task: &kiteframe_dsl::CompiledTask,
    outcome: &str,
    fields: &Value,
) -> Value {
    let (Some(declared), Some(sent)) = (task.completion.outcomes.get(outcome), fields.as_object())
    else {
        return fields.clone();
    };
    let other_outcomes_null = |name: &String, value: &Value| {
        value.is_null()
            && !declared.contains_key(name)
            && task
                .completion
                .outcomes
                .values()
                .any(|fields| fields.contains_key(name))
    };
    let mut chosen = sent
        .iter()
        .filter(|(name, value)| !other_outcomes_null(name, value))
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect::<serde_json::Map<_, _>>();
    for (name, ty) in declared {
        if matches!(ty, kiteframe_dsl::CompiledType::Optional(_)) && !chosen.contains_key(name) {
            chosen.insert(name.clone(), Value::Null);
        }
    }
    Value::Object(chosen)
}

fn model_tool(binding: crate::RunToolBinding) -> Value {
    json!({"type":"function", "name": binding.qualified_name, "description": binding.descriptor.get("description").and_then(Value::as_str).unwrap_or(""), "parameters": binding.descriptor.get("input").cloned().unwrap_or_else(|| json!({"type":"object","properties":{},"additionalProperties":false}))})
}

fn tool_call_from_item(item: &Value) -> Option<(String, String, Value)> {
    if item.get("type")?.as_str()? != "function_call"
        || item.get("name")?.as_str()? == "complete_task"
    {
        return None;
    }
    let arguments = item.get("arguments")?;
    let arguments = arguments
        .as_str()
        .and_then(|text| serde_json::from_str(text).ok())
        .unwrap_or_else(|| arguments.clone());
    Some((
        item.get("call_id")
            .or_else(|| item.get("id"))?
            .as_str()?
            .to_owned(),
        item.get("name")?.as_str()?.to_owned(),
        arguments,
    ))
}

enum ModelAction {
    Completion(String, Value),
    ToolCall(String, String, Value),
}

fn action_from_item(item: &Value) -> Option<ModelAction> {
    parse_completion_item(item)
        .map(|(outcome, fields)| ModelAction::Completion(outcome, fields))
        .or_else(|| {
            tool_call_from_item(item)
                .map(|(id, name, arguments)| ModelAction::ToolCall(id, name, arguments))
        })
}

#[cfg(test)]
mod tests {
    use crate::agent::completion_result_schema;
    use crate::harness::validate_schema_completion;
    use crate::{SessionId, ToolCatalogSnapshot};
    use kiteframe_ai::ModelRequest;
    use kiteframe_dsl::{Limits, compile};
    use serde_json::{Value, json};
    use uuid::Uuid;

    fn workflow() -> kiteframe_dsl::CompiledDefinition {
        let catalog = ToolCatalogSnapshot::new(SessionId::new(Uuid::nil()), Uuid::from_u128(4), [])
            .expect("catalog");
        compile(
            r#"type Place { city: string country: string }
workflow w(question: string) -> string { start t(question: question) }
task t(question: string) -> string {
  prompt """x"""
  tools []
  on answered(answer: string, place: Place, note: string?) { done answer }
  on refused(reason: string) { fail "refused" reason }
}"#,
            &catalog,
            &Limits::default(),
        )
        .expect("compile")
    }

    fn request(workflow: &kiteframe_dsl::CompiledDefinition, history: Vec<Value>) -> ModelRequest {
        let task = &workflow.tasks["t"];
        let completion =
            completion_result_schema(&task.completion, workflow).expect("completion schema");
        super::model_request(
            &completion,
            task,
            &json!({"question":"q?"}),
            history,
            Vec::new(),
        )
    }

    /// Runs a completion through the same steps `run_model_turn` takes.
    fn accepts(workflow: &kiteframe_dsl::CompiledDefinition, outcome: &str, fields: Value) -> bool {
        let task = &workflow.tasks["t"];
        let completion =
            completion_result_schema(&task.completion, workflow).expect("completion schema");
        let fields = super::chosen_outcome_fields(task, outcome, &fields);
        validate_schema_completion(&completion, outcome, &fields).is_ok()
    }

    #[test]
    fn model_request_sends_valid_responses_items_and_declared_outcomes() {
        let workflow = workflow();
        let earlier =
            json!({"type":"function_call","call_id":"c1","name":"docs/search","arguments":"{}"});

        let request = request(&workflow, vec![earlier.clone()]);

        assert_eq!(
            request.input,
            vec![
                json!({"type":"message","role":"user","content":[{"type":"input_text","text":"{\"bindings\":{\"question\":\"q?\"}}"}]}),
                earlier,
            ]
        );
        let complete_task = &request.tools[0];
        assert_eq!(complete_task["name"], "complete_task");
        assert!(complete_task.get("outcomes").is_none());
        let parameters = &complete_task["parameters"]["properties"];
        assert_eq!(
            parameters["outcome"],
            json!({"type":"string","enum":["answered","refused"]})
        );
        assert_eq!(parameters["fields"]["required"], json!([]));
        assert_eq!(
            parameters["fields"]["properties"]["place"]["required"],
            json!(["city", "country"])
        );
        assert!(
            complete_task["description"]
                .as_str()
                .expect("description")
                .contains("answered(answer, note, place), refused(reason)")
        );
    }

    #[test]
    fn history_starts_after_the_last_completion_and_pairs_tool_outputs() {
        let call = |id: &str, name: &str| json!({"type":"function_call","call_id":id,"name":name,"arguments":"{}"});
        let output = |id: &str| json!({"type":"function_call_output","call_id":id,"output":id});
        let thought = json!({"type":"reasoning","summary":[]});
        // As the store returns it: every model item by attempt, then every
        // tool output. The first task searched once, then completed and went
        // to the next task, which has made two searches.
        let history = vec![
            call("old", "docs/search"),
            call("done-1", "complete_task"),
            thought.clone(),
            call("new-1", "docs/search"),
            call("new-2", "docs/search"),
            output("old"),
            output("new-1"),
            output("new-2"),
        ];

        assert_eq!(
            super::current_task_history(history),
            vec![
                thought,
                call("new-1", "docs/search"),
                output("new-1"),
                call("new-2", "docs/search"),
                output("new-2"),
            ]
        );
    }

    #[test]
    fn completions_the_advertised_schema_allows_are_checked_per_outcome() {
        let workflow = workflow();
        let place = json!({"city":"Paris","country":"France"});

        // The merged schema lets a model omit an optional field or send another
        // outcome's field as null; neither is the model's mistake.
        assert!(accepts(
            &workflow,
            "answered",
            json!({"answer":"x","place":place})
        ));
        assert!(accepts(
            &workflow,
            "answered",
            json!({"answer":"x","place":place,"note":null,"reason":null})
        ));
        assert!(accepts(
            &workflow,
            "refused",
            json!({"reason":"no","note":null})
        ));

        assert!(!accepts(
            &workflow,
            "answered",
            json!({"answer":"x","place":place,"reason":"no"})
        ));
        assert!(!accepts(
            &workflow,
            "answered",
            json!({"answer":"x","place":{"city":"Paris"}})
        ));
        assert!(!accepts(&workflow, "answered", json!({"place":place})));
        assert!(!accepts(
            &workflow,
            "answered",
            json!({"answer":1,"place":place})
        ));
        assert!(!accepts(&workflow, "undeclared", json!({})));
        // A null field no outcome declares is unknown input, not another
        // outcome's field, so it still fails the closed schema.
        assert!(!accepts(
            &workflow,
            "answered",
            json!({"answer":"x","place":place,"typo":null})
        ));
    }

    #[test]
    fn parses_non_completion_function_calls() {
        assert_eq!(
            super::tool_call_from_item(
                &json!({"type":"function_call","call_id":"c1","name":"docs/search","arguments":"{\"query\":\"x\"}"})
            ),
            Some((
                "c1".to_owned(),
                "docs/search".to_owned(),
                json!({"query":"x"})
            )),
        );
        assert!(super::tool_call_from_item(&json!({"type":"function_call","call_id":"c1","name":"complete_task","arguments":{}})).is_none());
    }

    #[test]
    fn action_parser_keeps_completion_and_tool_calls_distinct() {
        let actions = [
            json!({"type":"function_call","call_id":"call-1","name":"docs/search","arguments":{}}),
            json!({"type":"function_call","call_id":"done-1","name":"complete_task","arguments":{"outcome":"ok","fields":{"answer":"x"}}}),
        ].iter().filter_map(super::action_from_item).count();
        assert_eq!(actions, 2);
    }
}
