use std::{io, net::SocketAddr, sync::Arc};

use tokio::sync::watch;

use crate::protocol::transport::RemoteService;
use crate::{AgentCommandDispatcher, Engine};

use super::scheduler::{SchedulerError, run_scheduler};
use super::shutdown::{SHUTDOWN_GRACE, shutdown_signal, wait_for_shutdown};

/// Serves remote ACP on `bind` beside the scheduler and marks the service
/// ready once both run. When either stops, or a shutdown signal arrives, the
/// other gets `SHUTDOWN_GRACE` to finish; the first error is returned.
pub(super) async fn run_remote(
    bind: SocketAddr,
    remote: RemoteService,
    engine: Arc<Engine>,
    agent_dispatcher: Arc<AgentCommandDispatcher>,
) -> Result<(), Box<dyn std::error::Error>> {
    let listener = tokio::net::TcpListener::bind(bind).await?;
    let local_address = listener.local_addr()?;
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let mut server_shutdown = shutdown_rx.clone();
    let router = remote.router();
    let mut serving = Box::pin(async move {
        axum::serve(listener, router)
            .with_graceful_shutdown(async move {
                wait_for_shutdown(&mut server_shutdown).await;
            })
            .await
    });
    let mut scheduling = Box::pin(run_scheduler(engine, agent_dispatcher, shutdown_rx));
    remote.mark_ready();
    tracing::info!(bind = %local_address, "remote ACP service ready");

    enum StopReason {
        Signal(io::Result<()>),
        Server(io::Result<()>),
        Scheduler(Result<(), SchedulerError>),
    }
    let reason = tokio::select! {
        signal = shutdown_signal() => StopReason::Signal(signal),
        result = &mut serving => StopReason::Server(result),
        result = &mut scheduling => StopReason::Scheduler(result),
    };
    remote.begin_shutdown();
    shutdown_tx.send_replace(true);

    match reason {
        StopReason::Signal(result) => {
            result?;
            let (server, scheduler) = tokio::join!(
                tokio::time::timeout(SHUTDOWN_GRACE, &mut serving),
                tokio::time::timeout(SHUTDOWN_GRACE, &mut scheduling),
            );
            match server {
                Ok(result) => result?,
                Err(_) => tracing::warn!("remote ACP service exceeded shutdown grace period"),
            }
            match scheduler {
                Ok(result) => result?,
                Err(_) => tracing::warn!("scheduler exceeded shutdown grace period"),
            }
        }
        StopReason::Server(result) => {
            result?;
            match tokio::time::timeout(SHUTDOWN_GRACE, &mut scheduling).await {
                Ok(result) => result?,
                Err(_) => tracing::warn!("scheduler exceeded shutdown grace period"),
            }
        }
        StopReason::Scheduler(result) => {
            result?;
            match tokio::time::timeout(SHUTDOWN_GRACE, &mut serving).await {
                Ok(result) => result?,
                Err(_) => tracing::warn!("remote ACP service exceeded shutdown grace period"),
            }
        }
    }
    tracing::info!("service shutdown complete");
    Ok(())
}
