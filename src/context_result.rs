use std::sync::Arc;

#[cfg(feature = "test-support")]
use std::sync::atomic::{AtomicBool, Ordering};

use crate::{
    AgentCommandState, AgentCommandView, AgentKernel, ClaimAgentCommand, CompleteAgentCommand,
    IdempotencyKey, KernelCommandPayload, RuntimeEvent, StoreError,
    store::context_result::ContextResultDispatch,
};

const CONTEXT_RESULT_CLAIMANT: &str = "context-result-dispatcher";

/// Bounded startup recovery result for receipt handoffs committed before the
/// ordinary kernel transition completed.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ContextResultRecoveryReport {
    pub resumed: u64,
}

#[cfg(feature = "test-support")]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[doc(hidden)]
pub enum ContextResultDispatcherTestFaultPoint {
    AfterClaim,
}

#[cfg(feature = "test-support")]
#[doc(hidden)]
pub struct ContextResultDispatcherTestFault {
    pending: AtomicBool,
}

#[cfg(feature = "test-support")]
impl ContextResultDispatcherTestFault {
    #[must_use]
    pub const fn new(_point: ContextResultDispatcherTestFaultPoint) -> Self {
        Self {
            pending: AtomicBool::new(true),
        }
    }

    fn fail(&self, point: ContextResultDispatcherTestFaultPoint) -> Result<(), StoreError> {
        if self.pending.swap(false, Ordering::AcqRel) {
            return Err(StoreError::InvalidData(format!(
                "injected context-result dispatcher fault at {point:?}"
            )));
        }
        Ok(())
    }
}

/// Advances a pinned context receipt through the normal agent-command kernel
/// path.  A connector cannot invoke this directly: receipt persistence has
/// already authenticated and pinned its reservation before this dispatcher is
/// given an artifact identity.
#[derive(Clone)]
pub struct ContextResultDispatcher {
    kernel: Arc<AgentKernel>,
    #[cfg(feature = "test-support")]
    test_fault: Option<Arc<ContextResultDispatcherTestFault>>,
}

impl ContextResultDispatcher {
    #[must_use]
    pub fn new(kernel: Arc<AgentKernel>) -> Self {
        Self {
            kernel,
            #[cfg(feature = "test-support")]
            test_fault: None,
        }
    }

    #[cfg(feature = "test-support")]
    #[doc(hidden)]
    #[must_use]
    pub fn with_test_fault(mut self, fault: Arc<ContextResultDispatcherTestFault>) -> Self {
        self.test_fault = Some(fault);
        self
    }

    /// Advance one committed artifact handoff. Replays are stable because both
    /// claim and completion keys derive solely from the immutable artifact id.
    pub async fn dispatch_artifact(&self, artifact_id: uuid::Uuid) -> Result<(), StoreError> {
        let dispatch = self
            .kernel
            .store()
            .context_result_dispatch_for_artifact(artifact_id)
            .await?;
        self.resume(dispatch).await
    }

    /// Reopens committed, unfinished receipt handoffs without replaying a
    /// connector request or loading artifact content.
    pub async fn recover(&self, limit: i64) -> Result<ContextResultRecoveryReport, StoreError> {
        self.recover_scoped(None, limit).await
    }

    #[cfg(feature = "test-support")]
    #[doc(hidden)]
    pub async fn recover_for_task(
        &self,
        task_id: &crate::UserTaskId,
        limit: i64,
    ) -> Result<ContextResultRecoveryReport, StoreError> {
        self.recover_scoped(Some(task_id), limit).await
    }

    async fn recover_scoped(
        &self,
        task_id: Option<&crate::UserTaskId>,
        limit: i64,
    ) -> Result<ContextResultRecoveryReport, StoreError> {
        if limit <= 0 {
            return Ok(ContextResultRecoveryReport::default());
        }
        #[cfg(feature = "test-support")]
        let dispatches = match task_id {
            Some(task_id) => {
                self.kernel
                    .store()
                    .recover_context_result_dispatches_for_task(task_id, limit)
                    .await?
            }
            None => {
                self.kernel
                    .store()
                    .recover_context_result_dispatches(limit)
                    .await?
            }
        };
        #[cfg(not(feature = "test-support"))]
        let dispatches = {
            if task_id.is_some() {
                return Err(StoreError::InvalidData(
                    "context-result recovery scope is unavailable".to_owned(),
                ));
            }
            self.kernel
                .store()
                .recover_context_result_dispatches(limit)
                .await?
        };
        let mut report = ContextResultRecoveryReport::default();
        for dispatch in dispatches {
            self.resume(dispatch).await?;
            report.resumed = report.resumed.checked_add(1).ok_or_else(|| {
                StoreError::InvalidData("context-result recovery count overflowed".to_owned())
            })?;
        }
        Ok(report)
    }

    async fn resume(&self, dispatch: ContextResultDispatch) -> Result<(), StoreError> {
        let claimed = match self
            .kernel
            .store()
            .claim_context_result_command(
                ClaimAgentCommand {
                    session_id: dispatch.session_id.clone(),
                    task_id: dispatch.task_id.clone(),
                    command_id: dispatch.command_id.clone(),
                    expected_command_revision: dispatch.expected_command_revision,
                    claimant: CONTEXT_RESULT_CLAIMANT.to_owned(),
                    idempotency_key: idempotency_key(&format!(
                        "context-result-claim:{}",
                        dispatch.artifact_id
                    ))?,
                },
                dispatch.expected_task_revision,
            )
            .await
        {
            Ok(claimed) => claimed,
            Err(StoreError::RevisionConflict | StoreError::AgentTaskAlreadyTerminal) => {
                return self.audit_late(dispatch).await;
            }
            Err(error) => return Err(error),
        };
        if !matches!(claimed.payload, KernelCommandPayload::RequestContext(_))
            || claimed.key != dispatch.command_key
        {
            return Err(StoreError::RevisionConflict);
        }
        #[cfg(feature = "test-support")]
        self.fail_test_fault(ContextResultDispatcherTestFaultPoint::AfterClaim)?;
        let completion = completion_for_dispatch(&dispatch, &claimed)?;
        match self
            .kernel
            .complete_command(&dispatch.task_owner, completion.clone())
            .await
        {
            Ok(_) => {
                self.kernel
                    .store()
                    .complete_context_result_dispatch(dispatch.dispatch_id)
                    .await
            }
            Err(StoreError::RevisionConflict | StoreError::AgentTaskAlreadyTerminal) => {
                self.kernel
                    .store()
                    .audit_late_agent_command_completion(&dispatch.task_owner, &completion)
                    .await?;
                self.kernel
                    .store()
                    .late_context_result_dispatch(dispatch.dispatch_id)
                    .await
            }
            Err(error) => Err(error),
        }
    }

    async fn audit_late(&self, dispatch: ContextResultDispatch) -> Result<(), StoreError> {
        let context = self
            .kernel
            .store()
            .load_agent_command_context(
                dispatch.session_id.clone(),
                dispatch.task_id.clone(),
                dispatch.command_id.clone(),
            )
            .await?;
        if !matches!(
            context.command.payload,
            KernelCommandPayload::RequestContext(_)
        ) || context.command.key != dispatch.command_key
            || context.command.state != AgentCommandState::Cancelled
        {
            self.kernel
                .store()
                .late_context_result_dispatch(dispatch.dispatch_id)
                .await?;
            return Ok(());
        }
        let completion = completion_for_dispatch(&dispatch, &context.command)?;
        self.kernel
            .store()
            .audit_late_agent_command_completion(&dispatch.task_owner, &completion)
            .await?;
        self.kernel
            .store()
            .late_context_result_dispatch(dispatch.dispatch_id)
            .await
    }

    #[cfg(feature = "test-support")]
    fn fail_test_fault(
        &self,
        point: ContextResultDispatcherTestFaultPoint,
    ) -> Result<(), StoreError> {
        self.test_fault
            .as_ref()
            .map_or(Ok(()), |fault| fault.fail(point))
    }
}

fn completion_for_dispatch(
    dispatch: &ContextResultDispatch,
    command: &AgentCommandView,
) -> Result<CompleteAgentCommand, StoreError> {
    let expected_command_revision = match command.state {
        AgentCommandState::Claimed => command.revision,
        AgentCommandState::Completed | AgentCommandState::Cancelled => {
            command.revision.checked_sub(1).ok_or_else(|| {
                StoreError::InvalidData("context-result command revision is malformed".to_owned())
            })?
        }
        AgentCommandState::Pending | AgentCommandState::Failed => {
            return Err(StoreError::RevisionConflict);
        }
    };
    Ok(CompleteAgentCommand {
        session_id: dispatch.session_id.clone(),
        task_id: dispatch.task_id.clone(),
        command_id: dispatch.command_id.clone(),
        expected_command_revision,
        idempotency_key: idempotency_key(&format!("context-result:{}", dispatch.artifact_id))?,
        event: RuntimeEvent::ContextResolved {
            event_id: format!("context-resolved:{}", dispatch.artifact_id),
            command_key: dispatch.command_key.clone(),
            evidence_ids: Vec::new(),
        },
    })
}

fn idempotency_key(value: &str) -> Result<IdempotencyKey, StoreError> {
    IdempotencyKey::new(value)
        .map_err(|error| StoreError::AgentTransitionInvalid(error.to_string()))
}
