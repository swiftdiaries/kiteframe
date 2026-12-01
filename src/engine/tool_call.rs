//! The one path from a persisted tool-call intent to its outcome.
//!
//! Every way of running an authorized call (first dispatch, a resolved
//! permission, a recovery retry) goes through here, so the rules "a call is
//! re-authorized, metered against the run's active-execution budget, and
//! always finished" are written once.
//!
//! Store errors are the only early exit that leaves an intent open: the
//! store could not be told the outcome, and startup recovery owns that row.
//! Every other failure is the call's outcome, so once it is recorded the
//! caller sees `Ok`.

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};

use super::{Engine, EngineError};
use crate::store::ActiveExecution;
use crate::{
    BoundTool, Capability, CatalogTool, FrameId, IdempotencyKey, NewPermissionRequest,
    PermissionRequestId, PolicyDecision, PolicyRequest, PolicyRevision, PostgresStore, RunId,
    SessionId, StoreError, ToolCall, ToolError, canonical_sha256,
};

const ACTIVE_EXECUTION_LIMIT_EXCEEDED: &str = "active_execution_limit_exceeded";

/// A tool-call intent that is persisted and has no outcome yet.
pub(super) struct OpenCall {
    pub session_id: SessionId,
    pub run_id: RunId,
    pub frame_id: FrameId,
    pub tool_call_id: uuid::Uuid,
    /// The frame revision the write that finishes this call must match.
    pub revision: u64,
    pub qualified_name: String,
    pub descriptor_digest: String,
    pub arguments: Value,
    pub idempotency_key: String,
    pub active_limit_millis: u64,
}

/// What a `NeedsPermission` decision means for a call.
pub(super) enum Approval {
    /// Nobody has been asked yet: park the call on a permission request.
    Ask { provider_call_id: String },
    /// A human approved this exact call. Policy is still re-evaluated, so a
    /// forbid added while the request waited overrides the approval.
    Granted,
}

/// How work run against the active-execution budget ended.
pub(super) enum Metered<T> {
    /// The run is no longer live, so the work never started.
    RunEnded,
    /// The budget was already spent, so the work never started.
    Exhausted,
    /// The work was cut off when the remaining budget ran out.
    TimedOut,
    Done {
        value: T,
        /// The work finished, and it used up the rest of the budget.
        exhausted: bool,
    },
}

/// Runs `work` inside one durable active-execution interval of the run and
/// cuts it off when the run's remaining budget runs out.
pub(super) async fn metered<T>(
    store: &PostgresStore,
    run_id: &RunId,
    limit_millis: u64,
    work: impl Future<Output = T>,
) -> Result<Metered<T>, StoreError> {
    if limit_millis == u64::MAX {
        return Ok(Metered::Done {
            value: work.await,
            exhausted: false,
        });
    }
    let remaining = match store
        .begin_active_execution(run_id.clone(), limit_millis)
        .await?
    {
        ActiveExecution::Started { remaining_millis } => remaining_millis,
        ActiveExecution::Exhausted => return Ok(Metered::Exhausted),
        ActiveExecution::RunEnded => return Ok(Metered::RunEnded),
    };
    let result = tokio::time::timeout(Duration::from_millis(remaining), work).await;
    let exhausted = store
        .finish_active_execution(run_id.clone(), limit_millis)
        .await?;
    Ok(match result {
        Ok(value) => Metered::Done { value, exhausted },
        Err(_) => Metered::TimedOut,
    })
}

pub(super) fn active_execution_limit_millis(limits: &BTreeMap<String, u64>) -> u64 {
    limits
        .get("active_execution_seconds")
        .copied()
        .unwrap_or(u64::MAX)
        .saturating_mul(1_000)
}

impl Engine {
    /// Evaluates session policy for an open call and carries out the decision.
    pub(super) async fn authorize_and_run(
        &self,
        call: OpenCall,
        capabilities: Vec<Capability>,
        approval: Approval,
    ) -> Result<(), EngineError> {
        let evaluated = self
            .evaluate_policy(PolicyRequest {
                session: call.session_id.clone(),
                qualified_name: call.qualified_name.clone(),
                descriptor_digest: call.descriptor_digest.clone(),
                capabilities,
                arguments: call.arguments.clone(),
            })
            .await;
        let (decision, policy_revision) = match evaluated {
            Ok(evaluated) => evaluated,
            Err(error) => {
                tracing::warn!(%error, tool_call_id = %call.tool_call_id, "session policy evaluation failed");
                let failed = failure(
                    "policy_evaluation_failed",
                    "Session policy could not be evaluated",
                );
                return self.finish(&call, Err(failed)).await;
            }
        };
        match (decision, approval) {
            (PolicyDecision::Forbid { .. }, _) => {
                let denied = failure("policy_denied", "Tool invocation denied by session policy");
                self.finish(&call, Err(denied)).await
            }
            (PolicyDecision::Allow, _) | (PolicyDecision::NeedsPermission, Approval::Granted) => {
                self.run_authorized(call, policy_revision).await
            }
            (PolicyDecision::NeedsPermission, Approval::Ask { provider_call_id }) => {
                self.ask_permission(call, provider_call_id, policy_revision)
                    .await
            }
        }
    }

    async fn ask_permission(
        &self,
        call: OpenCall,
        provider_call_id: String,
        policy_revision: PolicyRevision,
    ) -> Result<(), EngineError> {
        let input_digest = match canonical_sha256(&call.arguments) {
            Ok(digest) => digest,
            Err(error) => {
                return self
                    .finish(&call, Err(invalid_tool_call(&error.to_string())))
                    .await;
            }
        };
        self.store
            .create_permission_request(
                call.frame_id,
                call.revision,
                NewPermissionRequest {
                    id: PermissionRequestId::new(uuid::Uuid::now_v7()),
                    provider_call_id,
                    qualified_tool: call.qualified_name,
                    descriptor_digest: call.descriptor_digest,
                    input_digest,
                    policy_revision,
                },
            )
            .await?;
        Ok(())
    }

    async fn run_authorized(
        &self,
        call: OpenCall,
        policy_revision: PolicyRevision,
    ) -> Result<(), EngineError> {
        let tool = match self.tools.bound_tool(
            call.session_id.clone(),
            &call.qualified_name,
            &call.descriptor_digest,
        ) {
            Ok(tool) => tool,
            Err(ToolError::ToolContractChanged { .. } | ToolError::UnknownTool(_)) => {
                return self
                    .finish(&call, Err(json!({"code":"tool_contract_changed"})))
                    .await;
            }
            Err(error) => {
                tracing::warn!(%error, tool_call_id = %call.tool_call_id, "tool could not be reached");
                let unavailable = failure("tool_unavailable", "Tool could not be reached");
                return self.finish(&call, Err(unavailable)).await;
            }
        };
        self.invoke_bound(call, tool, policy_revision).await
    }

    /// Invokes an already-authorized call on its resolved tool and records
    /// how it ended.
    pub(super) async fn invoke_bound(
        &self,
        call: OpenCall,
        tool: Arc<dyn BoundTool>,
        policy_revision: PolicyRevision,
    ) -> Result<(), EngineError> {
        let invocation = match invocation(&call, tool.descriptor(), policy_revision) {
            Ok(invocation) => invocation,
            Err(message) => return self.finish(&call, Err(invalid_tool_call(&message))).await,
        };
        let metered = metered(
            &self.store,
            &call.run_id,
            call.active_limit_millis,
            tool.invoke(invocation),
        )
        .await?;
        let exhausted = match metered {
            Metered::RunEnded => {
                let ended = failure("run_ended", "The run ended before the tool call started");
                return self.finish(&call, Err(ended)).await;
            }
            Metered::Exhausted => {
                self.finish(&call, Err(json!({"code": ACTIVE_EXECUTION_LIMIT_EXCEEDED})))
                    .await?;
                true
            }
            Metered::TimedOut => {
                self.store
                    .mark_tool_call_outcome_unknown(call.frame_id, call.tool_call_id, call.revision)
                    .await?;
                return Ok(());
            }
            Metered::Done { value, exhausted } => {
                let outcome = value.map_err(|error| failure("tool_failed", &error.to_string()));
                self.finish(&call, outcome).await?;
                exhausted
            }
        };
        if exhausted {
            self.fail_active_execution_limit(call.frame_id, call.revision + 1)
                .await?;
        }
        Ok(())
    }

    pub(super) async fn fail_active_execution_limit(
        &self,
        frame_id: FrameId,
        revision: u64,
    ) -> Result<(), EngineError> {
        self.store
            .fail_frame_with_code(frame_id, revision, ACTIVE_EXECUTION_LIMIT_EXCEEDED)
            .await?;
        Ok(())
    }

    pub(super) async fn finish(
        &self,
        call: &OpenCall,
        outcome: Result<Value, Value>,
    ) -> Result<(), EngineError> {
        self.store
            .finish_tool_call(
                call.frame_id.clone(),
                call.tool_call_id,
                call.revision,
                outcome,
            )
            .await?;
        Ok(())
    }
}

fn invocation(
    call: &OpenCall,
    tool: &CatalogTool,
    policy_revision: PolicyRevision,
) -> Result<ToolCall, String> {
    let idempotency_key =
        IdempotencyKey::new(call.idempotency_key.clone()).map_err(|error| error.to_string())?;
    ToolCall::new(
        call.session_id.clone(),
        call.run_id.clone(),
        call.frame_id.clone(),
        policy_revision,
        tool,
        call.arguments.clone(),
        idempotency_key,
    )
    .map_err(|error| error.to_string())
}

fn invalid_tool_call(message: &str) -> Value {
    failure("invalid_tool_call", message)
}

fn failure(code: &str, message: &str) -> Value {
    json!({"code": code, "message": message})
}
