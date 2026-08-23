use std::sync::Arc;

#[cfg(feature = "test-support")]
use std::{
    collections::BTreeSet,
    sync::{Mutex, atomic::AtomicBool},
};

use serde_json::Value;

use crate::{
    AcceptedSemanticEvent, AgentCommandId, AgentCommandState, AgentCommandView, AgentKernel,
    ClaimAgentCommand, CompleteAgentCommand, ConnectorEventReceipt, IdempotencyKey,
    KernelCommandPayload, PrincipalId, ReceiveConnectorEvent, RuntimeEvent, SessionId, StoreError,
    UserTaskId,
};

const EVENT_WAIT_CLAIMANT: &str = "event-wait-dispatcher";

/// One kernel-owned reservation of an accepted semantic event for a durable
/// `WaitForEvent` command. It is intentionally opaque to connectors: only
/// the kernel turns this record into a task transition.
#[derive(Clone, Debug)]
pub(crate) struct MatchedEventWait {
    pub session_id: SessionId,
    pub task_id: UserTaskId,
    pub command_id: AgentCommandId,
    pub expected_command_revision: u64,
    pub task_owner: PrincipalId,
    pub command_key: crate::RuntimeCommandKey,
    pub event_type: String,
    pub data: Value,
    pub event_id: String,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
/// Bounded recovery result for matches that were durably reserved before a
/// process boundary but had not yet completed their kernel transition.
pub struct EventWaitRecoveryReport {
    pub resumed: u64,
}

#[cfg(feature = "test-support")]
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
#[doc(hidden)]
pub enum EventWaitDispatcherTestBarrierPoint {
    AfterReservation,
}

#[cfg(feature = "test-support")]
#[doc(hidden)]
pub struct EventWaitDispatcherTestBarrier {
    point: EventWaitDispatcherTestBarrierPoint,
    entered: AtomicBool,
    released: AtomicBool,
    entered_notify: tokio::sync::Notify,
    release_notify: tokio::sync::Notify,
}

#[cfg(feature = "test-support")]
impl EventWaitDispatcherTestBarrier {
    #[must_use]
    pub fn new(point: EventWaitDispatcherTestBarrierPoint) -> Self {
        Self {
            point,
            entered: AtomicBool::new(false),
            released: AtomicBool::new(false),
            entered_notify: tokio::sync::Notify::new(),
            release_notify: tokio::sync::Notify::new(),
        }
    }

    pub async fn wait_until_entered(&self) {
        while !self.entered.load(std::sync::atomic::Ordering::Acquire) {
            self.entered_notify.notified().await;
        }
    }

    pub fn release(&self) {
        self.released
            .store(true, std::sync::atomic::Ordering::Release);
        self.release_notify.notify_waiters();
    }

    async fn pause(&self, point: EventWaitDispatcherTestBarrierPoint) {
        if self.point != point {
            return;
        }
        self.entered
            .store(true, std::sync::atomic::Ordering::Release);
        self.entered_notify.notify_waiters();
        while !self.released.load(std::sync::atomic::Ordering::Acquire) {
            self.release_notify.notified().await;
        }
    }
}

#[cfg(feature = "test-support")]
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
#[doc(hidden)]
pub enum EventWaitDispatcherTestFaultPoint {
    AfterReservation,
    AfterClaim,
}

#[cfg(feature = "test-support")]
#[doc(hidden)]
pub struct EventWaitDispatcherTestFault {
    pending: Mutex<BTreeSet<EventWaitDispatcherTestFaultPoint>>,
    fired: Mutex<BTreeSet<EventWaitDispatcherTestFaultPoint>>,
}

#[cfg(feature = "test-support")]
impl EventWaitDispatcherTestFault {
    #[must_use]
    pub fn new(point: EventWaitDispatcherTestFaultPoint) -> Self {
        Self {
            pending: Mutex::new([point].into_iter().collect()),
            fired: Mutex::new(BTreeSet::new()),
        }
    }

    #[must_use]
    pub fn fired(&self, point: EventWaitDispatcherTestFaultPoint) -> bool {
        self.fired
            .lock()
            .expect("event wait test fault lock is not poisoned")
            .contains(&point)
    }

    fn fail(&self, point: EventWaitDispatcherTestFaultPoint) -> Result<(), StoreError> {
        if !self
            .pending
            .lock()
            .expect("event wait test fault lock is not poisoned")
            .remove(&point)
        {
            return Ok(());
        }
        self.fired
            .lock()
            .expect("event wait test fault lock is not poisoned")
            .insert(point);
        Err(StoreError::InvalidData(format!(
            "injected event-wait dispatcher fault at {point:?}"
        )))
    }
}

/// Dedicated kernel path for semantic-event receipt and durable wait resume.
///
/// Harness dispatch remains limited to harness commands. A connector can only
/// offer an event; the store selects at most one already-registered wait, then
/// the kernel advances that task through its normal command/revision checks.
#[derive(Clone)]
pub struct EventWaitDispatcher {
    kernel: Arc<AgentKernel>,
    #[cfg(feature = "test-support")]
    test_barrier: Option<Arc<EventWaitDispatcherTestBarrier>>,
    #[cfg(feature = "test-support")]
    test_fault: Option<Arc<EventWaitDispatcherTestFault>>,
}

impl EventWaitDispatcher {
    #[must_use]
    pub fn new(kernel: Arc<AgentKernel>) -> Self {
        Self {
            kernel,
            #[cfg(feature = "test-support")]
            test_barrier: None,
            #[cfg(feature = "test-support")]
            test_fault: None,
        }
    }

    #[cfg(feature = "test-support")]
    #[doc(hidden)]
    #[must_use]
    pub fn with_test_barrier(mut self, barrier: Arc<EventWaitDispatcherTestBarrier>) -> Self {
        self.test_barrier = Some(barrier);
        self
    }

    #[cfg(feature = "test-support")]
    #[doc(hidden)]
    #[must_use]
    pub fn with_test_fault(mut self, fault: Arc<EventWaitDispatcherTestFault>) -> Self {
        self.test_fault = Some(fault);
        self
    }

    pub async fn receive(
        &self,
        connector: &PrincipalId,
        request: &ReceiveConnectorEvent,
    ) -> Result<ConnectorEventReceipt, StoreError> {
        let receipt = self
            .kernel
            .store()
            .receive_connector_event(connector, request)
            .await?;
        if let ConnectorEventReceipt::Accepted(accepted) = &receipt
            && let Some(wait) = self.kernel.store().match_event_wait(accepted).await?
        {
            #[cfg(feature = "test-support")]
            {
                self.pause_test_barrier(EventWaitDispatcherTestBarrierPoint::AfterReservation)
                    .await;
                self.fail_test_fault(EventWaitDispatcherTestFaultPoint::AfterReservation)?;
            }
            self.resume(wait).await?;
        }
        Ok(receipt)
    }

    /// Reopens only committed reservations. It never replays a connector
    /// delivery: the immutable accepted semantic event supplies the original
    /// event identity and normalized data to the ordinary kernel path.
    pub async fn recover(&self, limit: i64) -> Result<EventWaitRecoveryReport, StoreError> {
        if limit <= 0 {
            return Ok(EventWaitRecoveryReport::default());
        }
        let waits = self
            .kernel
            .store()
            .recover_matched_event_waits(limit)
            .await?;
        let mut report = EventWaitRecoveryReport::default();
        for wait in waits {
            self.resume(wait).await?;
            report.resumed = report.resumed.checked_add(1).ok_or_else(|| {
                StoreError::InvalidData("event-wait recovery count overflowed".to_owned())
            })?;
        }
        Ok(report)
    }

    async fn resume(&self, wait: MatchedEventWait) -> Result<(), StoreError> {
        let claimed = match self
            .kernel
            .store()
            .claim_agent_command(ClaimAgentCommand {
                session_id: wait.session_id.clone(),
                task_id: wait.task_id.clone(),
                command_id: wait.command_id.clone(),
                expected_command_revision: wait.expected_command_revision,
                claimant: EVENT_WAIT_CLAIMANT.to_owned(),
                idempotency_key: idempotency_key(&format!(
                    "{EVENT_WAIT_CLAIMANT}:{}",
                    wait.event_id
                ))?,
            })
            .await
        {
            Ok(claimed) => claimed,
            Err(StoreError::RevisionConflict | StoreError::AgentTaskAlreadyTerminal) => {
                return self.audit_cancelled_event(wait).await;
            }
            Err(error) => return Err(error),
        };
        if !matches!(claimed.payload, KernelCommandPayload::WaitForEvent(_))
            || claimed.key != wait.command_key
        {
            return Err(StoreError::RevisionConflict);
        }
        #[cfg(feature = "test-support")]
        self.fail_test_fault(EventWaitDispatcherTestFaultPoint::AfterClaim)?;
        let completion = completion_for_wait(&wait, &claimed)?;
        match self
            .kernel
            .complete_command(&wait.task_owner, completion.clone())
            .await
        {
            Ok(_) => Ok(()),
            Err(StoreError::RevisionConflict | StoreError::AgentTaskAlreadyTerminal) => {
                self.kernel
                    .store()
                    .audit_late_agent_command_completion(&wait.task_owner, &completion)
                    .await
            }
            Err(error) => Err(error),
        }
    }

    async fn audit_cancelled_event(&self, wait: MatchedEventWait) -> Result<(), StoreError> {
        let context = self
            .kernel
            .store()
            .load_agent_command_context(
                wait.session_id.clone(),
                wait.task_id.clone(),
                wait.command_id.clone(),
            )
            .await?;
        if !matches!(
            context.command.payload,
            KernelCommandPayload::WaitForEvent(_)
        ) || context.command.key != wait.command_key
            || context.command.state != AgentCommandState::Cancelled
        {
            return Err(StoreError::RevisionConflict);
        }
        let completion = completion_for_wait(&wait, &context.command)?;
        self.kernel
            .store()
            .audit_late_agent_command_completion(&wait.task_owner, &completion)
            .await
    }

    #[cfg(feature = "test-support")]
    async fn pause_test_barrier(&self, point: EventWaitDispatcherTestBarrierPoint) {
        if let Some(barrier) = &self.test_barrier {
            barrier.pause(point).await;
        }
    }

    #[cfg(feature = "test-support")]
    fn fail_test_fault(&self, point: EventWaitDispatcherTestFaultPoint) -> Result<(), StoreError> {
        self.test_fault
            .as_ref()
            .map_or(Ok(()), |fault| fault.fail(point))
    }
}

fn completion_for_wait(
    wait: &MatchedEventWait,
    command: &AgentCommandView,
) -> Result<CompleteAgentCommand, StoreError> {
    let expected_command_revision = match command.state {
        AgentCommandState::Claimed => command.revision,
        AgentCommandState::Completed | AgentCommandState::Cancelled => {
            command.revision.checked_sub(1).ok_or_else(|| {
                StoreError::InvalidData("event-wait command revision is malformed".to_owned())
            })?
        }
        AgentCommandState::Pending | AgentCommandState::Failed => {
            return Err(StoreError::RevisionConflict);
        }
    };
    Ok(CompleteAgentCommand {
        session_id: wait.session_id.clone(),
        task_id: wait.task_id.clone(),
        command_id: wait.command_id.clone(),
        expected_command_revision,
        idempotency_key: idempotency_key(&format!("event-wait:{}", wait.event_id))?,
        event: RuntimeEvent::SemanticEvent {
            event_id: wait.event_id.clone(),
            command_key: wait.command_key.clone(),
            event_type: wait.event_type.clone(),
            data: wait.data.clone(),
        },
    })
}

fn idempotency_key(value: &str) -> Result<IdempotencyKey, StoreError> {
    IdempotencyKey::new(value)
        .map_err(|error| StoreError::AgentTransitionInvalid(error.to_string()))
}

pub(crate) fn semantic_event_id(event: &AcceptedSemanticEvent) -> String {
    format!("semantic-event:{}", event.event_digest)
}
