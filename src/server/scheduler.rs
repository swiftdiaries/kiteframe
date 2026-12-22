use std::{sync::Arc, time::Duration};

use tokio::sync::watch;

use crate::{AgentCommandDispatcher, Engine, EngineError, HarnessDispatcherError};

#[derive(Debug, thiserror::Error)]
pub enum SchedulerError {
    #[error(transparent)]
    Engine(#[from] EngineError),
    #[error(transparent)]
    Harness(#[from] HarnessDispatcherError),
}

impl SchedulerError {
    fn is_fatal(&self) -> bool {
        matches!(self, Self::Harness(error) if error.is_fatal())
    }
}

/// Ticks the engine and the agent command dispatcher until the shutdown flag
/// is set. A tick that fails is logged and retried, except a fatal harness
/// dispatcher error, which stops the loop and is returned. Setting the flag
/// drops the tick in flight, which cancels its work.
pub async fn run_scheduler(
    engine: Arc<Engine>,
    agent_dispatcher: Arc<AgentCommandDispatcher>,
    mut shutdown: watch::Receiver<bool>,
) -> Result<(), SchedulerError> {
    loop {
        if *shutdown.borrow() {
            return Ok(());
        }
        let applied = tokio::select! {
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    return Ok(());
                }
                continue;
            }
            result = async {
                let legacy = engine.tick_until_idle().await?;
                let agents = agent_dispatcher
                    .tick_agent_commands(engine.config.scheduler_batch_size)
                    .await?;
                Ok::<usize, SchedulerError>(legacy + agents)
            } => match result {
                Ok(applied) => applied,
                Err(error) if error.is_fatal() => return Err(error),
                Err(error) => {
                    tracing::warn!(error = %error, "scheduler tick failed; retaining service availability");
                    0
                }
            },
        };
        if applied == 0 {
            tokio::select! {
                changed = shutdown.changed() => {
                    if changed.is_err() || *shutdown.borrow() {
                        return Ok(());
                    }
                }
                () = tokio::time::sleep(Duration::from_millis(50)) => {}
            }
        }
    }
}
