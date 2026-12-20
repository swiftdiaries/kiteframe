use std::sync::Arc;

use agent_client_protocol::{ConnectTo, Stdio};
use tokio::sync::watch;

use crate::protocol::transport::AcpService;
use crate::{
    AgentCommandDispatcher, Application, AuthenticatedConnection, Engine, PrincipalId,
    TransportKind,
};

use super::scheduler::run_scheduler;
use super::shutdown::{SHUTDOWN_GRACE, shutdown_signal};

/// Serves ACP on stdin and stdout as `principal` beside the scheduler. When
/// either stops, or a shutdown signal arrives, the other gets
/// `SHUTDOWN_GRACE` to finish; the first error is returned.
pub(super) async fn run_stdio(
    application: Arc<Application>,
    engine: Arc<Engine>,
    agent_dispatcher: Arc<AgentCommandDispatcher>,
    principal: PrincipalId,
    v2_runtime_enabled: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let service = AcpService::new(
        application,
        engine.store.clone(),
        AuthenticatedConnection {
            principal,
            transport: TransportKind::Stdio,
        },
        v2_runtime_enabled,
    );
    let mut serving = Box::pin(service.clone().connect_to(Stdio::new()));
    let mut scheduling = Box::pin(run_scheduler(engine, agent_dispatcher, shutdown_rx));

    tokio::select! {
        result = &mut serving => {
            service.begin_shutdown();
            shutdown_tx.send_replace(true);
            result?;
            match tokio::time::timeout(SHUTDOWN_GRACE, &mut scheduling).await {
                Ok(result) => result?,
                Err(_) => tracing::warn!("scheduler exceeded shutdown grace period"),
            }
        }
        result = &mut scheduling => {
            service.begin_shutdown();
            shutdown_tx.send_replace(true);
            result?;
            match tokio::time::timeout(SHUTDOWN_GRACE, &mut serving).await {
                Ok(result) => result?,
                Err(_) => tracing::warn!("stdio ACP service exceeded shutdown grace period"),
            }
        }
        signal = shutdown_signal() => {
            signal?;
            service.begin_shutdown();
            shutdown_tx.send_replace(true);
            let (serving, scheduling) = tokio::join!(
                tokio::time::timeout(SHUTDOWN_GRACE, &mut serving),
                tokio::time::timeout(SHUTDOWN_GRACE, &mut scheduling),
            );
            match serving {
                Ok(result) => result?,
                Err(_) => tracing::warn!("stdio ACP service exceeded shutdown grace period"),
            }
            match scheduling {
                Ok(result) => result?,
                Err(_) => tracing::warn!("scheduler exceeded shutdown grace period"),
            }
        }
    }
    Ok(())
}
