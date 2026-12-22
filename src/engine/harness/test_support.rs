use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

use crate::StoreError;
use crate::harness::{HarnessEventEnvelope, HarnessEventSink, HarnessFailure};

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

pub struct HarnessDispatcherTestFault {
    armed: std::sync::atomic::AtomicBool,
    pending: Mutex<BTreeSet<HarnessDispatcherTestFaultPoint>>,
    fired: Mutex<BTreeSet<HarnessDispatcherTestFaultPoint>>,
}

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

    pub(super) fn fail(&self, point: HarnessDispatcherTestFaultPoint) -> Result<(), StoreError> {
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

pub struct HarnessDispatcherTestBarrier {
    point: HarnessDispatcherTestBarrierPoint,
    entered: std::sync::atomic::AtomicBool,
    released: std::sync::atomic::AtomicBool,
    entered_notify: tokio::sync::Notify,
    release_notify: tokio::sync::Notify,
}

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

    pub(super) async fn pause(&self, point: HarnessDispatcherTestBarrierPoint) {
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

pub(super) struct FaultInjectingHarnessEventSink {
    pub(super) inner: Arc<dyn HarnessEventSink>,
    pub(super) fault: Arc<HarnessDispatcherTestFault>,
}

#[async_trait::async_trait]
impl HarnessEventSink for FaultInjectingHarnessEventSink {
    async fn append(&self, event: HarnessEventEnvelope) -> Result<(), HarnessFailure> {
        self.fault
            .fail(HarnessDispatcherTestFaultPoint::EventPersistence)
            .map_err(|error| HarnessFailure::new("harness_outcome_unknown", error.to_string()))?;
        self.inner.append(event).await
    }
}
