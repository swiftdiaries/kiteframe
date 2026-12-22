use std::{io, time::Duration};

use tokio::sync::watch;

use super::PostgresStore;

/// The session advisory lock that admits one harness process per database.
/// Every release must use this value: two values let two schedulers run
/// against one database at once.
const PROCESS_LOCK_KEY: i64 = 0x4b_49_54_45_46_52_41_4d;

/// Holds the database process lock on a dedicated connection and probes that
/// connection every second. Dropping it stops the probes and returns the
/// connection to the pool still holding the lock; nothing unlocks it before
/// that connection closes.
pub(crate) struct ProcessLock {
    loss: watch::Receiver<Option<String>>,
    monitor: tokio::task::JoinHandle<()>,
}

impl PostgresStore {
    /// Takes the process lock without waiting. Fails with
    /// `io::ErrorKind::AlreadyExists` when another harness holds it.
    pub(crate) async fn acquire_process_lock(&self) -> Result<ProcessLock, io::Error> {
        let mut connection = self
            .pool()
            .acquire()
            .await
            .map_err(|error| io::Error::other(error.to_string()))?;
        let acquired = sqlx::query_scalar::<_, bool>("SELECT pg_try_advisory_lock($1)")
            .bind(PROCESS_LOCK_KEY)
            .fetch_one(&mut *connection)
            .await
            .map_err(|error| io::Error::other(error.to_string()))?;
        if !acquired {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "another Kiteframe harness holds the database process lock",
            ));
        }
        let (loss_tx, loss) = watch::channel(None);
        let monitor = tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
                let probe = sqlx::query_scalar::<_, i32>("SELECT 1").fetch_one(&mut *connection);
                match tokio::time::timeout(Duration::from_secs(5), probe).await {
                    Ok(Ok(1)) => {}
                    Ok(Ok(_)) => {
                        loss_tx.send_replace(Some(
                            "database advisory-lock connection returned an invalid probe"
                                .to_owned(),
                        ));
                        return;
                    }
                    Ok(Err(error)) => {
                        loss_tx.send_replace(Some(format!(
                            "database advisory-lock connection was lost: {error}"
                        )));
                        return;
                    }
                    Err(_) => {
                        loss_tx.send_replace(Some(
                            "database advisory-lock connection probe timed out".to_owned(),
                        ));
                        return;
                    }
                }
            }
        });
        Ok(ProcessLock { loss, monitor })
    }
}

impl ProcessLock {
    /// Resolves once the lock can no longer be trusted: its connection failed
    /// a probe, or the monitor stopped.
    pub(crate) async fn wait_for_loss(&mut self) -> io::Error {
        loop {
            if let Some(message) = self.loss.borrow().clone() {
                return io::Error::new(io::ErrorKind::ConnectionAborted, message);
            }
            if self.loss.changed().await.is_err() {
                return io::Error::new(
                    io::ErrorKind::ConnectionAborted,
                    "database advisory-lock monitor stopped",
                );
            }
        }
    }
}

impl Drop for ProcessLock {
    fn drop(&mut self) {
        self.monitor.abort();
    }
}
