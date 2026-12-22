use std::sync::Arc;

use crate::harness::{HarnessApprovalBroker, HarnessRegistry, HarnessRouteTable, HarnessTransport};
use crate::{
    AcceptedUserTask, AgentCommandContext, AgentCommandDispatcher, AgentCommandState,
    AgentExecutionView, AgentRecoveryReport, CancelUserTask, CompleteAgentCommand,
    DenyContextArtifactContentLoader, FailAgentCommand, GoalPhase, KernelCommand,
    KernelCommandPayload, OperationalStatus, PauseUserTask, PolicyRevision, PostgresStore,
    PrincipalId, ResumeUserTask, RuntimeCeilings, RuntimeEvent, RuntimeTransition, StartAgent,
    StoreError, TaskLifecycle, validate_transition,
};

use super::{
    AgentRuntime, KiteAgentRuntime, RuntimeHandle, RuntimeStart, principal_resumed_event_id,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AgentLifecycleAction {
    Start,
    CompleteGoal,
    BlockGoal,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AgentPolicyDecision {
    pub allowed: bool,
    pub policy_revision: PolicyRevision,
    pub reason_code: String,
}

#[async_trait::async_trait]
pub trait AgentLifecycleAuthorizer: Send + Sync {
    async fn authorize(
        &self,
        principal: &PrincipalId,
        task: &AcceptedUserTask,
        action: AgentLifecycleAction,
    ) -> Result<AgentPolicyDecision, StoreError>;
}

pub struct TaskOwnerAuthorizer {
    store: Arc<PostgresStore>,
}

impl TaskOwnerAuthorizer {
    #[must_use]
    pub fn new(store: Arc<PostgresStore>) -> Self {
        Self { store }
    }
}

#[async_trait::async_trait]
impl AgentLifecycleAuthorizer for TaskOwnerAuthorizer {
    async fn authorize(
        &self,
        principal: &PrincipalId,
        task: &AcceptedUserTask,
        _action: AgentLifecycleAction,
    ) -> Result<AgentPolicyDecision, StoreError> {
        Ok(AgentPolicyDecision {
            allowed: principal == &task.principal,
            policy_revision: self.store.policy_revision(task.session_id.clone()).await?,
            reason_code: "authenticated_task_owner".to_owned(),
        })
    }
}

pub struct AgentKernel {
    store: Arc<PostgresStore>,
    runtime: Arc<dyn AgentRuntime>,
    authorizer: Arc<dyn AgentLifecycleAuthorizer>,
    ceilings: RuntimeCeilings,
    #[cfg(feature = "test-support")]
    completion_probe_hook: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl AgentKernel {
    #[must_use]
    pub fn new(store: Arc<PostgresStore>, authorizer: Arc<dyn AgentLifecycleAuthorizer>) -> Self {
        let ceilings = *store.agent_runtime_ceilings();
        Self::with_runtime(store, Arc::new(KiteAgentRuntime::new(ceilings)), authorizer)
    }

    #[cfg(feature = "test-support")]
    #[doc(hidden)]
    #[must_use]
    pub fn with_test_runtime(
        store: Arc<PostgresStore>,
        runtime: Arc<dyn AgentRuntime>,
        authorizer: Arc<dyn AgentLifecycleAuthorizer>,
    ) -> Self {
        Self::with_runtime(store, runtime, authorizer)
    }

    fn with_runtime(
        store: Arc<PostgresStore>,
        runtime: Arc<dyn AgentRuntime>,
        authorizer: Arc<dyn AgentLifecycleAuthorizer>,
    ) -> Self {
        let ceilings = *store.agent_runtime_ceilings();
        Self {
            store,
            runtime,
            authorizer,
            ceilings,
            #[cfg(feature = "test-support")]
            completion_probe_hook: None,
        }
    }

    #[cfg(feature = "test-support")]
    // This hook exists only for deterministic concurrency tests. Production
    // builds do not compile the field, setter, or call site.
    #[doc(hidden)]
    pub fn set_completion_probe_hook<F>(&mut self, hook: F)
    where
        F: Fn() + Send + Sync + 'static,
    {
        self.completion_probe_hook = Some(Arc::new(hook));
    }

    pub(crate) fn store(&self) -> &PostgresStore {
        &self.store
    }

    pub(crate) fn store_arc(&self) -> Arc<PostgresStore> {
        self.store.clone()
    }

    pub async fn start_agent(
        &self,
        principal: &PrincipalId,
        request: StartAgent,
    ) -> Result<AgentExecutionView, StoreError> {
        if let Some(replay) = self.store.replay_agent_start(principal, &request).await? {
            return Ok(replay);
        }
        let seed = self
            .store
            .load_agent_start_seed(request.session_id.clone(), request.task_id.clone())
            .await?;
        if seed.execution.runtime.is_some() {
            if let Some(replay) = self.store.replay_agent_start(principal, &request).await? {
                return Ok(replay);
            }
            return Err(StoreError::AgentTaskAlreadyTerminal);
        }
        self.runtime
            .validate_agent(&seed.definition)
            .map_err(|error| StoreError::AgentTransitionInvalid(error.to_string()))?;
        let policy = self
            .authorizer
            .authorize(principal, &seed.execution.task, AgentLifecycleAction::Start)
            .await?;
        if !policy.allowed {
            return Err(StoreError::AgentTransitionInvalid(
                "current policy denied agent start".into(),
            ));
        }
        let transition = self
            .runtime
            .start(RuntimeStart {
                execution: &seed.execution,
                definition: &seed.definition,
            })
            .map_err(|error| StoreError::AgentTransitionInvalid(error.to_string()))?;
        validate_transition(&transition, &seed.execution, &self.ceilings)
            .map_err(|error| StoreError::AgentTransitionInvalid(error.to_string()))?;
        self.store
            .commit_agent_start(crate::AgentStartCommit {
                principal,
                request: &request,
                frozen_definition_id: seed.execution.task.definition.id,
                frozen_definition_hash: &seed.execution.task.definition.definition_hash,
                policy: &policy,
                transition: &transition,
                ceilings: &self.ceilings,
            })
            .await
    }

    /// Commits the transition a claimed command's event produces; an exact repeat returns the recorded result, and a stale command, invalid transition or denied goal policy is an error.
    pub async fn complete_command(
        &self,
        principal: &PrincipalId,
        request: CompleteAgentCommand,
    ) -> Result<AgentExecutionView, StoreError> {
        match self.propose_completion(principal, request).await? {
            CommandCompletion::Replayed(view) => Ok(*view),
            CommandCompletion::Proposed(proposed) => {
                self.authorize_and_commit(principal, proposed).await
            }
        }
    }

    /// Fails a claimed command with a code; returns `AgentTransitionInvalid` for a code that is empty or over 128 bytes, or when the runtime does not answer with exactly one `FailTask`.
    pub async fn fail_command(
        &self,
        principal: &PrincipalId,
        request: FailAgentCommand,
    ) -> Result<AgentExecutionView, StoreError> {
        if request.code.is_empty() || request.code.len() > 128 {
            return Err(StoreError::AgentTransitionInvalid(
                "command failure code is invalid".to_owned(),
            ));
        }
        let context = self
            .store
            .load_agent_command_context(
                request.session_id.clone(),
                request.task_id.clone(),
                request.command_id.clone(),
            )
            .await?;
        let completion = CompleteAgentCommand {
            session_id: request.session_id,
            task_id: request.task_id,
            command_id: request.command_id.clone(),
            expected_command_revision: request.expected_command_revision,
            idempotency_key: request.idempotency_key.clone(),
            event: RuntimeEvent::CommandFailed {
                event_id: format!(
                    "command-failed:{}:{}",
                    request.command_id.as_uuid(),
                    request.idempotency_key.as_str()
                ),
                command_key: context.command.key,
                code: request.code,
            },
        };
        let proposed = match self.propose_completion(principal, completion).await? {
            CommandCompletion::Replayed(view) => return Ok(*view),
            CommandCompletion::Proposed(proposed) => proposed,
        };
        if !matches!(
            proposed.transition.commands.as_slice(),
            [KernelCommand {
                payload: KernelCommandPayload::FailTask(_),
                ..
            }]
        ) {
            return Err(StoreError::AgentTransitionInvalid(
                "command failure must produce exactly one FailTask".to_owned(),
            ));
        }
        self.authorize_and_commit(principal, proposed).await
    }

    async fn propose_completion(
        &self,
        principal: &PrincipalId,
        request: CompleteAgentCommand,
    ) -> Result<CommandCompletion, StoreError> {
        if let Some(replay) = self
            .store
            .replay_agent_command_completion(principal, &request)
            .await?
        {
            return Ok(CommandCompletion::Replayed(Box::new(replay)));
        }
        #[cfg(feature = "test-support")]
        if let Some(hook) = &self.completion_probe_hook {
            hook();
        }
        let context = self
            .store
            .load_agent_command_context(
                request.session_id.clone(),
                request.task_id.clone(),
                request.command_id.clone(),
            )
            .await?;
        let stale_context_error = if context.execution.goal_phase == GoalPhase::Complete {
            Some(StoreError::GoalAlreadyTerminal)
        } else if context.execution.lifecycle != TaskLifecycle::Running
            || context.execution.operational_status == OperationalStatus::Finished
        {
            Some(StoreError::AgentTaskAlreadyTerminal)
        } else if context.command.state != AgentCommandState::Claimed {
            Some(StoreError::RevisionConflict)
        } else {
            None
        };
        if let Some(error) = stale_context_error {
            // The initial read-only receipt probe can race a winning completion.
            // Once context exposes terminal or consumed state, the winner is
            // committed and its receipt is visible, so resolve exact replay or
            // conflict before returning the context-derived error.
            if let Some(replay) = self
                .store
                .replay_agent_command_completion(principal, &request)
                .await?
            {
                return Ok(CommandCompletion::Replayed(Box::new(replay)));
            }
            return Err(error);
        }
        if request.event.command_key() != Some(&context.command.key) {
            return Err(StoreError::AgentTransitionInvalid(
                "event command key does not match persisted command".to_owned(),
            ));
        }
        let transition = self
            .runtime
            .handle(RuntimeHandle {
                execution: &context.execution,
                definition: &context.definition,
                event: &request.event,
            })
            .map_err(|error| StoreError::AgentTransitionInvalid(error.to_string()))?;
        validate_transition(&transition, &context.execution, &self.ceilings)
            .map_err(|error| StoreError::AgentTransitionInvalid(error.to_string()))?;
        Ok(CommandCompletion::Proposed(Box::new(ProposedCompletion {
            request,
            context,
            transition,
        })))
    }

    async fn authorize_and_commit(
        &self,
        principal: &PrincipalId,
        proposed: Box<ProposedCompletion>,
    ) -> Result<AgentExecutionView, StoreError> {
        let ProposedCompletion {
            request,
            context,
            transition,
        } = *proposed;
        let policy = match transition.commands.as_slice() {
            [
                KernelCommand {
                    payload: KernelCommandPayload::CompleteGoal(_),
                    ..
                },
            ] => Some(
                self.authorizer
                    .authorize(
                        principal,
                        &context.execution.task,
                        AgentLifecycleAction::CompleteGoal,
                    )
                    .await?,
            ),
            [
                KernelCommand {
                    payload: KernelCommandPayload::BlockGoal(_),
                    ..
                },
            ] => Some(
                self.authorizer
                    .authorize(
                        principal,
                        &context.execution.task,
                        AgentLifecycleAction::BlockGoal,
                    )
                    .await?,
            ),
            _ => None,
        };
        if policy.as_ref().is_some_and(|decision| !decision.allowed) {
            return Err(StoreError::AgentTransitionInvalid(
                "current policy denied goal transition".to_owned(),
            ));
        }
        self.store
            .commit_agent_command_transition(
                principal,
                &request,
                &transition,
                policy.as_ref(),
                &self.ceilings,
            )
            .await
    }

    pub async fn recover(&self, limit: i64) -> Result<AgentRecoveryReport, StoreError> {
        self.store.recover_agent_commands(limit).await
    }

    pub async fn pause_task(
        &self,
        principal: &PrincipalId,
        request: PauseUserTask,
    ) -> Result<AgentExecutionView, StoreError> {
        self.store.pause_user_task(principal, request).await
    }

    pub async fn resume_task(
        &self,
        principal: &PrincipalId,
        request: ResumeUserTask,
    ) -> Result<AgentExecutionView, StoreError> {
        self.store
            .authenticate_agent_task_owner(principal, &request.session_id, &request.task_id)
            .await?;
        let execution = self
            .store
            .get_agent_execution(request.session_id.clone(), request.task_id.clone())
            .await?;
        let transition = if execution.goal_phase == GoalPhase::Blocked {
            let seed = self
                .store
                .load_agent_start_seed(request.session_id.clone(), request.task_id.clone())
                .await?;
            let event = RuntimeEvent::PrincipalResumed {
                event_id: principal_resumed_event_id(&request.task_id, &request.idempotency_key),
            };
            let transition = self
                .runtime
                .handle(RuntimeHandle {
                    execution: &execution,
                    definition: &seed.definition,
                    event: &event,
                })
                .map_err(|error| StoreError::AgentTransitionInvalid(error.to_string()))?;
            validate_transition(&transition, &execution, &self.ceilings)
                .map_err(|error| StoreError::AgentTransitionInvalid(error.to_string()))?;
            Some(transition)
        } else {
            None
        };
        self.store
            .resume_user_task(principal, request, transition.as_ref(), &self.ceilings)
            .await
    }

    pub async fn cancel_task(
        &self,
        principal: &PrincipalId,
        request: CancelUserTask,
    ) -> Result<AgentExecutionView, StoreError> {
        self.store.cancel_user_task(principal, request).await
    }

    #[must_use]
    pub fn with_harness_registry(
        self: Arc<Self>,
        registry: Arc<HarnessRegistry>,
        approvals: Arc<dyn HarnessApprovalBroker>,
    ) -> AgentCommandDispatcher {
        let builtin = registry
            .sole_profile_id_for_transport(HarnessTransport::Builtin)
            .expect("one built-in harness profile must be registered");
        self.with_harness_registry_routes(
            registry,
            approvals,
            HarnessRouteTable::new(builtin.clone(), builtin),
        )
    }

    #[must_use]
    pub fn with_harness_registry_routes(
        self: Arc<Self>,
        registry: Arc<HarnessRegistry>,
        approvals: Arc<dyn HarnessApprovalBroker>,
        routes: HarnessRouteTable,
    ) -> AgentCommandDispatcher {
        AgentCommandDispatcher::new(
            self,
            registry,
            approvals,
            routes,
            Arc::new(DenyContextArtifactContentLoader),
        )
    }
}

/// Both variants are boxed: held inline, they grow every future that awaits a completion, and the Slice 4 release gate overflowed its test thread's stack.
enum CommandCompletion {
    Replayed(Box<AgentExecutionView>),
    Proposed(Box<ProposedCompletion>),
}

/// Keeps a request with the context it was checked against and the transition the runtime returned for it, so the commit cannot pair one with another's. Code outside this file cannot build one; inside it, only `propose_completion` does.
struct ProposedCompletion {
    request: CompleteAgentCommand,
    context: AgentCommandContext,
    transition: RuntimeTransition,
}
