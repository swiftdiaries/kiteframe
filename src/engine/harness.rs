use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[cfg(feature = "test-support")]
use crate::harness::HarnessEventEnvelope;
use crate::harness::{
    HarnessApprovalBroker, HarnessEventSink, HarnessFailure, HarnessInvocationId,
    HarnessInvocationRequest, HarnessRegistry, HarnessRouteTable, HarnessTerminal,
    HarnessTerminalJournal, HarnessTransport, ManagedInvocationRequest, PostgresHarnessEventSink,
    canonical_builtin_unavailable_terminal_payload, canonical_outcome_unknown_terminal_payload,
    canonical_profile_digest_mismatch_terminal, canonical_profile_unavailable_terminal,
    dispatch_with_terminal_journal, postgres_harness_acceptance_barrier, terminal_idempotency_key,
};
use crate::store::{
    HARNESS_DISPATCHER_CLAIMANT, HarnessInvocationState, HarnessInvocationView,
    PrepareHarnessInvocation,
};
use crate::{
    AgentCommandState, AgentKernel, ClaimAgentCommand, CompleteAgentCommand,
    ContextArtifactContentLoader, ContextBundle, ContextBundleRequest, ContextTruncation,
    DenyContextArtifactContentLoader, EvidenceId, FailAgentCommand, GoalPhase, IdempotencyKey,
    KernelCommandPayload, MAX_CONTEXT_BUNDLE_INPUT_BYTES, OperationalStatus, PrincipalId,
    RuntimeEvent, SessionId, StoreError, TaskLifecycle,
};

#[derive(Debug, thiserror::Error)]
pub enum HarnessDispatcherError {
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error("owned harness reservation reconciliation failed after `{dispatch}`: {reconciliation}")]
    ReconciliationFailed {
        dispatch: StoreError,
        reconciliation: StoreError,
    },
    #[error("owned harness lifecycle audit failed after bounded shutdown: {audit}")]
    LifecycleAuditFailed { audit: StoreError },
}

impl HarnessDispatcherError {
    #[must_use]
    pub fn is_fatal(&self) -> bool {
        matches!(
            self,
            Self::ReconciliationFailed { .. } | Self::LifecycleAuditFailed { .. }
        )
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
/// One bounded recovery page. The three counters are mutually exclusive and
/// their sum never exceeds the requested positive limit. A dispatcher does
/// not recount pre-accept rows that it already returned on an earlier page.
pub struct HarnessRecoveryReport {
    pub retryable_pre_accept: u64,
    pub outcome_unknown: u64,
    pub terminal: u64,
}

#[cfg(feature = "test-support")]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HarnessDispatcherTestBarrierPoint {
    BeforeJournalInsert,
    AfterPrepare,
    AfterContextBundleFence,
    AfterAttemptReservation,
    BeforeOwnedReconciliation,
    AfterRetryCommit,
    BeforeCommandTerminal,
    AfterCommandTerminal,
}

#[cfg(feature = "test-support")]
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum HarnessDispatcherTestFaultPoint {
    WorkspaceLoad,
    EventLoad,
    EventPersistence,
    RegistryBoundary,
    CancellationPoll,
    TerminalSettlement,
    LifecycleAudit,
    Reconciliation,
}

#[cfg(feature = "test-support")]
pub struct HarnessDispatcherTestFault {
    armed: std::sync::atomic::AtomicBool,
    pending: Mutex<BTreeSet<HarnessDispatcherTestFaultPoint>>,
    fired: Mutex<BTreeSet<HarnessDispatcherTestFaultPoint>>,
}

#[cfg(feature = "test-support")]
impl HarnessDispatcherTestFault {
    #[must_use]
    pub fn new(points: impl IntoIterator<Item = HarnessDispatcherTestFaultPoint>) -> Self {
        Self::with_armed(points, true)
    }

    #[must_use]
    pub fn new_disarmed(points: impl IntoIterator<Item = HarnessDispatcherTestFaultPoint>) -> Self {
        Self::with_armed(points, false)
    }

    fn with_armed(
        points: impl IntoIterator<Item = HarnessDispatcherTestFaultPoint>,
        armed: bool,
    ) -> Self {
        Self {
            armed: std::sync::atomic::AtomicBool::new(armed),
            pending: Mutex::new(points.into_iter().collect()),
            fired: Mutex::new(BTreeSet::new()),
        }
    }

    pub fn arm(&self) {
        self.armed.store(true, std::sync::atomic::Ordering::Release);
    }

    #[must_use]
    pub fn fired(&self, point: HarnessDispatcherTestFaultPoint) -> bool {
        self.fired
            .lock()
            .expect("dispatcher test fault lock is not poisoned")
            .contains(&point)
    }

    fn fail(&self, point: HarnessDispatcherTestFaultPoint) -> Result<(), StoreError> {
        if !self.armed.load(std::sync::atomic::Ordering::Acquire)
            || !self
                .pending
                .lock()
                .expect("dispatcher test fault lock is not poisoned")
                .remove(&point)
        {
            return Ok(());
        }
        self.fired
            .lock()
            .expect("dispatcher test fault lock is not poisoned")
            .insert(point);
        Err(StoreError::InvalidData(format!(
            "injected owned harness dispatcher fault at {point:?}"
        )))
    }
}

#[cfg(feature = "test-support")]
pub struct HarnessDispatcherTestBarrier {
    point: HarnessDispatcherTestBarrierPoint,
    entered: std::sync::atomic::AtomicBool,
    released: std::sync::atomic::AtomicBool,
    entered_notify: tokio::sync::Notify,
    release_notify: tokio::sync::Notify,
}

#[cfg(feature = "test-support")]
impl HarnessDispatcherTestBarrier {
    #[must_use]
    pub fn new(point: HarnessDispatcherTestBarrierPoint) -> Self {
        Self {
            point,
            entered: std::sync::atomic::AtomicBool::new(false),
            released: std::sync::atomic::AtomicBool::new(false),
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

    async fn pause(&self, point: HarnessDispatcherTestBarrierPoint) {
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

pub struct AgentCommandDispatcher {
    kernel: Arc<AgentKernel>,
    registry: Arc<HarnessRegistry>,
    approvals: Arc<dyn HarnessApprovalBroker>,
    routes: HarnessRouteTable,
    active: Arc<Mutex<BTreeSet<HarnessInvocationId>>>,
    recovery_seen: Arc<Mutex<BTreeSet<HarnessInvocationId>>>,
    recovery_lock: tokio::sync::Mutex<()>,
    context_loader: Arc<dyn ContextArtifactContentLoader>,
    #[cfg(feature = "test-support")]
    test_barrier: Option<Arc<HarnessDispatcherTestBarrier>>,
    #[cfg(feature = "test-support")]
    test_fault: Mutex<Option<Arc<HarnessDispatcherTestFault>>>,
}

impl AgentKernel {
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
        AgentCommandDispatcher {
            kernel: self,
            registry,
            approvals,
            routes,
            active: Arc::new(Mutex::new(BTreeSet::new())),
            recovery_seen: Arc::new(Mutex::new(BTreeSet::new())),
            recovery_lock: tokio::sync::Mutex::new(()),
            context_loader: Arc::new(DenyContextArtifactContentLoader),
            #[cfg(feature = "test-support")]
            test_barrier: None,
            #[cfg(feature = "test-support")]
            test_fault: Mutex::new(None),
        }
    }
}

impl AgentCommandDispatcher {
    #[must_use]
    pub fn with_context_loader(mut self, loader: Arc<dyn ContextArtifactContentLoader>) -> Self {
        self.context_loader = loader;
        self
    }
    #[cfg(feature = "test-support")]
    #[must_use]
    pub fn with_test_barrier(mut self, barrier: Arc<HarnessDispatcherTestBarrier>) -> Self {
        self.test_barrier = Some(barrier);
        self
    }

    #[cfg(feature = "test-support")]
    #[must_use]
    pub fn with_test_fault(mut self, fault: Arc<HarnessDispatcherTestFault>) -> Self {
        *self
            .test_fault
            .get_mut()
            .expect("dispatcher test fault lock is not poisoned") = Some(fault);
        self
    }

    #[cfg(feature = "test-support")]
    pub fn install_test_fault(&self, fault: Arc<HarnessDispatcherTestFault>) {
        *self
            .test_fault
            .lock()
            .expect("dispatcher test fault lock is not poisoned") = Some(fault);
    }

    #[cfg(feature = "test-support")]
    async fn pause_test_barrier(&self, point: HarnessDispatcherTestBarrierPoint) {
        if let Some(barrier) = &self.test_barrier {
            barrier.pause(point).await;
        }
    }

    #[cfg(feature = "test-support")]
    fn fail_test_fault(&self, point: HarnessDispatcherTestFaultPoint) -> Result<(), StoreError> {
        if let Some(fault) = self
            .test_fault
            .lock()
            .expect("dispatcher test fault lock is not poisoned")
            .clone()
        {
            fault.fail(point)?;
        }
        Ok(())
    }

    pub async fn recover_harness_invocations(
        &self,
        limit: i64,
    ) -> Result<HarnessRecoveryReport, StoreError> {
        if limit <= 0 {
            return Ok(HarnessRecoveryReport::default());
        }
        let _recovery = self.recovery_lock.lock().await;
        let excluded = self
            .recovery_seen
            .lock()
            .expect("dispatcher recovery lock is not poisoned")
            .iter()
            .cloned()
            .collect::<Vec<_>>();
        let recovered = self
            .kernel
            .store()
            .recover_harness_invocations_excluding(limit, &excluded)
            .await?;
        let mut seen = BTreeSet::new();
        let mut report = HarnessRecoveryReport::default();
        for candidate in recovered {
            let invocation = if candidate.terminal {
                candidate
            } else {
                let Some(invocation) = self
                    .kernel
                    .store()
                    .refresh_harness_recovery_invocation(&candidate.invocation_id)
                    .await?
                else {
                    self.recovery_seen
                        .lock()
                        .expect("dispatcher recovery lock is not poisoned")
                        .insert(candidate.invocation_id);
                    continue;
                };
                invocation
            };
            if !seen.insert(invocation.invocation_id.clone()) {
                continue;
            }
            let invocation = if invocation.state == HarnessInvocationState::Started
                && !invocation.terminal
                && self
                    .kernel
                    .store()
                    .harness_pre_accept_exhaustion(&invocation.invocation_id)
                    .await?
                    .is_none()
            {
                match self.advance_stale_pre_accept_attempt(&invocation).await {
                    Ok(invocation) => invocation,
                    Err(StoreError::RevisionConflict) => {
                        self.recovery_seen
                            .lock()
                            .expect("dispatcher recovery lock is not poisoned")
                            .insert(invocation.invocation_id);
                        continue;
                    }
                    Err(error) => return Err(error),
                }
            } else {
                invocation
            };
            if !invocation.terminal
                && self
                    .kernel
                    .store()
                    .harness_pre_accept_exhaustion(&invocation.invocation_id)
                    .await?
                    .is_some()
            {
                report.terminal += 1;
                let context = self.recovered_command_context(&invocation).await?;
                self.settle_pre_accept_exhausted(&context.execution, &context.command, &invocation)
                    .await?;
                self.recovery_seen
                    .lock()
                    .expect("dispatcher recovery lock is not poisoned")
                    .insert(invocation.invocation_id);
                continue;
            }
            match invocation.state {
                HarnessInvocationState::Prepared | HarnessInvocationState::Started => {
                    report.retryable_pre_accept += 1;
                }
                HarnessInvocationState::Accepted | HarnessInvocationState::OutcomeUnknown => {
                    report.outcome_unknown += 1;
                    let context = self.recovered_command_context(&invocation).await?;
                    self.settle_outcome_unknown(
                        &context.execution,
                        &context.command,
                        &invocation.invocation_id,
                        invocation.attempt,
                    )
                    .await?;
                }
                HarnessInvocationState::Completed
                | HarnessInvocationState::Cancelled
                | HarnessInvocationState::Failed => {
                    report.terminal += 1;
                    let context = self.recovered_command_context(&invocation).await?;
                    if context.command.state == AgentCommandState::Claimed {
                        self.settle_harness_terminal(
                            &context.execution,
                            &context.command,
                            &invocation,
                            terminal_from_record(&invocation)?,
                        )
                        .await?;
                    }
                }
            }
            self.recovery_seen
                .lock()
                .expect("dispatcher recovery lock is not poisoned")
                .insert(invocation.invocation_id);
        }
        Ok(report)
    }

    async fn recovered_command_context(
        &self,
        invocation: &HarnessInvocationView,
    ) -> Result<crate::AgentCommandContext, StoreError> {
        let (session_id, task_id): (uuid::Uuid, uuid::Uuid) = sqlx::query_as(
            "SELECT tasks.session_id, commands.task_id FROM agent_commands commands \
             JOIN user_tasks tasks ON tasks.id = commands.task_id \
             WHERE commands.id = $1",
        )
        .bind(invocation.command_id.as_uuid())
        .fetch_one(self.kernel.store().pool())
        .await?;
        self.kernel
            .store()
            .load_agent_command_context(
                SessionId::new(session_id),
                crate::UserTaskId::new(task_id),
                invocation.command_id.clone(),
            )
            .await
    }

    pub async fn tick_agent_commands(&self, limit: i64) -> Result<usize, HarnessDispatcherError> {
        if limit <= 0 {
            return Ok(0);
        }
        let listed = self
            .kernel
            .store()
            .dispatchable_agent_commands(limit)
            .await?;
        self.tick_listed_agent_commands(listed).await
    }

    #[cfg(feature = "test-support")]
    #[doc(hidden)]
    pub async fn tick_agent_commands_for_task(
        &self,
        task_id: &crate::UserTaskId,
        limit: i64,
    ) -> Result<usize, HarnessDispatcherError> {
        if limit <= 0 {
            return Ok(0);
        }
        let listed = self
            .kernel
            .store()
            .dispatchable_agent_commands_for_task(task_id, limit)
            .await?;
        self.tick_listed_agent_commands(listed).await
    }

    async fn tick_listed_agent_commands(
        &self,
        listed: Vec<crate::AgentCommandView>,
    ) -> Result<usize, HarnessDispatcherError> {
        let mut processed = 0;
        for listed in listed {
            let session_id = SessionId::new(
                sqlx::query_scalar("SELECT session_id FROM user_tasks WHERE id = $1")
                    .bind(listed.task_id.as_uuid())
                    .fetch_one(self.kernel.store().pool())
                    .await
                    .map_err(StoreError::from)?,
            );
            let context = self
                .kernel
                .store()
                .load_agent_command_context(session_id, listed.task_id.clone(), listed.id.clone())
                .await?;
            if context.execution.lifecycle != TaskLifecycle::Running
                || context.execution.goal_phase != GoalPhase::Active
                || matches!(
                    context.execution.operational_status,
                    OperationalStatus::Paused
                        | OperationalStatus::Blocked
                        | OperationalStatus::Finished
                )
            {
                continue;
            }
            let claimed = match listed.state {
                AgentCommandState::Pending => {
                    let request = ClaimAgentCommand {
                        session_id: context.execution.task.session_id.clone(),
                        task_id: listed.task_id.clone(),
                        command_id: listed.id.clone(),
                        expected_command_revision: listed.revision,
                        claimant: HARNESS_DISPATCHER_CLAIMANT.to_owned(),
                        idempotency_key: idempotency_key(format!(
                            "{HARNESS_DISPATCHER_CLAIMANT}:{}",
                            listed.id.as_uuid()
                        ))?,
                    };
                    match self.kernel.store().claim_agent_command(request).await {
                        Ok(claimed) => claimed,
                        Err(StoreError::RevisionConflict) => continue,
                        Err(error) => return Err(error.into()),
                    }
                }
                AgentCommandState::Claimed
                    if listed.claimant.as_deref() == Some(HARNESS_DISPATCHER_CLAIMANT) =>
                {
                    listed
                }
                AgentCommandState::Claimed
                | AgentCommandState::Completed
                | AgentCommandState::Failed
                | AgentCommandState::Cancelled => continue,
            };
            self.dispatch_claimed(&context.execution, claimed).await?;
            processed += 1;
        }
        Ok(processed)
    }

    async fn dispatch_claimed(
        &self,
        execution: &crate::AgentExecutionView,
        claimed: crate::AgentCommandView,
    ) -> Result<(), HarnessDispatcherError> {
        match dispatch_route(&claimed.payload) {
            DispatchRoute::Harness => self.dispatch_harness(execution, claimed).await,
            DispatchRoute::EventWait => Err(StoreError::AgentTransitionInvalid(
                "unreserved event wait reached harness dispatcher".to_owned(),
            )
            .into()),
            // A listed context request is a claim that an earlier release left
            // behind. Its revision no longer matches the receipt reservation,
            // so no receipt can complete it.
            DispatchRoute::ContextReceipt | DispatchRoute::Unavailable => {
                let failure = failure_request(
                    execution,
                    &claimed,
                    &format!("harness-unavailable:{}", claimed.id.as_uuid()),
                    "runtime_command_unavailable",
                )?;
                unavailable_or_audit_late(&self.kernel, &execution.task.principal, &failure)
                    .await
                    .map_err(Into::into)
            }
            DispatchRoute::InternalAuthority => Err(StoreError::AgentTransitionInvalid(
                "internal authority command reached dispatcher".to_owned(),
            )
            .into()),
        }
    }

    async fn dispatch_harness(
        &self,
        execution: &crate::AgentExecutionView,
        claimed: crate::AgentCommandView,
    ) -> Result<(), HarnessDispatcherError> {
        let KernelCommandPayload::InvokeHarness(payload) = &claimed.payload else {
            unreachable!("harness route must contain InvokeHarness")
        };
        #[cfg(feature = "test-support")]
        self.pause_test_barrier(HarnessDispatcherTestBarrierPoint::BeforeJournalInsert)
            .await;
        let stored = self
            .kernel
            .store()
            .harness_invocation_for_command_revision(&claimed.id, claimed.revision)
            .await?;
        let (prepared, runtime_registration) = if let Some(stored) = stored {
            if stored.payload_digest != claimed.payload_digest {
                return Err(StoreError::IdempotencyConflict.into());
            }
            let runtime_registration = self.registry.runtime_registration(&stored.profile_id);
            (stored, runtime_registration)
        } else {
            let profile_id = self
                .routes
                .select(execution.task.preferences.harness_role, payload.role)
                .clone();
            let Some(registration) = self
                .kernel
                .store()
                .harness_plugin_registration(&profile_id)
                .await?
            else {
                let failure = failure_request(
                    execution,
                    &claimed,
                    &format!("harness-profile-unavailable:{}", claimed.id.as_uuid()),
                    "harness_profile_unavailable",
                )?;
                return failure_or_audit_late(&self.kernel, &execution.task.principal, &failure)
                    .await
                    .map_err(Into::into);
            };
            let runtime_registration = self.registry.runtime_registration(&profile_id);
            let max_pre_accept_attempts = runtime_registration
                .as_ref()
                .map_or(1, |registration| registration.pre_accept_attempt_limit());
            let candidate = HarnessInvocationId::new(uuid::Uuid::now_v7());
            let prepared = self
                .kernel
                .store()
                .prepare_harness_invocation_with_attempt_limit(
                    PrepareHarnessInvocation {
                        invocation_id: &candidate,
                        command_id: &claimed.id,
                        command_revision: claimed.revision,
                        profile_id: &profile_id,
                        profile_digest: &registration.profile_digest,
                        payload_digest: &claimed.payload_digest,
                    },
                    max_pre_accept_attempts,
                )
                .await?;
            (prepared, runtime_registration)
        };
        #[cfg(feature = "test-support")]
        self.pause_test_barrier(HarnessDispatcherTestBarrierPoint::AfterPrepare)
            .await;
        let profile_id = prepared.profile_id.clone();
        let journal = PreparedHarnessTerminalJournal::new(&prepared);
        dispatch_with_terminal_journal(
            &journal,
            &prepared.invocation_id,
            |terminal| async {
                self.settle_harness_terminal(execution, &claimed, &prepared, terminal)
                    .await
                    .map_err(Into::into)
            },
            || async {
                let Some(runtime_registration) = runtime_registration else {
                    return self
                        .settle_harness_terminal(
                            execution,
                            &claimed,
                            &prepared,
                            canonical_profile_unavailable_terminal(),
                        )
                        .await
                        .map_err(Into::into);
                };
                if runtime_registration.profile_digest() != prepared.profile_digest {
                    return self
                        .settle_harness_terminal(
                            execution,
                            &claimed,
                            &prepared,
                            canonical_profile_digest_mismatch_terminal(),
                        )
                        .await
                        .map_err(Into::into);
                }
                let Some(_active) =
                    ActiveDispatchGuard::reserve(self.active.clone(), &prepared.invocation_id)
                else {
                    return Ok(());
                };
                let (prepared, context_bundle) = match prepared.state {
                    HarnessInvocationState::Prepared => {
                        let context_bundle =
                            match self.context_bundle_for_harness(execution, &claimed).await {
                                Ok(bundle) => bundle,
                                Err(StoreError::AgentTransitionInvalid(message))
                                    if message == "context bundle load cancelled" =>
                                {
                                    return Ok(());
                                }
                                Err(error) => {
                                    return self
                                        .settle_harness_terminal(
                                            execution,
                                            &claimed,
                                            &prepared,
                                            HarnessTerminal::Failed(HarnessFailure::new(
                                                "harness_failed",
                                                format!(
                                                    "context bundle materialization failed: {error}"
                                                ),
                                            )),
                                        )
                                        .await
                                        .map_err(Into::into);
                                }
                            };
                        #[cfg(feature = "test-support")]
                        self.pause_test_barrier(
                            HarnessDispatcherTestBarrierPoint::AfterContextBundleFence,
                        )
                        .await;
                        match self
                            .kernel
                            .store()
                            .mark_agent_harness_invocation_started(
                                &execution.task.session_id,
                                &execution.task.id,
                                &prepared.invocation_id,
                                prepared.attempt,
                                execution.task_revision,
                                claimed.revision,
                            )
                            .await
                        {
                            Ok(prepared) => (prepared, context_bundle),
                            Err(StoreError::RevisionConflict) => return Ok(()),
                            Err(error) => return Err(error.into()),
                        }
                    }
                    HarnessInvocationState::Started => {
                        if self
                            .kernel
                            .store()
                            .harness_pre_accept_exhaustion(&prepared.invocation_id)
                            .await?
                            .is_some()
                        {
                            return self
                                .settle_pre_accept_exhausted(execution, &claimed, &prepared)
                                .await
                                .map_err(Into::into);
                        }
                        return Ok(());
                    }
                    HarnessInvocationState::Accepted => {
                        return self
                            .settle_outcome_unknown(
                                execution,
                                &claimed,
                                &prepared.invocation_id,
                                prepared.attempt,
                            )
                            .await
                            .map_err(Into::into);
                    }
                    HarnessInvocationState::Completed
                    | HarnessInvocationState::Cancelled
                    | HarnessInvocationState::Failed
                    | HarnessInvocationState::OutcomeUnknown => return Ok(()),
                };
                #[cfg(feature = "test-support")]
                if prepared.state == HarnessInvocationState::Started {
                    self.pause_test_barrier(
                        HarnessDispatcherTestBarrierPoint::AfterAttemptReservation,
                    )
                    .await;
                }
                let mut reconciliation_attempted = false;
                let mut lifecycle_audit = None;
                let owned_result: Result<(), StoreError> = async {
                    if prepared.terminal {
                        return self
                            .settle_harness_terminal(
                                execution,
                                &claimed,
                                &prepared,
                                terminal_from_record(&prepared)?,
                            )
                            .await;
                    }
                    #[cfg(feature = "test-support")]
                    self.fail_test_fault(HarnessDispatcherTestFaultPoint::WorkspaceLoad)?;
                    let workspace: String =
                        sqlx::query_scalar("SELECT working_directory FROM sessions WHERE id = $1")
                            .bind(execution.task.session_id.as_uuid())
                            .fetch_one(self.kernel.store().pool())
                            .await?;
                    let request = HarnessInvocationRequest {
                        invocation_id: prepared.invocation_id.clone(),
                        command_id: claimed.id.clone(),
                        command_revision: claimed.revision,
                        profile_id,
                        workspace: PathBuf::from(workspace),
                        payload: payload.clone(),
                        payload_digest: claimed.payload_digest.clone(),
                    };
                    #[cfg(feature = "test-support")]
                    self.fail_test_fault(HarnessDispatcherTestFaultPoint::EventLoad)?;
                    let next_sequence = u64::try_from(
                        self.kernel
                            .store()
                            .harness_invocation_events(&prepared.invocation_id)
                            .await?
                            .len(),
                    )
                    .map_err(|_| {
                        StoreError::InvalidData("harness event sequence is malformed".to_owned())
                    })?;
                    let store = self.kernel.store_arc();
                    let event_sink: Arc<dyn HarnessEventSink> =
                        Arc::new(PostgresHarnessEventSink::new(store.clone()));
                    #[cfg(feature = "test-support")]
                    let event_sink: Arc<dyn HarnessEventSink> = if let Some(fault) = self
                        .test_fault
                        .lock()
                        .expect("dispatcher test fault lock is not poisoned")
                        .clone()
                    {
                        Arc::new(FaultInjectingHarnessEventSink {
                            inner: event_sink,
                            fault,
                        })
                    } else {
                        event_sink
                    };
                    #[cfg(feature = "test-support")]
                    self.fail_test_fault(HarnessDispatcherTestFaultPoint::RegistryBoundary)?;
                    let lifecycle = self
                        .registry
                        .invoke_registered_managed_from_sequence_with_acceptance_barrier(
                            ManagedInvocationRequest {
                                registration: runtime_registration,
                                request,
                                context_bundle,
                            },
                            self.approvals.clone(),
                            event_sink,
                            next_sequence,
                            postgres_harness_acceptance_barrier(
                                store,
                                prepared.invocation_id.clone(),
                                prepared.attempt,
                            ),
                        );
                    tokio::pin!(lifecycle);
                    let cancellation = self.wait_for_command_cancellation(&claimed.id);
                    tokio::pin!(cancellation);
                    let (lifecycle, cancellation_error) = tokio::select! {
                        biased;
                        lifecycle = &mut lifecycle => (lifecycle, None),
                        cancelled = &mut cancellation => {
                            let _ = self.registry.cancel(&prepared.invocation_id).await;
                            let lifecycle = lifecycle.await;
                            (lifecycle, cancelled.err())
                        }
                    };
                    let terminal = lifecycle.terminal().clone();
                    let persistence = if let Some(error) = cancellation_error {
                        Err(error)
                    } else if matches!(terminal, HarnessTerminal::OutcomeUnknown(_)) {
                        reconciliation_attempted = true;
                        let reconciliation = self
                            .reconcile_owned_reservation(
                                execution,
                                &claimed,
                                &prepared.invocation_id,
                            )
                            .await;
                        if reconciliation.is_ok() {
                            reconciliation_attempted = false;
                        }
                        reconciliation
                    } else {
                        self.settle_harness_terminal(
                            execution,
                            &claimed,
                            &prepared,
                            terminal.clone(),
                        )
                        .await
                    };
                    let lifecycle_terminal = lifecycle.finish().await;
                    if lifecycle_terminal != terminal {
                        lifecycle_audit = Some(lifecycle_failure(&lifecycle_terminal).clone());
                    }
                    persistence
                }
                .await;
                let reconciled = match owned_result {
                    Ok(()) => Ok(()),
                    Err(reconciliation) if reconciliation_attempted => {
                        Err(HarnessDispatcherError::ReconciliationFailed {
                            dispatch: StoreError::AgentTransitionInvalid(
                                "owned harness uncertainty required durable reconciliation"
                                    .to_owned(),
                            ),
                            reconciliation,
                        })
                    }
                    Err(dispatch) => {
                        self.reconcile_owned_dispatch_error(
                            execution,
                            &claimed,
                            &prepared.invocation_id,
                            dispatch,
                        )
                        .await
                    }
                };
                reconciled?;
                if let Some(failure) = lifecycle_audit {
                    #[cfg(feature = "test-support")]
                    self.fail_test_fault(HarnessDispatcherTestFaultPoint::LifecycleAudit)
                        .map_err(|audit| HarnessDispatcherError::LifecycleAuditFailed { audit })?;
                    self.kernel
                        .store()
                        .record_harness_lifecycle_failure(&prepared.invocation_id, &failure)
                        .await
                        .map_err(|audit| HarnessDispatcherError::LifecycleAuditFailed { audit })?;
                }
                Ok(())
            },
        )
        .await
    }

    async fn context_bundle_for_harness(
        &self,
        execution: &crate::AgentExecutionView,
        claimed: &crate::AgentCommandView,
    ) -> Result<Option<ContextBundle>, StoreError> {
        let Some((artifact_id, reference)) = self
            .kernel
            .store()
            .context_artifact_for_harness_predecessor(
                &execution.task.principal,
                &execution.task.id,
                &claimed.id,
            )
            .await?
        else {
            return Ok(None);
        };
        let load = self
            .context_loader
            .load(reference, MAX_CONTEXT_BUNDLE_INPUT_BYTES);
        tokio::pin!(load);
        let cancellation = self.wait_for_command_cancellation(&claimed.id);
        tokio::pin!(cancellation);
        let content = tokio::select! {
            result = &mut load => result.map_err(|_| StoreError::AgentTransitionInvalid("context_artifact_load_failed".to_owned()))?,
            cancelled = &mut cancellation => {
                cancelled?;
                return Err(StoreError::AgentTransitionInvalid(
                    "context bundle load cancelled".to_owned(),
                ));
            }
        };
        let bundle = self
            .kernel
            .store()
            .materialize_context_bundle(
                &execution.task.principal,
                ContextBundleRequest {
                    task_id: execution.task.id.clone(),
                    artifact_id,
                    content,
                    max_input_bytes: MAX_CONTEXT_BUNDLE_INPUT_BYTES,
                    truncation: ContextTruncation::Forbidden,
                },
            )
            .await?;
        let current = self
            .kernel
            .store()
            .load_agent_command_context(
                execution.task.session_id.clone(),
                execution.task.id.clone(),
                claimed.id.clone(),
            )
            .await?;
        if current.execution.task_revision != execution.task_revision
            || current.command.revision != claimed.revision
            || current.command.state != AgentCommandState::Claimed
            || current.execution.lifecycle != TaskLifecycle::Running
            || current.execution.goal_phase != GoalPhase::Active
            || matches!(
                current.execution.operational_status,
                OperationalStatus::Paused
                    | OperationalStatus::Blocked
                    | OperationalStatus::Finished
            )
        {
            return Err(StoreError::AgentTransitionInvalid(
                "context bundle load cancelled".to_owned(),
            ));
        }
        Ok(Some(bundle))
    }

    async fn reconcile_owned_dispatch_error(
        &self,
        execution: &crate::AgentExecutionView,
        claimed: &crate::AgentCommandView,
        invocation_id: &HarnessInvocationId,
        dispatch: StoreError,
    ) -> Result<(), HarnessDispatcherError> {
        self.reconcile_owned_reservation(execution, claimed, invocation_id)
            .await
            .map_err(
                |reconciliation| HarnessDispatcherError::ReconciliationFailed {
                    dispatch,
                    reconciliation,
                },
            )
    }

    async fn reconcile_owned_reservation(
        &self,
        execution: &crate::AgentExecutionView,
        claimed: &crate::AgentCommandView,
        invocation_id: &HarnessInvocationId,
    ) -> Result<(), StoreError> {
        #[cfg(feature = "test-support")]
        self.pause_test_barrier(HarnessDispatcherTestBarrierPoint::BeforeOwnedReconciliation)
            .await;
        #[cfg(feature = "test-support")]
        self.fail_test_fault(HarnessDispatcherTestFaultPoint::Reconciliation)?;
        let Some(invocation) = self
            .kernel
            .store()
            .refresh_harness_recovery_invocation(invocation_id)
            .await?
        else {
            return Ok(());
        };
        match invocation.state {
            HarnessInvocationState::Prepared => Ok(()),
            HarnessInvocationState::Started if invocation.prompt_accepted => {
                self.settle_outcome_unknown(
                    execution,
                    claimed,
                    &invocation.invocation_id,
                    invocation.attempt,
                )
                .await
            }
            HarnessInvocationState::Started => {
                if self
                    .kernel
                    .store()
                    .harness_pre_accept_exhaustion(&invocation.invocation_id)
                    .await?
                    .is_some()
                {
                    return self
                        .settle_pre_accept_exhausted(execution, claimed, &invocation)
                        .await;
                }
                let terminal = owned_pre_accept_failure();
                let terminal_key = terminal_idempotency_key(&invocation.invocation_id);
                let terminal_payload = terminal_payload(&terminal);
                let retried = self
                    .kernel
                    .store()
                    .record_harness_retryable_failure_with_stored_limit(
                        &invocation.invocation_id,
                        invocation.attempt,
                        &terminal_key,
                        &terminal_payload,
                    )
                    .await?;
                if retried.state == HarnessInvocationState::Cancelled {
                    return Ok(());
                }
                if self
                    .kernel
                    .store()
                    .harness_pre_accept_exhaustion(&invocation.invocation_id)
                    .await?
                    .is_some()
                {
                    self.settle_pre_accept_exhausted(execution, claimed, &retried)
                        .await?;
                }
                Ok(())
            }
            HarnessInvocationState::Accepted => {
                self.settle_outcome_unknown(
                    execution,
                    claimed,
                    &invocation.invocation_id,
                    invocation.attempt,
                )
                .await
            }
            HarnessInvocationState::OutcomeUnknown => {
                self.settle_outcome_unknown(
                    execution,
                    claimed,
                    &invocation.invocation_id,
                    invocation.attempt,
                )
                .await
            }
            HarnessInvocationState::Completed
            | HarnessInvocationState::Cancelled
            | HarnessInvocationState::Failed => {
                self.settle_harness_terminal(
                    execution,
                    claimed,
                    &invocation,
                    terminal_from_record(&invocation)?,
                )
                .await
            }
        }
    }

    async fn settle_harness_terminal(
        &self,
        execution: &crate::AgentExecutionView,
        claimed: &crate::AgentCommandView,
        invocation: &crate::store::HarnessInvocationView,
        terminal: HarnessTerminal,
    ) -> Result<(), StoreError> {
        #[cfg(feature = "test-support")]
        self.fail_test_fault(HarnessDispatcherTestFaultPoint::TerminalSettlement)?;
        if self.command_is_cancelled(&claimed.id).await? {
            return self
                .settle_late_terminal_after_cancel(execution, claimed, invocation, terminal)
                .await;
        }
        let terminal = if let HarnessTerminal::Failed(failure) = &terminal {
            let transport = self
                .kernel
                .store()
                .harness_plugin_transport(&invocation.profile_id)
                .await?;
            if is_builtin_command_unavailable(transport, failure) {
                HarnessTerminal::Failed(HarnessFailure::new(
                    "harness_capability_unsupported",
                    canonical_builtin_unavailable_terminal_payload()["detail"]
                        .as_str()
                        .expect("canonical built-in unavailable detail is a string"),
                ))
            } else {
                terminal
            }
        } else {
            terminal
        };
        let terminal_key = terminal_idempotency_key(&invocation.invocation_id);
        let terminal_payload = terminal_payload(&terminal);
        match terminal {
            HarnessTerminal::Completed(output) => {
                let completion = CompleteAgentCommand {
                    session_id: execution.task.session_id.clone(),
                    task_id: claimed.task_id.clone(),
                    command_id: claimed.id.clone(),
                    expected_command_revision: claimed.revision,
                    idempotency_key: idempotency_key(format!(
                        "harness-result:{}",
                        invocation.invocation_id.as_uuid()
                    ))?,
                    event: RuntimeEvent::HarnessResult {
                        event_id: format!("harness-result:{}", invocation.invocation_id.as_uuid()),
                        command_key: claimed.key.clone(),
                        outcome: output.outcome,
                        fields: output.fields,
                        evidence_id: EvidenceId::new(invocation.invocation_id.as_uuid()),
                        history: output.history,
                    },
                };
                #[cfg(feature = "test-support")]
                self.pause_test_barrier(HarnessDispatcherTestBarrierPoint::BeforeCommandTerminal)
                    .await;
                complete_or_audit_late(&self.kernel, &execution.task.principal, &completion)
                    .await?;
                #[cfg(feature = "test-support")]
                self.pause_test_barrier(HarnessDispatcherTestBarrierPoint::AfterCommandTerminal)
                    .await;
                self.kernel
                    .store()
                    .settle_harness_invocation(
                        &invocation.invocation_id,
                        invocation.attempt,
                        HarnessInvocationState::Completed,
                        &terminal_key,
                        &terminal_payload,
                    )
                    .await?;
                Ok(())
            }
            HarnessTerminal::Cancelled => {
                let failure =
                    failure_request(execution, claimed, &terminal_key, "harness_cancelled")?;
                #[cfg(feature = "test-support")]
                self.pause_test_barrier(HarnessDispatcherTestBarrierPoint::BeforeCommandTerminal)
                    .await;
                failure_or_audit_late(&self.kernel, &execution.task.principal, &failure).await?;
                #[cfg(feature = "test-support")]
                self.pause_test_barrier(HarnessDispatcherTestBarrierPoint::AfterCommandTerminal)
                    .await;
                self.kernel
                    .store()
                    .settle_harness_invocation(
                        &invocation.invocation_id,
                        invocation.attempt,
                        HarnessInvocationState::Cancelled,
                        &terminal_key,
                        &terminal_payload,
                    )
                    .await?;
                Ok(())
            }
            HarnessTerminal::Retryable(_) => {
                let retry = self
                    .kernel
                    .store()
                    .record_harness_retryable_failure_with_stored_limit(
                        &invocation.invocation_id,
                        invocation.attempt,
                        &terminal_key,
                        &terminal_payload,
                    )
                    .await?;
                let exhausted = self
                    .kernel
                    .store()
                    .harness_pre_accept_exhaustion(&invocation.invocation_id)
                    .await?
                    .is_some();
                #[cfg(feature = "test-support")]
                self.pause_test_barrier(HarnessDispatcherTestBarrierPoint::AfterRetryCommit)
                    .await;
                if retry.state == HarnessInvocationState::Cancelled {
                    let code = "harness_cancelled";
                    let failure = failure_request(execution, claimed, &terminal_key, code)?;
                    failure_or_audit_late(&self.kernel, &execution.task.principal, &failure)
                        .await?;
                    #[cfg(feature = "test-support")]
                    self.pause_test_barrier(
                        HarnessDispatcherTestBarrierPoint::AfterCommandTerminal,
                    )
                    .await;
                } else if exhausted {
                    let failure =
                        failure_request(execution, claimed, &terminal_key, "harness_failed")?;
                    #[cfg(feature = "test-support")]
                    self.pause_test_barrier(
                        HarnessDispatcherTestBarrierPoint::BeforeCommandTerminal,
                    )
                    .await;
                    failure_or_audit_late(&self.kernel, &execution.task.principal, &failure)
                        .await?;
                    #[cfg(feature = "test-support")]
                    self.pause_test_barrier(
                        HarnessDispatcherTestBarrierPoint::AfterCommandTerminal,
                    )
                    .await;
                    self.kernel
                        .store()
                        .settle_harness_invocation(
                            &invocation.invocation_id,
                            retry.attempt,
                            HarnessInvocationState::Failed,
                            &terminal_key,
                            &terminal_payload,
                        )
                        .await?;
                }
                Ok(())
            }
            HarnessTerminal::Failed(failure) => {
                let transport = self
                    .kernel
                    .store()
                    .harness_plugin_transport(&invocation.profile_id)
                    .await?;
                if is_builtin_command_unavailable(transport, &failure) {
                    let failure = failure_request(
                        execution,
                        claimed,
                        &terminal_key,
                        "runtime_command_unavailable",
                    )?;
                    #[cfg(feature = "test-support")]
                    self.pause_test_barrier(
                        HarnessDispatcherTestBarrierPoint::BeforeCommandTerminal,
                    )
                    .await;
                    unavailable_or_audit_late(&self.kernel, &execution.task.principal, &failure)
                        .await?;
                } else {
                    let failure = failure_request(execution, claimed, &terminal_key, failure.code)?;
                    #[cfg(feature = "test-support")]
                    self.pause_test_barrier(
                        HarnessDispatcherTestBarrierPoint::BeforeCommandTerminal,
                    )
                    .await;
                    failure_or_audit_late(&self.kernel, &execution.task.principal, &failure)
                        .await?;
                }
                #[cfg(feature = "test-support")]
                self.pause_test_barrier(HarnessDispatcherTestBarrierPoint::AfterCommandTerminal)
                    .await;
                self.kernel
                    .store()
                    .settle_harness_invocation(
                        &invocation.invocation_id,
                        invocation.attempt,
                        HarnessInvocationState::Failed,
                        &terminal_key,
                        &terminal_payload,
                    )
                    .await?;
                Ok(())
            }
            HarnessTerminal::OutcomeUnknown(_) => {
                self.settle_outcome_unknown(
                    execution,
                    claimed,
                    &invocation.invocation_id,
                    invocation.attempt,
                )
                .await
            }
        }
    }

    async fn wait_for_command_cancellation(
        &self,
        command_id: &crate::AgentCommandId,
    ) -> Result<(), StoreError> {
        loop {
            if self.command_is_cancelled(command_id).await? {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    async fn command_is_cancelled(
        &self,
        command_id: &crate::AgentCommandId,
    ) -> Result<bool, StoreError> {
        #[cfg(feature = "test-support")]
        self.fail_test_fault(HarnessDispatcherTestFaultPoint::CancellationPoll)?;
        let state: String = sqlx::query_scalar("SELECT state FROM agent_commands WHERE id = $1")
            .bind(command_id.as_uuid())
            .fetch_one(self.kernel.store().pool())
            .await?;
        Ok(state == "cancelled")
    }

    async fn settle_late_terminal_after_cancel(
        &self,
        execution: &crate::AgentExecutionView,
        claimed: &crate::AgentCommandView,
        invocation: &HarnessInvocationView,
        terminal: HarnessTerminal,
    ) -> Result<(), StoreError> {
        let terminal_key = terminal_idempotency_key(&invocation.invocation_id);
        if !invocation.terminal {
            self.kernel
                .store()
                .settle_harness_invocation(
                    &invocation.invocation_id,
                    invocation.attempt,
                    HarnessInvocationState::Cancelled,
                    &terminal_key,
                    &serde_json::json!({"type": "cancelled"}),
                )
                .await?;
        }
        match terminal {
            HarnessTerminal::Completed(output) => {
                let completion = CompleteAgentCommand {
                    session_id: execution.task.session_id.clone(),
                    task_id: claimed.task_id.clone(),
                    command_id: claimed.id.clone(),
                    expected_command_revision: claimed.revision,
                    idempotency_key: idempotency_key(format!(
                        "harness-result:{}",
                        invocation.invocation_id.as_uuid()
                    ))?,
                    event: RuntimeEvent::HarnessResult {
                        event_id: format!("harness-result:{}", invocation.invocation_id.as_uuid()),
                        command_key: claimed.key.clone(),
                        outcome: output.outcome,
                        fields: output.fields,
                        evidence_id: EvidenceId::new(invocation.invocation_id.as_uuid()),
                        history: output.history,
                    },
                };
                self.kernel
                    .store()
                    .audit_late_agent_command_completion(&execution.task.principal, &completion)
                    .await
            }
            HarnessTerminal::Cancelled => {
                let failure =
                    failure_request(execution, claimed, &terminal_key, "harness_cancelled")?;
                self.kernel
                    .store()
                    .audit_late_agent_command_failure(&execution.task.principal, &failure)
                    .await
            }
            HarnessTerminal::Retryable(failure)
            | HarnessTerminal::Failed(failure)
            | HarnessTerminal::OutcomeUnknown(failure) => {
                let transport = self
                    .kernel
                    .store()
                    .harness_plugin_transport(&invocation.profile_id)
                    .await?;
                let code = if is_builtin_command_unavailable(transport, &failure) {
                    "runtime_command_unavailable"
                } else {
                    failure.code
                };
                let failure = failure_request(execution, claimed, &terminal_key, code)?;
                self.kernel
                    .store()
                    .audit_late_agent_command_failure(&execution.task.principal, &failure)
                    .await
            }
        }
    }

    async fn settle_outcome_unknown(
        &self,
        execution: &crate::AgentExecutionView,
        claimed: &crate::AgentCommandView,
        invocation_id: &HarnessInvocationId,
        attempt: u64,
    ) -> Result<(), StoreError> {
        let terminal_key = terminal_idempotency_key(invocation_id);
        let failure =
            failure_request(execution, claimed, &terminal_key, "harness_outcome_unknown")?;
        #[cfg(feature = "test-support")]
        self.pause_test_barrier(HarnessDispatcherTestBarrierPoint::BeforeCommandTerminal)
            .await;
        failure_or_audit_late(&self.kernel, &execution.task.principal, &failure).await?;
        #[cfg(feature = "test-support")]
        self.pause_test_barrier(HarnessDispatcherTestBarrierPoint::AfterCommandTerminal)
            .await;
        self.kernel
            .store()
            .settle_harness_invocation(
                invocation_id,
                attempt,
                HarnessInvocationState::OutcomeUnknown,
                &terminal_key,
                &canonical_outcome_unknown_terminal_payload(),
            )
            .await?;
        Ok(())
    }

    async fn settle_pre_accept_exhausted(
        &self,
        execution: &crate::AgentExecutionView,
        claimed: &crate::AgentCommandView,
        invocation: &HarnessInvocationView,
    ) -> Result<(), StoreError> {
        let Some((request_digest, payload)) = self
            .kernel
            .store()
            .harness_pre_accept_exhaustion(&invocation.invocation_id)
            .await?
        else {
            return Err(StoreError::RevisionConflict);
        };
        if request_digest != terminal_idempotency_key(&invocation.invocation_id) {
            return Err(StoreError::IdempotencyConflict);
        }
        self.settle_harness_terminal(
            execution,
            claimed,
            invocation,
            failed_terminal_from_payload(&payload)?,
        )
        .await
    }

    async fn advance_stale_pre_accept_attempt(
        &self,
        invocation: &HarnessInvocationView,
    ) -> Result<HarnessInvocationView, StoreError> {
        let terminal = HarnessTerminal::Failed(HarnessFailure::new(
            "harness_failed",
            "stale harness process reservation was consumed before recovery",
        ));
        let terminal_key = terminal_idempotency_key(&invocation.invocation_id);
        let terminal_payload = terminal_payload(&terminal);
        self.kernel
            .store()
            .record_harness_retryable_failure_with_stored_limit(
                &invocation.invocation_id,
                invocation.attempt,
                &terminal_key,
                &terminal_payload,
            )
            .await
    }
}

fn is_builtin_command_unavailable(transport: HarnessTransport, failure: &HarnessFailure) -> bool {
    transport == HarnessTransport::Builtin && failure.code == "harness_capability_unsupported"
}

fn lifecycle_failure(terminal: &HarnessTerminal) -> &HarnessFailure {
    match terminal {
        HarnessTerminal::Retryable(failure)
        | HarnessTerminal::Failed(failure)
        | HarnessTerminal::OutcomeUnknown(failure) => failure,
        HarnessTerminal::Cancelled => {
            static CANCELLED: std::sync::LazyLock<HarnessFailure> =
                std::sync::LazyLock::new(|| {
                    HarnessFailure::new(
                        "harness_cancelled",
                        "harness lifecycle was cancelled during subprocess shutdown",
                    )
                });
            &CANCELLED
        }
        HarnessTerminal::Completed(_) => {
            static MISMATCH: std::sync::LazyLock<HarnessFailure> = std::sync::LazyLock::new(|| {
                HarnessFailure::new(
                    "harness_failed",
                    "harness lifecycle completion changed after result settlement",
                )
            });
            &MISMATCH
        }
    }
}

struct PreparedHarnessTerminalJournal<'a> {
    invocation: &'a HarnessInvocationView,
}

impl<'a> PreparedHarnessTerminalJournal<'a> {
    fn new(invocation: &'a HarnessInvocationView) -> Self {
        Self { invocation }
    }
}

#[async_trait::async_trait]
impl HarnessTerminalJournal for PreparedHarnessTerminalJournal<'_> {
    type Error = HarnessDispatcherError;

    async fn terminal(
        &self,
        invocation_id: &HarnessInvocationId,
    ) -> Result<Option<HarnessTerminal>, Self::Error> {
        if self.invocation.invocation_id != *invocation_id {
            return Err(StoreError::InvalidData(
                "terminal journal invocation identity drifted".to_owned(),
            )
            .into());
        }
        self.invocation
            .terminal
            .then(|| terminal_from_record(self.invocation))
            .transpose()
            .map_err(Into::into)
    }
}

struct ActiveDispatchGuard {
    active: Arc<Mutex<BTreeSet<HarnessInvocationId>>>,
    invocation_id: HarnessInvocationId,
}

impl ActiveDispatchGuard {
    fn reserve(
        active: Arc<Mutex<BTreeSet<HarnessInvocationId>>>,
        invocation_id: &HarnessInvocationId,
    ) -> Option<Self> {
        let mut entries = active
            .lock()
            .expect("dispatcher active lock is not poisoned");
        if !entries.insert(invocation_id.clone()) {
            return None;
        }
        drop(entries);
        Some(Self {
            active,
            invocation_id: invocation_id.clone(),
        })
    }
}

impl Drop for ActiveDispatchGuard {
    fn drop(&mut self) {
        self.active
            .lock()
            .expect("dispatcher active lock is not poisoned")
            .remove(&self.invocation_id);
    }
}

#[cfg(feature = "test-support")]
struct FaultInjectingHarnessEventSink {
    inner: Arc<dyn HarnessEventSink>,
    fault: Arc<HarnessDispatcherTestFault>,
}

#[cfg(feature = "test-support")]
#[async_trait::async_trait]
impl HarnessEventSink for FaultInjectingHarnessEventSink {
    async fn append(&self, event: HarnessEventEnvelope) -> Result<(), HarnessFailure> {
        self.fault
            .fail(HarnessDispatcherTestFaultPoint::EventPersistence)
            .map_err(|error| HarnessFailure::new("harness_outcome_unknown", error.to_string()))?;
        self.inner.append(event).await
    }
}

fn owned_pre_accept_failure() -> HarnessTerminal {
    HarnessTerminal::Failed(HarnessFailure::new(
        "harness_failed",
        "owned harness reservation failed before durable acceptance",
    ))
}

fn terminal_payload(terminal: &HarnessTerminal) -> serde_json::Value {
    match terminal {
        HarnessTerminal::Completed(output) => serde_json::json!({
            "type": "completed",
            "outcome": output.outcome,
            "fields": output.fields,
            "history": output.history,
        }),
        HarnessTerminal::Cancelled => serde_json::json!({"type": "cancelled"}),
        HarnessTerminal::Retryable(failure) | HarnessTerminal::Failed(failure) => {
            serde_json::json!({"type": "failed", "code": failure.code, "detail": failure.detail})
        }
        HarnessTerminal::OutcomeUnknown(failure) => serde_json::json!({
            "type": "outcome_unknown",
            "code": failure.code,
            "detail": failure.detail,
        }),
    }
}

fn terminal_from_record(
    invocation: &crate::store::HarnessInvocationView,
) -> Result<HarnessTerminal, StoreError> {
    let payload = invocation.terminal_payload.as_ref().ok_or_else(|| {
        StoreError::InvalidData("terminal harness invocation payload is absent".to_owned())
    })?;
    let kind = payload
        .get("type")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| {
            StoreError::InvalidData("terminal harness invocation payload is malformed".to_owned())
        })?;
    match kind {
        "completed" if invocation.state == HarnessInvocationState::Completed => Ok(
            HarnessTerminal::Completed(crate::harness::HarnessInvocationOutput {
                outcome: payload
                    .get("outcome")
                    .and_then(serde_json::Value::as_str)
                    .ok_or_else(|| {
                        StoreError::InvalidData(
                            "terminal completed outcome is malformed".to_owned(),
                        )
                    })?
                    .to_owned(),
                fields: payload.get("fields").cloned().ok_or_else(|| {
                    StoreError::InvalidData("terminal completed fields are malformed".to_owned())
                })?,
                history: serde_json::from_value(payload.get("history").cloned().ok_or_else(
                    || {
                        StoreError::InvalidData(
                            "terminal completed history is malformed".to_owned(),
                        )
                    },
                )?)
                .map_err(|error| StoreError::InvalidData(error.to_string()))?,
            }),
        ),
        "cancelled" if invocation.state == HarnessInvocationState::Cancelled => {
            Ok(HarnessTerminal::Cancelled)
        }
        "failed" if invocation.state == HarnessInvocationState::Failed => {
            Ok(HarnessTerminal::Failed(HarnessFailure::new(
                terminal_code(payload)?,
                terminal_detail(payload)?,
            )))
        }
        "outcome_unknown" if invocation.state == HarnessInvocationState::OutcomeUnknown => {
            Ok(HarnessTerminal::OutcomeUnknown(HarnessFailure::new(
                terminal_code(payload)?,
                terminal_detail(payload)?,
            )))
        }
        _ => Err(StoreError::InvalidData(
            "terminal harness invocation payload conflicts with its state".to_owned(),
        )),
    }
}

fn terminal_code(payload: &serde_json::Value) -> Result<&'static str, StoreError> {
    match payload.get("code").and_then(serde_json::Value::as_str) {
        Some("harness_profile_unavailable") => Ok("harness_profile_unavailable"),
        Some("harness_protocol_incompatible") => Ok("harness_protocol_incompatible"),
        Some("harness_capability_unsupported") => Ok("harness_capability_unsupported"),
        Some("harness_permission_rejected") => Ok("harness_permission_rejected"),
        Some("harness_cancelled") => Ok("harness_cancelled"),
        Some("harness_failed") => Ok("harness_failed"),
        Some("harness_outcome_unknown") => Ok("harness_outcome_unknown"),
        _ => Err(StoreError::InvalidData(
            "terminal harness failure code is malformed".to_owned(),
        )),
    }
}

fn terminal_detail(payload: &serde_json::Value) -> Result<&str, StoreError> {
    payload
        .get("detail")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| {
            StoreError::InvalidData("terminal harness failure detail is malformed".to_owned())
        })
}

fn failed_terminal_from_payload(
    payload: &serde_json::Value,
) -> Result<HarnessTerminal, StoreError> {
    if payload.get("type").and_then(serde_json::Value::as_str) != Some("failed") {
        return Err(StoreError::InvalidData(
            "exhausted harness terminal payload is malformed".to_owned(),
        ));
    }
    Ok(HarnessTerminal::Failed(HarnessFailure::new(
        terminal_code(payload)?,
        terminal_detail(payload)?,
    )))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum DispatchRoute {
    Harness,
    ContextReceipt,
    EventWait,
    Unavailable,
    InternalAuthority,
}

fn dispatch_route(payload: &KernelCommandPayload) -> DispatchRoute {
    match payload {
        KernelCommandPayload::InvokeHarness(_) => DispatchRoute::Harness,
        KernelCommandPayload::WaitForEvent(_) => DispatchRoute::EventWait,
        KernelCommandPayload::RequestContext(_) => DispatchRoute::ContextReceipt,
        KernelCommandPayload::RequestApproval(_) => DispatchRoute::Unavailable,
        KernelCommandPayload::CompleteGoal(_)
        | KernelCommandPayload::BlockGoal(_)
        | KernelCommandPayload::FailTask(_) => DispatchRoute::InternalAuthority,
    }
}

fn failure_request(
    execution: &crate::AgentExecutionView,
    claimed: &crate::AgentCommandView,
    prefix: &str,
    code: &str,
) -> Result<FailAgentCommand, StoreError> {
    Ok(FailAgentCommand {
        session_id: execution.task.session_id.clone(),
        task_id: claimed.task_id.clone(),
        command_id: claimed.id.clone(),
        expected_command_revision: claimed.revision,
        idempotency_key: idempotency_key(prefix.to_owned())?,
        code: code.to_owned(),
    })
}

fn idempotency_key(value: String) -> Result<IdempotencyKey, StoreError> {
    IdempotencyKey::new(value).map_err(|error| StoreError::InvalidData(error.to_string()))
}

fn is_late_terminal(error: &StoreError) -> bool {
    matches!(
        error,
        StoreError::AgentTaskAlreadyTerminal | StoreError::GoalAlreadyTerminal
    )
}

async fn complete_or_audit_late(
    kernel: &AgentKernel,
    principal: &PrincipalId,
    completion: &CompleteAgentCommand,
) -> Result<(), StoreError> {
    match kernel.complete_command(principal, completion.clone()).await {
        Ok(_) => Ok(()),
        Err(error) if is_late_terminal(&error) => {
            kernel
                .store()
                .audit_late_agent_command_completion(principal, completion)
                .await
        }
        Err(error) => Err(error),
    }
}

async fn unavailable_or_audit_late(
    kernel: &AgentKernel,
    principal: &PrincipalId,
    failure: &FailAgentCommand,
) -> Result<(), StoreError> {
    match kernel
        .store()
        .fail_unavailable_agent_command(principal, failure)
        .await
    {
        Ok(_) => Ok(()),
        Err(error) if is_late_terminal(&error) => {
            kernel
                .store()
                .audit_late_agent_command_failure(principal, failure)
                .await
        }
        Err(error) => Err(error),
    }
}

async fn failure_or_audit_late(
    kernel: &AgentKernel,
    principal: &PrincipalId,
    failure: &FailAgentCommand,
) -> Result<(), StoreError> {
    match kernel.fail_command(principal, failure.clone()).await {
        Ok(_) => Ok(()),
        Err(error) if is_late_terminal(&error) => {
            kernel
                .store()
                .audit_late_agent_command_failure(principal, failure)
                .await
        }
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::sync::{Arc, Mutex};

    use super::{
        ActiveDispatchGuard, DispatchRoute, dispatch_route, is_builtin_command_unavailable,
        terminal_from_record,
    };
    use crate::harness::{
        HarnessFailure, HarnessInvocationId, HarnessProfileId, HarnessTerminal, HarnessTransport,
    };
    use crate::store::{HarnessInvocationState, HarnessInvocationView};
    use crate::{
        AgentCommandId, ClosedSchema, KernelCommandPayload, RequestApproval, RequestContext,
        WaitForEvent,
    };
    use serde_json::json;

    #[test]
    fn connector_commands_use_their_own_paths_while_approval_stays_unavailable() {
        assert_eq!(
            dispatch_route(&KernelCommandPayload::RequestContext(RequestContext {
                evidence_type: "github.context".to_owned(),
                subject: json!({}),
            })),
            DispatchRoute::ContextReceipt
        );
        assert_eq!(
            dispatch_route(&KernelCommandPayload::RequestApproval(RequestApproval {
                question: "Continue?".to_owned(),
                answer_schema: ClosedSchema::string(),
            })),
            DispatchRoute::Unavailable
        );
        assert_eq!(
            dispatch_route(&KernelCommandPayload::WaitForEvent(WaitForEvent {
                event_type: "github.changed.v1".to_owned(),
                correlation: json!([]),
            })),
            DispatchRoute::EventWait
        );
    }

    #[test]
    fn only_builtin_capability_failure_restores_the_slice_two_unavailable_command_contract() {
        let unsupported = HarnessFailure::new("harness_capability_unsupported", "model_tool_calls");
        assert!(is_builtin_command_unavailable(
            HarnessTransport::Builtin,
            &unsupported,
        ));
        assert!(!is_builtin_command_unavailable(
            HarnessTransport::AcpStdio,
            &unsupported,
        ));
        assert!(!is_builtin_command_unavailable(
            HarnessTransport::Builtin,
            &HarnessFailure::new("harness_failed", "definitive failure"),
        ));
    }

    #[test]
    fn active_dispatch_guard_allows_exactly_one_concurrent_owner() {
        let active = Arc::new(Mutex::new(BTreeSet::new()));
        let invocation = HarnessInvocationId::new(uuid::Uuid::now_v7());
        let first = ActiveDispatchGuard::reserve(active.clone(), &invocation)
            .expect("first dispatcher owns the invocation");
        assert!(ActiveDispatchGuard::reserve(active.clone(), &invocation).is_none());
        drop(first);
        assert!(ActiveDispatchGuard::reserve(active, &invocation).is_some());
    }

    #[test]
    fn terminal_payload_reconstruction_preserves_completed_and_failed_kernel_inputs() {
        let invocation_id = HarnessInvocationId::new(uuid::Uuid::now_v7());
        let completed = terminal_from_record(&HarnessInvocationView {
            invocation_id: invocation_id.clone(),
            command_id: AgentCommandId::new(uuid::Uuid::now_v7()),
            command_revision: 0,
            profile_id: HarnessProfileId::new("builtin-v1").unwrap(),
            profile_digest: "sha256:profile".to_owned(),
            payload_digest: "sha256:payload".to_owned(),
            state: HarnessInvocationState::Completed,
            attempt: 0,
            prompt_accepted: true,
            terminal: true,
            terminal_request_digest: Some(format!("harness-terminal:{}", invocation_id.as_uuid())),
            terminal_payload: Some(json!({
                "type":"completed",
                "outcome":"ok",
                "fields":{"answer":"replayed"},
                "history":[],
            })),
        })
        .unwrap();
        assert!(matches!(completed, HarnessTerminal::Completed(output)
            if output.outcome == "ok" && output.fields == json!({"answer":"replayed"})));

        let failed = terminal_from_record(&HarnessInvocationView {
            invocation_id,
            command_id: AgentCommandId::new(uuid::Uuid::now_v7()),
            command_revision: 0,
            profile_id: HarnessProfileId::new("builtin-v1").unwrap(),
            profile_digest: "sha256:profile".to_owned(),
            payload_digest: "sha256:payload".to_owned(),
            state: HarnessInvocationState::Failed,
            attempt: 0,
            prompt_accepted: false,
            terminal: true,
            terminal_request_digest: Some("harness-terminal:test".to_owned()),
            terminal_payload: Some(json!({
                "type":"failed",
                "code":"harness_failed",
                "detail":"replayed failure",
            })),
        })
        .unwrap();
        assert!(matches!(failed, HarnessTerminal::Failed(failure)
            if failure.code == "harness_failed" && failure.detail == "replayed failure"));
    }
}
