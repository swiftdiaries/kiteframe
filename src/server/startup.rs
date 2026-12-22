use std::sync::{Arc, atomic::AtomicBool};

use crate::harness::DenyAllHarnessApprovals;
use crate::protocol::transport::{BearerAuthenticator, RemoteService};
use crate::{
    Application, ContextResultDispatcher, Engine, EngineConfig, EventWaitDispatcher, HarnessConfig,
    HarnessMode, HarnessRecoveryReport, McpLimits, McpManager, PersistedAuthorizer, PostgresStore,
};

use super::harness_registry::{builtin_profile_from_attestation, configured_harness_registry};
use super::model_health::{ModelHealthMonitor, update_model_health};
use super::remote::run_remote;
use super::stdio::run_stdio;

/// Runs the harness server for `config` until it shuts down.
///
/// Fails before serving when this build has no valid
/// `KITEFRAME_SOURCE_REVISION`, the database is unreachable, another harness
/// holds the database process lock, or startup recovery fails. Once serving,
/// it returns when a shutdown signal arrives, the transport or the scheduler
/// stops, or the process lock is lost, which is an error.
pub async fn run(config: HarnessConfig) -> Result<(), Box<dyn std::error::Error>> {
    let external_harness_commands = config.external_harness_commands();
    let external_harness_environments = config.external_harness_environments();
    let builtin_profile =
        builtin_profile_from_attestation(option_env!("KITEFRAME_SOURCE_REVISION"))?;
    let harness_routes = config.harness_routes(builtin_profile.id.clone());
    let store = Arc::new(
        PostgresStore::connect_with_limits(&config.database_url, config.store_limits).await?,
    );
    let mut process_lock = store.acquire_process_lock().await?;
    let running = async move {
        let model = config.model.clone().connect()?;
        let mcp = Arc::new(McpManager::with_store(McpLimits::default(), store.clone()));
        let engine = Arc::new(Engine {
            store: store.clone(),
            model: model.clone(),
            tools: mcp.clone(),
            authorizer: Arc::new(PersistedAuthorizer::new(store.clone())),
            config: EngineConfig::default(),
        });
        let recovery = engine.recover().await?;
        tracing::info!(
            model_attempts_requeued = recovery.model_attempts_requeued,
            tools_recovered = recovery.tools_recovered,
            tools_requeued = recovery.tools_requeued,
            sessions_waiting_for_mcp = recovery.sessions_waiting_for_mcp,
            outcomes_unknown = recovery.outcomes_unknown,
            "startup recovery complete"
        );
        let application = Application::new(store.clone(), engine.clone()).with_mcp_manager(mcp);
        let agent_recovery = application
            .agent_kernel()
            .recover(engine.config.scheduler_batch_size)
            .await?;
        tracing::info!(
            pending = agent_recovery.pending,
            claimed = agent_recovery.claimed,
            "agent command recovery complete"
        );
        let recovery_limit = engine.config.scheduler_batch_size.clamp(1, 256);
        let recovery_limit_count = u64::try_from(recovery_limit).expect("positive recovery limit");
        let event_wait_recovery = EventWaitDispatcher::new(application.agent_kernel())
            .recover(recovery_limit)
            .await?;
        tracing::info!(
            reconciled = event_wait_recovery.reconciled,
            resumed = event_wait_recovery.resumed,
            skipped = event_wait_recovery.skipped,
            "event wait recovery complete"
        );
        let context_result_recovery = ContextResultDispatcher::new(application.agent_kernel())
            .recover(recovery_limit)
            .await?;
        tracing::info!(
            resumed = context_result_recovery.resumed,
            skipped = context_result_recovery.skipped,
            "context result recovery complete"
        );
        let harness_registry = configured_harness_registry(
            store.clone(),
            model.clone(),
            builtin_profile,
            external_harness_commands,
            external_harness_environments,
        )
        .await?;
        let agent_dispatcher = Arc::new(application.agent_kernel().with_harness_registry_routes(
            harness_registry,
            Arc::new(DenyAllHarnessApprovals),
            harness_routes,
        ));
        let mut harness_recovery = HarnessRecoveryReport::default();
        loop {
            let page = agent_dispatcher
                .recover_harness_invocations(recovery_limit)
                .await?;
            let page_count = page.retryable_pre_accept + page.outcome_unknown + page.terminal;
            harness_recovery.retryable_pre_accept += page.retryable_pre_accept;
            harness_recovery.outcome_unknown += page.outcome_unknown;
            harness_recovery.terminal += page.terminal;
            if page_count < recovery_limit_count {
                break;
            }
        }
        tracing::info!(
            retryable_pre_accept = harness_recovery.retryable_pre_accept,
            outcome_unknown = harness_recovery.outcome_unknown,
            terminal = harness_recovery.terminal,
            "harness invocation recovery complete"
        );
        let application = Arc::new(application);

        match config.mode {
            HarnessMode::Stdio => {
                let principal = config
                    .local_principal
                    .expect("validated stdio configuration has a local principal");
                run_stdio(
                    application,
                    engine,
                    agent_dispatcher,
                    principal,
                    config.acp_v2_enabled,
                )
                .await?;
            }
            HarnessMode::Server { bind } => {
                let max_remote_connections = config.max_remote_connections;
                let model_ready = Arc::new(AtomicBool::new(false));
                update_model_health(model.as_ref(), &model_ready).await;
                let _model_health_monitor =
                    ModelHealthMonitor::start(model.clone(), model_ready.clone());
                let authenticator = Arc::new(BearerAuthenticator::new(
                    config
                        .bearer_bindings
                        .into_iter()
                        .map(|binding| (binding.secret, binding.principal)),
                )?);
                let remote = RemoteService::with_v2_and_limit(
                    application,
                    authenticator,
                    store,
                    model_ready,
                    config.acp_v2_enabled,
                    max_remote_connections,
                );
                run_remote(bind, remote, engine, agent_dispatcher).await?;
            }
        }
        Ok::<(), Box<dyn std::error::Error>>(())
    };
    tokio::pin!(running);
    tokio::select! {
        result = &mut running => result?,
        error = process_lock.wait_for_loss() => return Err(error.into()),
    }
    Ok(())
}
