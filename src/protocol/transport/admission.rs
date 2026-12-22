use std::sync::{Arc, Mutex};

pub(super) struct AdmissionReservation {
    state: Mutex<AdmissionReservationState>,
}

// A request-local reservation is the only pre-factory owner. Its state becomes
// unclaimable before either admission resource is released.
enum AdmissionReservationState {
    Reserved {
        permit: tokio::sync::OwnedSemaphorePermit,
        gate: tokio::sync::OwnedMutexGuard<()>,
    },
    Claimed,
    Cancelled,
}

impl AdmissionReservation {
    fn new(
        permit: tokio::sync::OwnedSemaphorePermit,
        gate: tokio::sync::OwnedMutexGuard<()>,
    ) -> Self {
        Self {
            state: Mutex::new(AdmissionReservationState::Reserved { permit, gate }),
        }
    }

    pub(super) fn claim(&self) -> Option<tokio::sync::OwnedSemaphorePermit> {
        self.claim_before_gate_release(|| {})
    }

    fn claim_before_gate_release(
        &self,
        before_gate_release: impl FnOnce(),
    ) -> Option<tokio::sync::OwnedSemaphorePermit> {
        let mut state = self
            .state
            .lock()
            .expect("ACP admission reservation poisoned");
        if !matches!(*state, AdmissionReservationState::Reserved { .. }) {
            return None;
        }
        let AdmissionReservationState::Reserved { permit, gate } =
            std::mem::replace(&mut *state, AdmissionReservationState::Claimed)
        else {
            unreachable!("reservation state checked above");
        };
        drop(state);
        before_gate_release();
        drop(gate);
        Some(permit)
    }

    fn cancel(&self) {
        self.cancel_before_gate_release(|| {});
    }

    fn cancel_before_gate_release(&self, before_gate_release: impl FnOnce()) {
        let mut state = self
            .state
            .lock()
            .expect("ACP admission reservation poisoned");
        if !matches!(*state, AdmissionReservationState::Reserved { .. }) {
            return;
        }
        let AdmissionReservationState::Reserved { permit, gate } =
            std::mem::replace(&mut *state, AdmissionReservationState::Cancelled)
        else {
            unreachable!("reservation state checked above");
        };
        drop(state);
        drop(permit);
        before_gate_release();
        drop(gate);
    }
}

pub(super) struct AdmissionCleanup {
    reservation: Arc<AdmissionReservation>,
    armed: bool,
}

impl AdmissionCleanup {
    pub(super) fn new(
        permit: tokio::sync::OwnedSemaphorePermit,
        gate: tokio::sync::OwnedMutexGuard<()>,
    ) -> (Arc<AdmissionReservation>, Self) {
        let reservation = Arc::new(AdmissionReservation::new(permit, gate));
        (
            reservation.clone(),
            Self {
                reservation,
                armed: true,
            },
        )
    }

    pub(super) fn reap_after(self, delay: std::time::Duration) {
        let _reaper = self.reap_when(async move {
            tokio::time::sleep(delay).await;
        });
    }

    fn reap_when(
        mut self,
        ready: impl std::future::Future<Output = ()> + Send + 'static,
    ) -> tokio::task::JoinHandle<()> {
        self.armed = false;
        let reservation = self.reservation.clone();
        tokio::spawn(async move {
            ready.await;
            reservation.cancel();
        })
    }
}

impl Drop for AdmissionCleanup {
    fn drop(&mut self) {
        if self.armed {
            self.reservation.cancel();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::AdmissionCleanup;

    async fn admission_reservation() -> (
        Arc<super::AdmissionReservation>,
        AdmissionCleanup,
        Arc<tokio::sync::Semaphore>,
        Arc<tokio::sync::Mutex<()>>,
    ) {
        let admission = Arc::new(tokio::sync::Semaphore::new(1));
        let gate = Arc::new(tokio::sync::Mutex::new(()));
        let permit = admission
            .clone()
            .try_acquire_owned()
            .expect("admission permit");
        let gate_guard = gate.clone().lock_owned().await;
        let (reservation, cleanup) = AdmissionCleanup::new(permit, gate_guard);
        (reservation, cleanup, admission, gate)
    }

    #[tokio::test]
    async fn cancellation_before_websocket_dispatch_releases_permit_and_gate() {
        let (reservation, cleanup, admission, gate) = admission_reservation().await;
        let (waiting_tx, waiting_rx) = tokio::sync::oneshot::channel();
        let waiter_admission = admission.clone();
        let waiter = tokio::spawn(async move {
            waiting_tx.send(()).expect("signal waiter");
            let _gate = gate.lock_owned().await;
            assert!(reservation.claim().is_none());
            assert_eq!(waiter_admission.available_permits(), 1);
            waiter_admission
                .try_acquire_owned()
                .expect("permit must be restored before gate release")
        });

        waiting_rx.await.expect("waiter started");
        assert!(
            !waiter.is_finished(),
            "the reservation must still own the gate"
        );
        drop(cleanup);
        let permit = waiter.await.expect("admission waiter");
        assert_eq!(admission.available_permits(), 0);
        drop(permit);
        assert_eq!(admission.available_permits(), 1);
    }

    #[tokio::test]
    async fn factory_claim_before_cleanup_transfers_the_permit_exactly_once() {
        let (reservation, cleanup, admission, gate) = admission_reservation().await;

        let permit = reservation
            .claim_before_gate_release(|| {
                assert!(reservation.claim().is_none());
                assert_eq!(admission.available_permits(), 0);
                assert!(gate.clone().try_lock_owned().is_err());
                drop(cleanup);
            })
            .expect("factory claims reservation");

        assert!(reservation.claim().is_none());
        assert_eq!(admission.available_permits(), 0);
        assert!(gate.clone().try_lock_owned().is_ok());
        drop(permit);
        assert_eq!(admission.available_permits(), 1);
    }

    #[tokio::test]
    async fn cleanup_before_factory_makes_the_reservation_unclaimable() {
        let (reservation, cleanup, admission, gate) = admission_reservation().await;

        reservation.cancel_before_gate_release(|| {
            assert!(reservation.claim().is_none());
            assert_eq!(admission.available_permits(), 1);
            assert!(gate.clone().try_lock_owned().is_err());
        });
        drop(cleanup);

        assert!(reservation.claim().is_none());
        assert_eq!(admission.available_permits(), 1);
        assert!(gate.try_lock_owned().is_ok());
    }

    #[tokio::test]
    async fn late_factory_cannot_claim_the_next_websocket_reservation() {
        let (old_reservation, old_cleanup, admission, gate) = admission_reservation().await;
        drop(old_cleanup);

        let next_gate = gate.clone().lock_owned().await;
        let next_permit = admission
            .clone()
            .try_acquire_owned()
            .expect("next admission permit");
        let (next_reservation, next_cleanup) = AdmissionCleanup::new(next_permit, next_gate);

        assert!(old_reservation.claim().is_none());
        assert_eq!(admission.available_permits(), 0);
        let claimed = next_reservation
            .claim()
            .expect("next factory claims only its own reservation");
        drop(next_cleanup);
        assert_eq!(admission.available_permits(), 0);
        drop(claimed);
        assert_eq!(admission.available_permits(), 1);
    }

    #[tokio::test]
    async fn post_upgrade_reaper_wins_before_a_delayed_factory() {
        let (old_reservation, old_cleanup, admission, gate) = admission_reservation().await;
        let (reap_tx, reap_rx) = tokio::sync::oneshot::channel::<()>();
        let reaper = old_cleanup.reap_when(async move {
            reap_rx.await.expect("release orphan reaper");
        });
        let (next_waiting_tx, next_waiting_rx) = tokio::sync::oneshot::channel();
        let next_admission = admission.clone();
        let next_gate = gate.clone();
        let next = tokio::spawn(async move {
            next_waiting_tx.send(()).expect("signal next reservation");
            let gate_guard = next_gate.lock_owned().await;
            let permit = next_admission
                .clone()
                .try_acquire_owned()
                .expect("reaper restores capacity before releasing the gate");
            AdmissionCleanup::new(permit, gate_guard)
        });

        next_waiting_rx.await.expect("next reservation waiting");
        assert!(
            !next.is_finished(),
            "orphan reservation still owns the gate"
        );
        reap_tx.send(()).expect("run orphan reaper");
        reaper.await.expect("orphan reaper");
        let (next_reservation, next_cleanup) = next.await.expect("next reservation");

        assert!(old_reservation.claim().is_none());
        assert_eq!(admission.available_permits(), 0);
        let permit = next_reservation
            .claim()
            .expect("next factory claims its exact reservation");
        drop(next_cleanup);
        assert_eq!(admission.available_permits(), 0);
        drop(permit);
        assert_eq!(admission.available_permits(), 1);
    }
}
