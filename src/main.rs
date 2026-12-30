use std::{
    ffi::OsStr,
    io,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use agent_client_protocol::{ConnectTo, Stdio};
use kiteframe::config::{ExternalHarnessCommands, ExternalHarnessEnvironments};
use kiteframe::harness::{
    AcpHarnessPlugin, AcpLimits, DenyAllHarnessApprovals, HarnessProfile, HarnessRegistry,
    builtin_harness_profile,
};
use kiteframe::protocol::transport::{AcpService, BearerAuthenticator, RemoteService};
use kiteframe::store::HarnessPluginRegistration;
use kiteframe::{
    AgentCommandDispatcher, Application, AuthenticatedConnection, BuiltinHarnessPlugin,
    ContextResultDispatcher, Controller, Engine, EngineConfig, EventWaitDispatcher, HarnessConfig,
    HarnessMode, McpLimits, McpManager, PersistedAuthorizer, PostgresStore, TransportKind,
};
use kiteframe_ai::{ModelClient, ModelRequest};
use tokio::sync::watch;

const PROCESS_LOCK_KEY: i64 = 0x4b_49_54_45_46_52_41_4d;
const SHUTDOWN_GRACE: Duration = Duration::from_secs(5);
const MODEL_PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const MODEL_PROBE_INTERVAL: Duration = Duration::from_secs(30);

fn builtin_profile_from_attestation(
    source_revision: Option<&str>,
) -> Result<HarnessProfile, io::Error> {
    let source_revision = source_revision.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "KITEFRAME_SOURCE_REVISION must be set to the exact 40-hex Kiteframe commit at compile time",
        )
    })?;
    builtin_harness_profile(source_revision)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error.to_string()))
}

const CODEX_ACP_PROFILE: &[u8] = include_bytes!("../config/harness-profiles/codex-acp-v1.json");
const DEEPSEEK_ACP_PROFILE: &[u8] =
    include_bytes!("../config/harness-profiles/deepseek-harness-acp-v1.json");
const CODEX_ACP_REPOSITORY: &str = "https://github.com/zed-industries/codex-acp.git";
const CODEX_ACP_REVISION: &str = "296069e841634cd4bb9bc4515602d836e49231ec";
const CODEX_ACP_DIGEST: &str = "90a4c4b57334a1c75da6b45ab43c801ed38cece5f097231071215eeb77f660dd";
const DEEPSEEK_ACP_REPOSITORY: &str = "https://github.com/deepseek-ai/deepseek-harness.git";
const DEEPSEEK_ACP_REVISION: &str = "141eb6fef83422698aef7a981029e843e8161534";
const DEEPSEEK_ACP_DIGEST: &str =
    "1e9857d42a3f060be63bf67d09026c4ec7466d861a31ff1e52c205bc16c6e2b3";

fn external_profile(
    bytes: &[u8],
    id: &str,
    repository: &str,
    source_revision: &str,
    digest: &str,
) -> Result<HarnessProfile, io::Error> {
    let profile = HarnessProfile::from_json(bytes).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "harness_protocol_incompatible: checked-in external profile is invalid: {error}"
            ),
        )
    })?;
    if profile.id.as_str() != id
        || profile.source_repository != repository
        || profile.source_revision != source_revision
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "harness_protocol_incompatible: checked-in external profile attestation drifted",
        ));
    }
    let observed_digest = profile.digest().map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "harness_protocol_incompatible: checked-in external profile digest failed: {error}"
            ),
        )
    })?;
    if observed_digest != digest {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "harness_protocol_incompatible: checked-in external profile digest drifted",
        ));
    }
    Ok(profile)
}

fn external_acp_profiles() -> Result<(HarnessProfile, HarnessProfile), io::Error> {
    Ok((
        external_profile(
            CODEX_ACP_PROFILE,
            "codex-acp-v1",
            CODEX_ACP_REPOSITORY,
            CODEX_ACP_REVISION,
            CODEX_ACP_DIGEST,
        )?,
        external_profile(
            DEEPSEEK_ACP_PROFILE,
            "deepseek-harness-acp-v1",
            DEEPSEEK_ACP_REPOSITORY,
            DEEPSEEK_ACP_REVISION,
            DEEPSEEK_ACP_DIGEST,
        )?,
    ))
}

fn external_acp_limits() -> AcpLimits {
    AcpLimits {
        max_frame_bytes: 1024 * 1024,
        shutdown_grace: SHUTDOWN_GRACE,
        max_pre_accept_attempts: 3,
    }
}

async fn register_profile(
    store: &PostgresStore,
    profile: &HarnessProfile,
) -> Result<(), Box<dyn std::error::Error>> {
    store
        .register_harness_plugin(HarnessPluginRegistration {
            profile_id: profile.id.clone(),
            profile_digest: profile.digest()?,
            source_repository: profile.source_repository.clone(),
            source_revision: profile.source_revision.clone(),
            transport: profile.transport,
            enabled: true,
        })
        .await?;
    Ok(())
}

async fn configured_harness_registry(
    store: Arc<PostgresStore>,
    model: Arc<dyn ModelClient>,
    builtin_profile: HarnessProfile,
    external_commands: ExternalHarnessCommands,
    external_environments: ExternalHarnessEnvironments,
) -> Result<Arc<HarnessRegistry>, Box<dyn std::error::Error>> {
    let mut registry = HarnessRegistry::new();
    registry
        .register(Arc::new(BuiltinHarnessPlugin::new(
            builtin_profile.clone(),
            model,
        )))
        .await?;
    register_profile(store.as_ref(), &builtin_profile).await?;

    let (codex_profile, deepseek_profile) = external_acp_profiles()?;
    for (profile, command, environment) in [
        (
            codex_profile,
            external_commands.codex,
            external_environments.codex,
        ),
        (
            deepseek_profile,
            external_commands.deepseek,
            external_environments.deepseek,
        ),
    ] {
        register_profile(store.as_ref(), &profile).await?;
        let Some(command) = command else {
            continue;
        };
        let plugin = AcpHarnessPlugin::with_environment(
            profile.clone(),
            command,
            external_acp_limits(),
            environment.map_or_else(Default::default, |environment| environment.values()),
        );
        let pre_accept_attempt_limit = plugin.pre_accept_attempt_limit();
        registry
            .register_with_pre_accept_attempt_limit(Arc::new(plugin), pre_accept_attempt_limit)
            .await?;
    }
    Ok(Arc::new(registry))
}

#[cfg(test)]
async fn configured_builtin_registry(
    store: Arc<PostgresStore>,
    model: Arc<dyn ModelClient>,
    profile: HarnessProfile,
) -> Result<Arc<HarnessRegistry>, Box<dyn std::error::Error>> {
    configured_harness_registry(
        store,
        model,
        profile,
        ExternalHarnessCommands::default(),
        ExternalHarnessEnvironments::default(),
    )
    .await
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    if let Some(version) = standalone_version(std::env::args_os()) {
        println!("{version}");
        return Ok(());
    }
    init_logging();
    let config = HarnessConfig::from_env()?;
    let external_harness_commands = config.external_harness_commands();
    let external_harness_environments = config.external_harness_environments();
    let builtin_profile =
        builtin_profile_from_attestation(option_env!("KITEFRAME_SOURCE_REVISION"))?;
    let harness_routes = config.harness_routes(builtin_profile.id.clone());
    let store = Arc::new(
        PostgresStore::connect_with_limits(&config.database_url, config.store_limits).await?,
    );
    let mut process_lock = ProcessLock::acquire(store.pool()).await?;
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
        let mut harness_recovery = kiteframe::HarnessRecoveryReport::default();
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
                let controller = application.controller();
                let remote = RemoteService::with_v2_and_limit(
                    application,
                    authenticator,
                    store,
                    model_ready,
                    config.acp_v2_enabled,
                    max_remote_connections,
                );
                run_remote(bind, remote, engine, agent_dispatcher, controller).await?;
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

fn standalone_version<I, S>(arguments: I) -> Option<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let mut arguments = arguments.into_iter();
    let _program = arguments.next()?;
    match (arguments.next(), arguments.next()) {
        (Some(argument), None) if argument.as_ref() == OsStr::new("--version") => {
            Some(format!("kiteframe-harness {}", kiteframe::VERSION))
        }
        _ => None,
    }
}

struct ModelHealthMonitor {
    task: tokio::task::JoinHandle<()>,
}

impl ModelHealthMonitor {
    fn start(model: Arc<dyn ModelClient>, ready: Arc<AtomicBool>) -> Self {
        let task = tokio::spawn(async move {
            loop {
                tokio::time::sleep(MODEL_PROBE_INTERVAL).await;
                update_model_health(model.as_ref(), &ready).await;
            }
        });
        Self { task }
    }
}

impl Drop for ModelHealthMonitor {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn update_model_health(model: &dyn ModelClient, ready: &AtomicBool) {
    let request = ModelRequest {
        instructions: "Kiteframe readiness probe. Return a short text response.".to_owned(),
        input: vec![serde_json::json!({
            "type": "message",
            "role": "user",
            "content": [{"type": "input_text", "text": "Reply with ready."}]
        })],
        tools: Vec::new(),
    };
    let healthy = matches!(
        tokio::time::timeout(MODEL_PROBE_TIMEOUT, model.respond(request)).await,
        Ok(Ok(_))
    );
    ready.store(healthy, Ordering::Release);
    if !healthy {
        tracing::warn!("model provider readiness probe failed");
    }
}

fn init_logging() {
    let _ = tracing_subscriber::fmt()
        .json()
        .with_writer(std::io::stderr)
        .with_env_filter("info,agent_client_protocol=off,agent_client_protocol_http=off")
        .try_init();
}

struct ProcessLock {
    loss: watch::Receiver<Option<String>>,
    monitor: tokio::task::JoinHandle<()>,
}

impl ProcessLock {
    async fn acquire(pool: &sqlx::PgPool) -> Result<Self, io::Error> {
        let mut connection = pool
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
        Ok(Self { loss, monitor })
    }

    async fn wait_for_loss(&mut self) -> io::Error {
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

async fn run_stdio(
    application: Arc<Application>,
    engine: Arc<Engine>,
    agent_dispatcher: Arc<AgentCommandDispatcher>,
    principal: kiteframe::PrincipalId,
    v2_runtime_enabled: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let controller = application.controller();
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
    let mut scheduling = Box::pin(run_scheduler(
        engine,
        agent_dispatcher,
        controller,
        shutdown_rx,
    ));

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

async fn run_remote(
    bind: std::net::SocketAddr,
    remote: RemoteService,
    engine: Arc<Engine>,
    agent_dispatcher: Arc<AgentCommandDispatcher>,
    controller: Arc<Controller>,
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
    let mut scheduling = Box::pin(run_scheduler(
        engine,
        agent_dispatcher,
        controller,
        shutdown_rx,
    ));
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

async fn shutdown_signal() -> io::Result<()> {
    #[cfg(unix)]
    {
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        tokio::select! {
            result = tokio::signal::ctrl_c() => result,
            _ = terminate.recv() => Ok(()),
        }
    }
    #[cfg(not(unix))]
    {
        tokio::signal::ctrl_c().await
    }
}

#[derive(Debug, thiserror::Error)]
enum SchedulerError {
    #[error(transparent)]
    Engine(#[from] kiteframe::EngineError),
    #[error(transparent)]
    Harness(#[from] kiteframe::HarnessDispatcherError),
}

impl SchedulerError {
    fn is_fatal(&self) -> bool {
        matches!(self, Self::Harness(error) if error.is_fatal())
    }
}

async fn run_scheduler(
    engine: Arc<Engine>,
    agent_dispatcher: Arc<AgentCommandDispatcher>,
    controller: Arc<Controller>,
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
                // Runs apart from the other ticks, so their failures never keep an assignment
                // from waking or reaching its deadline, and a malformed assignment never
                // stalls them.
                let assignments = match controller.tick(engine.config.scheduler_batch_size).await {
                    Ok(report) => report.woke + report.expired,
                    Err(error) => {
                        tracing::warn!(error = %error, "assignment tick failed; retaining service availability");
                        0
                    }
                };
                let legacy = engine.tick_until_idle().await?;
                let agents = agent_dispatcher
                    .tick_agent_commands(engine.config.scheduler_batch_size)
                    .await?;
                Ok::<usize, SchedulerError>(legacy + agents + assignments)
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

async fn wait_for_shutdown(shutdown: &mut watch::Receiver<bool>) {
    while !*shutdown.borrow() {
        if shutdown.changed().await.is_err() {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::BTreeMap,
        future::pending,
        sync::{
            Mutex,
            atomic::{AtomicUsize, Ordering},
        },
    };

    use async_trait::async_trait;
    use kiteframe::dsl::{Limits, compile};
    use kiteframe::{
        AgentCommandId, AgentKernel, AgentRuntime, AgentRuntimeError, AgentSelector,
        CancelUserTask, ChannelRole, ClaimAgentCommand, ClosedSchema, ConnectorBinding,
        ConnectorConfiguration, ConnectorId, ConnectorLimits, ConnectorRole,
        ContextArtifactSubmission, ContextDefinition, ContextResultDispatcherTestFault,
        ContextResultDispatcherTestFaultPoint, ContextRole, CreateSession, EventDefinition,
        GoalContract, IdempotencyKey, KernelCommand, KernelCommandPayload, KiteFrameId,
        KiteFrameSnapshot, KiteFrameState, KiteRuntimeState, PrincipalId,
        RegisterConnectorConfiguration, RequestApproval, RequestContext, ResolveContext,
        RuntimeCeilings, RuntimeCommandKey, RuntimeDisposition, RuntimeEvent, RuntimeHandle,
        RuntimeStart, RuntimeStateSnapshot, RuntimeTransition, SessionId, StartAgent,
        SubmitUserTask, SuccessCriterion, TaskOwnerAuthorizer, TaskPreferences, TaskStart,
        TaskTarget, ToolCatalogSnapshot, UserTaskId, WaitForEvent,
    };
    use kiteframe_ai::{ModelError, ModelResponse};
    use sqlx::postgres::PgPoolOptions;
    use time::{Duration as TimeDuration, OffsetDateTime};
    use tokio::sync::oneshot;
    use uuid::Uuid;

    use super::*;

    #[test]
    fn standalone_version_flag_reports_the_harness_package_version() {
        let arguments = ["kiteframe-harness", "--version"];

        assert_eq!(
            standalone_version(arguments.iter().copied()),
            Some(format!("kiteframe-harness {}", kiteframe::VERSION))
        );
        assert_eq!(standalone_version(["kiteframe-harness"].into_iter()), None);
    }

    #[test]
    fn builtin_startup_attestation_is_required_and_validated() {
        assert!(builtin_profile_from_attestation(None).is_err());
        assert!(builtin_profile_from_attestation(Some("invalid")).is_err());
        let profile =
            builtin_profile_from_attestation(Some("0123456789abcdef0123456789abcdef01234567"))
                .unwrap();
        assert_eq!(
            profile.source_revision,
            "0123456789abcdef0123456789abcdef01234567"
        );
        assert_eq!(
            profile.id.as_str(),
            "builtin-v1-0123456789abcdef0123456789abcdef01234567"
        );
    }

    #[test]
    fn checked_in_external_profile_drift_is_a_protocol_incompatibility() {
        let error = external_profile(
            br#"{"id":"codex-acp-v1","transport":"acp_stdio"}"#,
            "codex-acp-v1",
            CODEX_ACP_REPOSITORY,
            CODEX_ACP_REVISION,
            CODEX_ACP_DIGEST,
        )
        .unwrap_err();
        assert!(
            error
                .to_string()
                .starts_with("harness_protocol_incompatible:")
        );
    }

    #[tokio::test]
    async fn selected_external_profile_without_a_command_keeps_durable_profile_identity() {
        let Ok(database_url) = std::env::var("DATABASE_URL") else {
            return;
        };
        let database = IsolatedSchedulerDatabase::create(&database_url).await;
        let store = Arc::new(PostgresStore::connect(&database.url).await.unwrap());
        let builtin = builtin_harness_profile("0123456789abcdef0123456789abcdef01234567").unwrap();
        let model: Arc<dyn ModelClient> = Arc::new(RecoveringModel(AtomicUsize::new(0)));
        let registry = configured_harness_registry(
            store.clone(),
            model,
            builtin.clone(),
            ExternalHarnessCommands::default(),
            ExternalHarnessEnvironments::default(),
        )
        .await
        .unwrap();
        let selected = HarnessConfig::from_test_values([(
            "KITEFRAME_REASONING_HARNESS_PROFILE",
            "codex-acp-v1",
        )])
        .unwrap()
        .harness_routes(builtin.id)
        .reasoning;
        let (codex, deepseek) = external_acp_profiles().unwrap();

        assert_eq!(selected, codex.id);
        assert!(registry.profile_digest(&selected).is_err());
        assert_eq!(
            store.harness_plugin_registration(&selected).await.unwrap(),
            Some(HarnessPluginRegistration {
                profile_id: codex.id.clone(),
                profile_digest: codex.digest().unwrap(),
                source_repository: codex.source_repository.clone(),
                source_revision: codex.source_revision.clone(),
                transport: codex.transport,
                enabled: true,
            })
        );
        assert_eq!(
            store
                .harness_plugin_registration(&deepseek.id)
                .await
                .unwrap(),
            Some(HarnessPluginRegistration {
                profile_id: deepseek.id.clone(),
                profile_digest: deepseek.digest().unwrap(),
                source_repository: deepseek.source_repository.clone(),
                source_revision: deepseek.source_revision.clone(),
                transport: deepseek.transport,
                enabled: true,
            })
        );

        drop(registry);
        drop(store);
        database.drop().await;
    }

    struct RecoveringModel(AtomicUsize);

    #[async_trait]
    impl ModelClient for RecoveringModel {
        async fn respond(&self, _request: ModelRequest) -> Result<ModelResponse, ModelError> {
            if self.0.fetch_add(1, Ordering::AcqRel) == 0 {
                Err(ModelError::Unavailable("probe unavailable".to_owned()))
            } else {
                Ok(ModelResponse {
                    items: vec![serde_json::json!({
                        "type": "message",
                        "role": "assistant",
                        "content": [{"type": "output_text", "text": "ready"}]
                    })],
                })
            }
        }
    }

    #[tokio::test]
    async fn model_readiness_recovers_from_an_independent_probe() {
        let model = RecoveringModel(AtomicUsize::new(0));
        let ready = AtomicBool::new(true);

        update_model_health(&model, &ready).await;
        assert!(!ready.load(Ordering::Acquire));

        update_model_health(&model, &ready).await;
        assert!(ready.load(Ordering::Acquire));
    }

    struct ActiveWorkModel {
        entered: Mutex<Option<oneshot::Sender<()>>>,
        cancelled: Arc<AtomicBool>,
    }

    struct MarkCancelled(Arc<AtomicBool>);

    impl Drop for MarkCancelled {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
        }
    }

    #[async_trait]
    impl ModelClient for ActiveWorkModel {
        async fn respond(&self, request: ModelRequest) -> Result<ModelResponse, ModelError> {
            if request
                .input
                .first()
                .and_then(|item| item["goal"]["objective"].as_str())
                != Some("Prove recovered scheduler shutdown cancellation.")
            {
                return Err(ModelError::Unavailable(
                    "non-target work is outside this scheduler test".to_owned(),
                ));
            }
            let _cancelled = MarkCancelled(self.cancelled.clone());
            if let Some(entered) = self.entered.lock().expect("entered lock").take() {
                let _ = entered.send(());
            }
            pending::<Result<ModelResponse, ModelError>>().await
        }
    }

    async fn scheduler_agent_fingerprint(
        store: &PostgresStore,
        task_id: &UserTaskId,
    ) -> serde_json::Value {
        sqlx::query_scalar(
            "SELECT jsonb_build_object( \
                 'task', (SELECT to_jsonb(t) FROM user_tasks t WHERE t.id = $1), \
                 'goal', (SELECT to_jsonb(g) FROM goal_states g WHERE g.task_id = $1), \
                 'commands', (SELECT COALESCE(jsonb_agg(to_jsonb(c) ORDER BY c.id), '[]'::jsonb) \
                     FROM agent_commands c WHERE c.task_id = $1), \
                 'events', (SELECT COALESCE(jsonb_agg(to_jsonb(e) ORDER BY e.sequence), '[]'::jsonb) \
                     FROM agent_task_events e WHERE e.task_id = $1))",
        )
        .bind(task_id.as_uuid())
        .fetch_one(store.pool())
        .await
        .expect("fingerprint scheduler agent state")
    }

    struct AcceptedSchedulerAgent {
        principal: PrincipalId,
        session_id: SessionId,
        task_id: UserTaskId,
    }

    async fn accept_scheduler_agent(
        store: &PostgresStore,
        objective: &str,
        repository: &str,
        number: u64,
    ) -> AcceptedSchedulerAgent {
        let principal = PrincipalId::new(format!("scheduler-owner-{}", Uuid::now_v7())).unwrap();
        let session = store
            .create_session(CreateSession {
                principal: principal.clone(),
                working_directory: format!("/scheduler-active-work/{number}"),
                retention_until: OffsetDateTime::now_utc() + TimeDuration::days(1),
            })
            .await
            .unwrap();
        let catalog = ToolCatalogSnapshot::new(session.id.clone(), Uuid::now_v7(), []).unwrap();
        store.append_catalog_epoch(&catalog).await.unwrap();
        let name = format!("scheduler_agent_{}", Uuid::now_v7().simple());
        let source = format!(
            r#"agent {name}(repository: string, pull_request: integer) -> string {{
  entry inspect(repository = repository, pull_request = pull_request)
  limits {{ steps: 2 active_execution_seconds: 30 elapsed_seconds: 60 }}
  task inspect(repository: string, pull_request: integer) -> string {{
    model reasoning
    prompt """Wait until the scheduler is cancelled."""
    tools []
    on finished(summary: string) {{ done summary }}
  }}
}}"#
        );
        let compiled = compile(&source, &catalog, &Limits::default()).unwrap();
        let published = store
            .publish(session.id.clone(), &compiled, &source)
            .await
            .unwrap();
        let accepted = store
            .submit_user_task(
                &principal,
                SubmitUserTask {
                    session_id: session.id.clone(),
                    agent: AgentSelector {
                        name: published.name,
                        version: Some(published.version),
                    },
                    target: TaskTarget::GithubPullRequest {
                        repository: repository.to_owned(),
                        number,
                    },
                    preferences: TaskPreferences { harness_role: None },
                    goal: GoalContract {
                        version: 1,
                        objective: objective.to_owned(),
                        success: vec![SuccessCriterion {
                            id: "scheduler_test".to_owned(),
                            statement: "The scheduler test preserves its bounded invariant."
                                .to_owned(),
                            evidence: "harness.invocation_result".to_owned(),
                        }],
                        constraints: vec!["Do not wait without a timeout.".to_owned()],
                        blocked_when: vec!["The scheduler invariant cannot be proven.".to_owned()],
                    },
                    idempotency_key: IdempotencyKey::new(format!("submit-{}", Uuid::now_v7()))
                        .unwrap(),
                },
            )
            .await
            .unwrap();
        AcceptedSchedulerAgent {
            principal,
            session_id: session.id,
            task_id: accepted.id,
        }
    }

    async fn start_scheduler_agent(kernel: &AgentKernel, accepted: &AcceptedSchedulerAgent) {
        kernel
            .start_agent(
                &accepted.principal,
                StartAgent {
                    session_id: accepted.session_id.clone(),
                    task_id: accepted.task_id.clone(),
                    expected_task_revision: 0,
                    expected_goal_revision: 0,
                    idempotency_key: IdempotencyKey::new(format!("start-{}", Uuid::now_v7()))
                        .unwrap(),
                },
            )
            .await
            .unwrap();
    }

    struct IsolatedSchedulerDatabase {
        name: String,
        admin_url: String,
        url: String,
    }

    impl IsolatedSchedulerDatabase {
        async fn create(base_url: &str) -> Self {
            let mut admin = url::Url::parse(base_url).expect("database URL");
            admin.set_path("/postgres");
            let name = format!("kiteframe_scheduler_{}", Uuid::now_v7().simple());
            let admin_url = admin.to_string();
            let pool = PgPoolOptions::new()
                .max_connections(1)
                .connect(&admin_url)
                .await
                .expect("connect database administrator");
            sqlx::query(&format!("CREATE DATABASE \"{name}\""))
                .execute(&pool)
                .await
                .expect("create isolated scheduler database");
            pool.close().await;
            let mut database = admin;
            database.set_path(&format!("/{name}"));
            Self {
                name,
                admin_url,
                url: database.to_string(),
            }
        }

        async fn drop(self) {
            let pool = PgPoolOptions::new()
                .max_connections(1)
                .connect(&self.admin_url)
                .await
                .expect("connect database administrator for scheduler cleanup");
            sqlx::query(&format!("DROP DATABASE \"{}\" WITH (FORCE)", self.name))
                .execute(&pool)
                .await
                .expect("drop isolated scheduler database");
            pool.close().await;
        }
    }

    #[tokio::test]
    async fn scheduler_dispatches_recovered_claim_cancels_active_work_and_preserves_unrelated_work()
    {
        let Ok(database_url) = std::env::var("DATABASE_URL") else {
            return;
        };
        let unrelated_store = Arc::new(PostgresStore::connect(&database_url).await.unwrap());
        let unrelated = accept_scheduler_agent(
            &unrelated_store,
            "Preserve unrelated scheduler work.",
            "acme/unrelated",
            141,
        )
        .await;
        let unrelated_kernel = Arc::new(AgentKernel::new(
            unrelated_store.clone(),
            Arc::new(TaskOwnerAuthorizer::new(unrelated_store.clone())),
        ));
        start_scheduler_agent(&unrelated_kernel, &unrelated).await;
        assert!(
            !unrelated_store
                .dispatchable_agent_commands_for_task(&unrelated.task_id, 1)
                .await
                .unwrap()
                .is_empty(),
            "unrelated command must be dispatchable before the scheduler runs"
        );
        let unrelated_before =
            scheduler_agent_fingerprint(&unrelated_store, &unrelated.task_id).await;

        let isolated_database = IsolatedSchedulerDatabase::create(&database_url).await;
        let store = Arc::new(
            PostgresStore::connect(&isolated_database.url)
                .await
                .unwrap(),
        );
        let accepted = accept_scheduler_agent(
            &store,
            "Prove recovered scheduler shutdown cancellation.",
            "acme/scheduler",
            142,
        )
        .await;
        let (entered_tx, entered_rx) = oneshot::channel();
        let cancelled = Arc::new(AtomicBool::new(false));
        let gated = Arc::new(ActiveWorkModel {
            entered: Mutex::new(Some(entered_tx)),
            cancelled: cancelled.clone(),
        });
        let model: Arc<dyn ModelClient> = gated;
        let engine = Arc::new(Engine {
            store: store.clone(),
            model: model.clone(),
            tools: Arc::new(kiteframe::InProcessToolRegistry::new()),
            authorizer: Arc::new(PersistedAuthorizer::new(store.clone())),
            config: EngineConfig::default(),
        });
        let application = Application::new(store.clone(), engine.clone());
        let kernel = application.agent_kernel();
        start_scheduler_agent(&kernel, &accepted).await;
        let pending = store
            .dispatchable_agent_commands(engine.config.scheduler_batch_size)
            .await
            .unwrap()
            .into_iter()
            .find(|command| command.task_id == accepted.task_id)
            .expect("target command is dispatchable");
        let claimed = store
            .claim_agent_command(ClaimAgentCommand {
                session_id: accepted.session_id.clone(),
                task_id: accepted.task_id.clone(),
                command_id: pending.id.clone(),
                expected_command_revision: pending.revision,
                claimant: "harness-dispatcher-v1".to_owned(),
                idempotency_key: IdempotencyKey::new(format!(
                    "harness-dispatcher-v1:{}",
                    pending.id.as_uuid()
                ))
                .unwrap(),
            })
            .await
            .unwrap();
        let harness_registry = configured_builtin_registry(
            store.clone(),
            model,
            builtin_harness_profile("0123456789abcdef0123456789abcdef01234567").unwrap(),
        )
        .await
        .unwrap();
        let dispatcher = Arc::new(
            kernel
                .clone()
                .with_harness_registry(harness_registry, Arc::new(DenyAllHarnessApprovals)),
        );
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let scheduler = tokio::spawn(run_scheduler(
            engine,
            dispatcher,
            application.controller(),
            shutdown_rx,
        ));

        tokio::time::timeout(Duration::from_secs(3), entered_rx)
            .await
            .expect("recovered built-in claim must be dispatched")
            .expect("model entry sender must remain live");
        let persisted: (String, String, i64) =
            sqlx::query_as("SELECT state, claimant, revision FROM agent_commands WHERE id = $1")
                .bind(claimed.id.as_uuid())
                .fetch_one(store.pool())
                .await
                .unwrap();
        assert_eq!(persisted.0, "claimed");
        assert_eq!(persisted.1, "harness-dispatcher-v1");
        assert_eq!(persisted.2, i64::try_from(claimed.revision).unwrap());

        shutdown_tx.send_replace(true);
        tokio::time::timeout(Duration::from_secs(1), scheduler)
            .await
            .expect("scheduler shutdown is bounded")
            .expect("scheduler task joins")
            .expect("scheduler exits cleanly");
        assert!(cancelled.load(Ordering::Acquire));
        let after: (String, String, i64) =
            sqlx::query_as("SELECT state, claimant, revision FROM agent_commands WHERE id = $1")
                .bind(claimed.id.as_uuid())
                .fetch_one(store.pool())
                .await
                .unwrap();
        assert_eq!(after, persisted);
        assert_eq!(
            scheduler_agent_fingerprint(&unrelated_store, &unrelated.task_id).await,
            unrelated_before,
            "the scheduler test must not mutate unrelated eligible agent work"
        );
        unrelated_kernel
            .cancel_task(
                &unrelated.principal,
                CancelUserTask {
                    session_id: unrelated.session_id,
                    task_id: unrelated.task_id,
                    expected_task_revision: 1,
                    expected_goal_revision: 0,
                    reason: Some("Unrelated scheduler test cleanup.".to_owned()),
                    idempotency_key: IdempotencyKey::new(format!(
                        "cleanup-unrelated-{}",
                        Uuid::now_v7()
                    ))
                    .unwrap(),
                },
            )
            .await
            .unwrap();
        kernel
            .cancel_task(
                &accepted.principal,
                CancelUserTask {
                    session_id: accepted.session_id,
                    task_id: accepted.task_id,
                    expected_task_revision: 1,
                    expected_goal_revision: 0,
                    reason: Some("Scheduler test cleanup.".to_owned()),
                    idempotency_key: IdempotencyKey::new(format!("cleanup-{}", Uuid::now_v7()))
                        .unwrap(),
                },
            )
            .await
            .unwrap();
        store.pool().close().await;
        isolated_database.drop().await;
    }

    #[tokio::test]
    async fn scheduler_exits_fatally_when_owned_reservation_reconciliation_is_unavailable() {
        let Ok(database_url) = std::env::var("DATABASE_URL") else {
            return;
        };
        let database = IsolatedSchedulerDatabase::create(&database_url).await;
        let store = Arc::new(PostgresStore::connect(&database.url).await.unwrap());
        let accepted = accept_scheduler_agent(
            &store,
            "Fail fast when owned reconciliation is unavailable.",
            "acme/scheduler-fatal",
            143,
        )
        .await;
        let model = Arc::new(RecoveringModel(AtomicUsize::new(0)));
        let engine = Arc::new(Engine {
            store: store.clone(),
            model: model.clone(),
            tools: Arc::new(kiteframe::InProcessToolRegistry::new()),
            authorizer: Arc::new(PersistedAuthorizer::new(store.clone())),
            config: EngineConfig::default(),
        });
        let kernel = Application::new(store.clone(), engine.clone()).agent_kernel();
        start_scheduler_agent(&kernel, &accepted).await;
        let profile = builtin_harness_profile("0123456789abcdef0123456789abcdef01234567").unwrap();
        let registry = configured_builtin_registry(store.clone(), model.clone(), profile)
            .await
            .unwrap();
        let fault = Arc::new(kiteframe::HarnessDispatcherTestFault::new([
            kiteframe::HarnessDispatcherTestFaultPoint::WorkspaceLoad,
            kiteframe::HarnessDispatcherTestFaultPoint::Reconciliation,
        ]));
        let dispatcher = Arc::new(
            kernel
                .clone()
                .with_harness_registry(registry, Arc::new(DenyAllHarnessApprovals))
                .with_test_fault(fault.clone()),
        );
        let (_shutdown_tx, shutdown_rx) = watch::channel(false);

        let error = tokio::time::timeout(
            Duration::from_secs(3),
            run_scheduler(
                engine.clone(),
                dispatcher,
                Application::new(store.clone(), engine).controller(),
                shutdown_rx,
            ),
        )
        .await
        .expect("fatal reconciliation failure stops the scheduler")
        .unwrap_err();
        assert!(matches!(
            error,
            SchedulerError::Harness(kiteframe::HarnessDispatcherError::ReconciliationFailed { .. })
        ));
        assert!(fault.fired(kiteframe::HarnessDispatcherTestFaultPoint::WorkspaceLoad));
        assert!(fault.fired(kiteframe::HarnessDispatcherTestFaultPoint::Reconciliation));
        assert_eq!(model.0.load(Ordering::Acquire), 0);
        let invocation_state: String = sqlx::query_scalar(
            "SELECT invocations.state FROM harness_invocations invocations \
             JOIN agent_commands commands ON commands.id = invocations.command_id \
             WHERE commands.task_id = $1",
        )
        .bind(accepted.task_id.as_uuid())
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert_eq!(invocation_state, "started");

        kernel
            .cancel_task(
                &accepted.principal,
                CancelUserTask {
                    session_id: accepted.session_id,
                    task_id: accepted.task_id,
                    expected_task_revision: 1,
                    expected_goal_revision: 0,
                    reason: Some("Scheduler fatal-path test cleanup.".to_owned()),
                    idempotency_key: IdempotencyKey::new(format!(
                        "cleanup-fatal-{}",
                        Uuid::now_v7()
                    ))
                    .unwrap(),
                },
            )
            .await
            .unwrap();
        store.pool().close().await;
        database.drop().await;
    }

    const CONTEXT_EVIDENCE: &str = "scheduler.context.v1";
    const WAITED_EVENT: &str = "scheduler.changed.v1";

    #[derive(Clone, Copy)]
    enum FirstCommand {
        Context,
        Event,
        Approval,
    }

    impl FirstCommand {
        fn key(self) -> &'static str {
            match self {
                Self::Context => "r1-f0-context",
                Self::Event => "r1-f0-event",
                Self::Approval => "r1-f0-approval",
            }
        }

        fn payload(self) -> KernelCommandPayload {
            match self {
                Self::Context => KernelCommandPayload::RequestContext(RequestContext {
                    evidence_type: CONTEXT_EVIDENCE.to_owned(),
                    subject: serde_json::json!({"repository": "acme/widgets"}),
                }),
                Self::Event => KernelCommandPayload::WaitForEvent(WaitForEvent {
                    event_type: WAITED_EVENT.to_owned(),
                    correlation: serde_json::json!(["acme/widgets"]),
                }),
                Self::Approval => KernelCommandPayload::RequestApproval(RequestApproval {
                    question: "Continue?".to_owned(),
                    answer_schema: ClosedSchema::string(),
                }),
            }
        }

        fn waiting(self, command_key: RuntimeCommandKey) -> KiteFrameState {
            match self {
                Self::Context => KiteFrameState::WaitingForContext { command_key },
                Self::Event => KiteFrameState::WaitingForEvent { command_key },
                Self::Approval => KiteFrameState::WaitingForApproval {
                    command_key,
                    binding: "approved".to_owned(),
                    answer_type: kiteframe::dsl::CompiledType::String,
                },
            }
        }
    }

    /// Starts a task with one given command and returns once its context
    /// resolves.
    struct FirstCommandRuntime(FirstCommand);

    impl FirstCommandRuntime {
        fn snapshot(
            disposition: RuntimeDisposition,
            state: KiteFrameState,
        ) -> Result<RuntimeStateSnapshot, AgentRuntimeError> {
            let root = KiteFrameId::new(0);
            RuntimeStateSnapshot::new(
                disposition,
                serde_json::to_value(KiteRuntimeState {
                    definition_hash: "sha256:first-command".to_owned(),
                    root_frame_id: root,
                    next_frame_id: 1,
                    next_history_sequence: 0,
                    steps_consumed: 0,
                    frames: BTreeMap::from([(
                        root,
                        KiteFrameSnapshot {
                            id: root,
                            parent_id: None,
                            parent_binding: None,
                            branch_index: 0,
                            task_name: "inspect".to_owned(),
                            bindings: BTreeMap::new(),
                            outcome: None,
                            statement_index: 0,
                            history: vec![],
                            state,
                        },
                    )]),
                })
                .map_err(|error| AgentRuntimeError::InvalidState(error.to_string()))?,
                &RuntimeCeilings::default(),
            )
        }
    }

    impl AgentRuntime for FirstCommandRuntime {
        fn validate_agent(
            &self,
            _definition: &kiteframe::dsl::CompiledDefinition,
        ) -> Result<(), AgentRuntimeError> {
            Ok(())
        }

        fn start(&self, input: RuntimeStart<'_>) -> Result<RuntimeTransition, AgentRuntimeError> {
            let key = RuntimeCommandKey::new(self.0.key())?;
            let state = self.0.waiting(key.clone());
            Ok(RuntimeTransition {
                idempotency_key: "first-command-start".to_owned(),
                expected_task_revision: input.execution.task_revision,
                expected_goal_revision: input.execution.goal_revision,
                snapshot: Self::snapshot(RuntimeDisposition::Running, state)?,
                commands: vec![KernelCommand {
                    schema_version: 1,
                    key,
                    payload: self.0.payload(),
                }],
            })
        }

        fn handle(&self, input: RuntimeHandle<'_>) -> Result<RuntimeTransition, AgentRuntimeError> {
            let RuntimeEvent::ContextResolved { event_id, .. } = input.event else {
                return Err(AgentRuntimeError::InvalidTransition(
                    "only a resolved context is expected".to_owned(),
                ));
            };
            Ok(RuntimeTransition {
                idempotency_key: format!("event:{event_id}"),
                expected_task_revision: input.execution.task_revision,
                expected_goal_revision: input.execution.goal_revision,
                snapshot: Self::snapshot(
                    RuntimeDisposition::Returned,
                    KiteFrameState::Returned {
                        result: serde_json::json!("resolved"),
                    },
                )?,
                commands: vec![],
            })
        }
    }

    struct CompletingModel {
        entered: tokio::sync::Notify,
    }

    #[async_trait]
    impl ModelClient for CompletingModel {
        async fn respond(&self, _request: ModelRequest) -> Result<ModelResponse, ModelError> {
            self.entered.notify_one();
            Ok(ModelResponse {
                items: vec![serde_json::json!({
                    "type": "function_call",
                    "call_id": "complete",
                    "name": "complete_task",
                    "arguments": {"outcome": "finished", "fields": {"summary": "done"}}
                })],
            })
        }
    }

    struct FirstCommandTask {
        kernel: Arc<AgentKernel>,
        accepted: AcceptedSchedulerAgent,
        connector_id: ConnectorId,
        command_id: AgentCommandId,
    }

    struct ConnectorSchedulerFixture {
        database: IsolatedSchedulerDatabase,
        store: Arc<PostgresStore>,
        model: Arc<CompletingModel>,
        engine: Arc<Engine>,
        dispatcher: Arc<AgentCommandDispatcher>,
        kernel: Arc<AgentKernel>,
    }

    impl ConnectorSchedulerFixture {
        async fn create(scheduler_batch_size: i64) -> Option<Self> {
            let database_url = std::env::var("DATABASE_URL").ok()?;
            let database = IsolatedSchedulerDatabase::create(&database_url).await;
            let store = Arc::new(PostgresStore::connect(&database.url).await.unwrap());
            let model = Arc::new(CompletingModel {
                entered: tokio::sync::Notify::new(),
            });
            let engine = Arc::new(Engine {
                store: store.clone(),
                model: model.clone(),
                tools: Arc::new(kiteframe::InProcessToolRegistry::new()),
                authorizer: Arc::new(PersistedAuthorizer::new(store.clone())),
                config: EngineConfig {
                    scheduler_batch_size,
                    ..EngineConfig::default()
                },
            });
            let kernel = Application::new(store.clone(), engine.clone()).agent_kernel();
            let registry = configured_builtin_registry(
                store.clone(),
                model.clone(),
                builtin_harness_profile("0123456789abcdef0123456789abcdef01234567").unwrap(),
            )
            .await
            .unwrap();
            let dispatcher = Arc::new(
                kernel
                    .clone()
                    .with_harness_registry(registry, Arc::new(DenyAllHarnessApprovals)),
            );
            Some(Self {
                database,
                store,
                model,
                engine,
                dispatcher,
                kernel,
            })
        }

        async fn drop(self) {
            self.store.pool().close().await;
            self.database.drop().await;
        }

        async fn start_first_command(&self, first: FirstCommand) -> FirstCommandTask {
            let accepted = accept_scheduler_agent(
                &self.store,
                "Hold one connector-driven command.",
                "acme/widgets",
                142,
            )
            .await;
            let connector_id =
                ConnectorId::new(format!("scheduler-{}", Uuid::now_v7().simple())).unwrap();
            let fields = || {
                ClosedSchema::object(
                    "fields",
                    BTreeMap::from([("repository".to_owned(), ClosedSchema::string())]),
                )
            };
            self.store
                .register_connector_configuration(
                    &accepted.principal,
                    &RegisterConnectorConfiguration {
                        connector_id: connector_id.clone(),
                        idempotency_key: IdempotencyKey::new("register").unwrap(),
                        configuration: ConnectorConfiguration {
                            schema_version: 1,
                            limits: ConnectorLimits {
                                max_normalized_event_bytes: 1_024,
                                max_rejected_metadata_bytes: 1_024,
                                max_context_request_bytes: 1_024,
                                max_artifact_metadata_bytes: 1_024,
                                max_context_bundle_bytes: 1_024,
                            },
                            roles: vec![
                                ConnectorRole::Context(ContextRole {
                                    role_id: "context".to_owned(),
                                    context_definitions: vec![ContextDefinition {
                                        evidence_type: CONTEXT_EVIDENCE.to_owned(),
                                        subject_schema: fields(),
                                        artifact_schema: fields(),
                                    }],
                                }),
                                ConnectorRole::Channel(ChannelRole {
                                    role_id: "channel".to_owned(),
                                    event_definitions: vec![EventDefinition {
                                        event_type: WAITED_EVENT.to_owned(),
                                        data_schema: fields(),
                                        max_normalized_bytes: 1_024,
                                    }],
                                }),
                            ],
                            bindings: vec![ConnectorBinding {
                                binding_id: "changed".to_owned(),
                                channel_role_id: "channel".to_owned(),
                                event_type: WAITED_EVENT.to_owned(),
                                correlation_paths: vec!["/repository".to_owned()],
                                task_start: TaskStart::Disabled,
                            }],
                        },
                    },
                )
                .await
                .unwrap();
            let kernel = Arc::new(AgentKernel::with_test_runtime(
                self.store.clone(),
                Arc::new(FirstCommandRuntime(first)),
                Arc::new(TaskOwnerAuthorizer::new(self.store.clone())),
            ));
            start_scheduler_agent(&kernel, &accepted).await;
            let command_id = AgentCommandId::new(
                sqlx::query_scalar("SELECT id FROM agent_commands WHERE task_id = $1")
                    .bind(accepted.task_id.as_uuid())
                    .fetch_one(self.store.pool())
                    .await
                    .unwrap(),
            );
            FirstCommandTask {
                kernel,
                accepted,
                connector_id,
                command_id,
            }
        }

        async fn start_harness_task(&self) -> AcceptedSchedulerAgent {
            let accepted = accept_scheduler_agent(
                &self.store,
                "Run the built-in harness.",
                "acme/harness",
                143,
            )
            .await;
            start_scheduler_agent(&self.kernel, &accepted).await;
            accepted
        }

        async fn command(&self, task: &FirstCommandTask) -> (String, i64, Option<String>) {
            sqlx::query_as("SELECT state, revision, claimant FROM agent_commands WHERE id = $1")
                .bind(task.command_id.as_uuid())
                .fetch_one(self.store.pool())
                .await
                .unwrap()
        }

        async fn assert_untouched(&self, task: &FirstCommandTask) {
            assert_eq!(self.command(task).await, ("pending".to_owned(), 0, None));
        }

        async fn lifecycle(&self, accepted: &AcceptedSchedulerAgent) -> kiteframe::TaskLifecycle {
            self.store
                .get_agent_execution(accepted.session_id.clone(), accepted.task_id.clone())
                .await
                .unwrap()
                .lifecycle
        }

        async fn assert_failed_unavailable(&self, task: &FirstCommandTask) {
            assert_eq!(self.command(task).await.0, "failed");
            assert_eq!(
                self.lifecycle(&task.accepted).await,
                kiteframe::TaskLifecycle::Failed
            );
            let failure: serde_json::Value =
                sqlx::query_scalar("SELECT failure FROM user_tasks WHERE id = $1")
                    .bind(task.accepted.task_id.as_uuid())
                    .fetch_one(self.store.pool())
                    .await
                    .unwrap();
            assert_eq!(failure["code"], "runtime_command_unavailable");
        }

        async fn assert_context_completed(&self, task: &FirstCommandTask) {
            assert_eq!(self.command(task).await.0, "completed");
            assert_eq!(
                self.lifecycle(&task.accepted).await,
                kiteframe::TaskLifecycle::Succeeded
            );
        }

        async fn receive_context(&self, task: &FirstCommandTask) -> Uuid {
            self.store
                .resolve_context(
                    &task.accepted.principal,
                    &ResolveContext {
                        connector_id: task.connector_id.clone(),
                        configuration_version: 1,
                        context_role_id: "context".to_owned(),
                        session_id: task.accepted.session_id.clone(),
                        task_id: task.accepted.task_id.clone(),
                        command_id: task.command_id.clone(),
                        expected_command_revision: 0,
                        idempotency_key: IdempotencyKey::new("receipt").unwrap(),
                        artifact: ContextArtifactSubmission {
                            metadata: serde_json::json!({"repository": "acme/widgets"}),
                            classification: "internal".to_owned(),
                            storage_reference: kiteframe::ingress::OpaqueStorageReference::new(
                                "context/142",
                            )
                            .unwrap(),
                            expires_at: "2099-01-01T00:00:00Z".to_owned(),
                            source_digest: "a".repeat(64),
                            derived_digest: "b".repeat(64),
                            complete_digest: "c".repeat(64),
                        },
                    },
                )
                .await
                .unwrap()
                .artifact_id
        }

        async fn dispatch_receipt(&self, task: &FirstCommandTask, artifact_id: Uuid) {
            ContextResultDispatcher::new(task.kernel.clone())
                .dispatch_artifact(artifact_id)
                .await
                .unwrap();
        }

        async fn receipt_state(&self, artifact_id: Uuid) -> String {
            sqlx::query_scalar("SELECT state FROM context_result_dispatches WHERE artifact_id = $1")
                .bind(artifact_id)
                .fetch_one(self.store.pool())
                .await
                .unwrap()
        }

        /// The durable state an earlier release left when it crashed between
        /// claiming a context request and failing it.
        async fn abandon_claim(&self, task: &FirstCommandTask) {
            self.store
                .claim_agent_command(ClaimAgentCommand {
                    session_id: task.accepted.session_id.clone(),
                    task_id: task.accepted.task_id.clone(),
                    command_id: task.command_id.clone(),
                    expected_command_revision: 0,
                    claimant: "harness-dispatcher-v1".to_owned(),
                    idempotency_key: IdempotencyKey::new(format!(
                        "harness-dispatcher-v1:{}",
                        task.command_id.as_uuid()
                    ))
                    .unwrap(),
                })
                .await
                .unwrap();
        }

        async fn assert_harness_work_passes(&self, first: FirstCommand) {
            let mut waiting = Vec::new();
            for _ in 0..3 {
                waiting.push(self.start_first_command(first).await);
            }
            let harness = self.start_harness_task().await;

            assert_eq!(self.dispatcher.tick_agent_commands(2).await.unwrap(), 1);

            assert_eq!(
                self.lifecycle(&harness).await,
                kiteframe::TaskLifecycle::Succeeded
            );
            for task in &waiting {
                self.assert_untouched(task).await;
            }
        }
    }

    #[tokio::test]
    async fn live_scheduler_leaves_context_for_its_connector_and_fails_approval() {
        let Some(fixture) = ConnectorSchedulerFixture::create(1).await else {
            return;
        };
        let context = fixture.start_first_command(FirstCommand::Context).await;
        let approval = fixture.start_first_command(FirstCommand::Approval).await;
        fixture.start_harness_task().await;
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let scheduler = tokio::spawn(run_scheduler(
            fixture.engine.clone(),
            fixture.dispatcher.clone(),
            Application::new(fixture.engine.store.clone(), fixture.engine.clone()).controller(),
            shutdown_rx,
        ));

        tokio::time::timeout(Duration::from_secs(10), fixture.model.entered.notified())
            .await
            .expect("the scheduler reaches the newest command");
        fixture.assert_untouched(&context).await;
        fixture.assert_failed_unavailable(&approval).await;

        let artifact_id = fixture.receive_context(&context).await;
        fixture.dispatch_receipt(&context, artifact_id).await;
        fixture.assert_context_completed(&context).await;
        assert_eq!(fixture.receipt_state(artifact_id).await, "completed");

        shutdown_tx.send_replace(true);
        tokio::time::timeout(Duration::from_secs(10), scheduler)
            .await
            .expect("scheduler shutdown is bounded")
            .expect("scheduler task joins")
            .expect("scheduler exits cleanly");
        fixture.drop().await;
    }

    #[tokio::test]
    async fn scheduler_ticks_never_claim_a_pending_context_request() {
        let Some(fixture) = ConnectorSchedulerFixture::create(8).await else {
            return;
        };
        let task = fixture.start_first_command(FirstCommand::Context).await;

        for _ in 0..3 {
            assert_eq!(fixture.dispatcher.tick_agent_commands(8).await.unwrap(), 0);
        }
        fixture.assert_untouched(&task).await;

        let artifact_id = fixture.receive_context(&task).await;
        fixture.dispatch_receipt(&task, artifact_id).await;
        fixture.assert_context_completed(&task).await;
        fixture.drop().await;
    }

    #[tokio::test]
    async fn older_context_requests_do_not_hide_harness_work() {
        let Some(fixture) = ConnectorSchedulerFixture::create(8).await else {
            return;
        };
        fixture
            .assert_harness_work_passes(FirstCommand::Context)
            .await;
        fixture.drop().await;
    }

    #[tokio::test]
    async fn older_event_waits_do_not_hide_harness_work() {
        let Some(fixture) = ConnectorSchedulerFixture::create(8).await else {
            return;
        };
        fixture
            .assert_harness_work_passes(FirstCommand::Event)
            .await;
        fixture.drop().await;
    }

    #[tokio::test]
    async fn a_tick_between_receipt_stages_does_not_disturb_the_result() {
        let Some(fixture) = ConnectorSchedulerFixture::create(8).await else {
            return;
        };
        let task = fixture.start_first_command(FirstCommand::Context).await;

        let artifact_id = fixture.receive_context(&task).await;
        assert_eq!(fixture.dispatcher.tick_agent_commands(8).await.unwrap(), 0);
        ContextResultDispatcher::new(task.kernel.clone())
            .with_test_fault(Arc::new(ContextResultDispatcherTestFault::new(
                ContextResultDispatcherTestFaultPoint::AfterClaim,
            )))
            .dispatch_artifact(artifact_id)
            .await
            .expect_err("the result dispatcher stops between claim and completion");
        assert_eq!(fixture.dispatcher.tick_agent_commands(8).await.unwrap(), 0);

        let report = ContextResultDispatcher::new(task.kernel.clone())
            .recover(8)
            .await
            .unwrap();
        assert_eq!((report.resumed, report.skipped), (1, 0));
        fixture.assert_context_completed(&task).await;
        assert_eq!(fixture.receipt_state(artifact_id).await, "completed");
        fixture.drop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn concurrent_ticks_and_receipts_always_complete_the_context_request() {
        let Some(fixture) = ConnectorSchedulerFixture::create(8).await else {
            return;
        };
        for _ in 0..8 {
            let task = fixture.start_first_command(FirstCommand::Context).await;
            let start = Arc::new(tokio::sync::Barrier::new(2));
            let ticking = tokio::spawn({
                let dispatcher = fixture.dispatcher.clone();
                let start = start.clone();
                async move {
                    start.wait().await;
                    for _ in 0..8 {
                        assert_eq!(dispatcher.tick_agent_commands(8).await.unwrap(), 0);
                    }
                }
            });
            start.wait().await;
            let artifact_id = fixture.receive_context(&task).await;
            fixture.dispatch_receipt(&task, artifact_id).await;
            tokio::time::timeout(Duration::from_secs(10), ticking)
                .await
                .expect("ticks are bounded")
                .unwrap();
            fixture.assert_context_completed(&task).await;
        }
        fixture.drop().await;
    }

    #[tokio::test]
    async fn a_context_claim_abandoned_by_an_earlier_release_fails_closed() {
        let Some(fixture) = ConnectorSchedulerFixture::create(8).await else {
            return;
        };
        for receipt_before_recovery in [false, true] {
            let task = fixture.start_first_command(FirstCommand::Context).await;
            fixture.abandon_claim(&task).await;
            if receipt_before_recovery {
                let artifact_id = fixture.receive_context(&task).await;
                fixture.dispatch_receipt(&task, artifact_id).await;
                assert_eq!(fixture.receipt_state(artifact_id).await, "late");
            }

            assert_eq!(fixture.dispatcher.tick_agent_commands(8).await.unwrap(), 1);
            fixture.assert_failed_unavailable(&task).await;
            assert_eq!(fixture.dispatcher.tick_agent_commands(8).await.unwrap(), 0);

            if !receipt_before_recovery {
                let artifact_id = fixture.receive_context(&task).await;
                fixture.dispatch_receipt(&task, artifact_id).await;
                assert_eq!(fixture.receipt_state(artifact_id).await, "late");
                fixture.assert_failed_unavailable(&task).await;
            }
        }
        fixture.drop().await;
    }
}
