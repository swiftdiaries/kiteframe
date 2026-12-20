use std::{
    fmt,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use agent_client_protocol::{
    Agent, ByteStreams, Client, ConnectTo, ConnectionTo, Dispatch, HandleDispatchFrom, Handled,
};
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};

use super::{
    AuthenticatedConnection, ProtocolConnection,
    dispatch::dispatch_application,
    permissions::{PermissionObserver, observe_permissions},
};

#[derive(Clone)]
pub struct AcpService {
    application: Arc<crate::Application>,
    store: Arc<crate::PostgresStore>,
    authenticated: AuthenticatedConnection,
    v2_runtime_enabled: bool,
    accepting: Arc<AtomicBool>,
    healthy: Arc<AtomicBool>,
    admission_permit: Option<Arc<tokio::sync::OwnedSemaphorePermit>>,
}

impl AcpService {
    #[must_use]
    pub fn new(
        application: Arc<crate::Application>,
        store: Arc<crate::PostgresStore>,
        authenticated: AuthenticatedConnection,
        v2_runtime_enabled: bool,
    ) -> Self {
        Self {
            application,
            store,
            authenticated,
            v2_runtime_enabled,
            accepting: Arc::new(AtomicBool::new(true)),
            healthy: Arc::new(AtomicBool::new(true)),
            admission_permit: None,
        }
    }

    pub(super) fn with_accepting(mut self, accepting: Arc<AtomicBool>) -> Self {
        self.accepting = accepting;
        self
    }

    pub(super) fn with_health(mut self, healthy: Arc<AtomicBool>) -> Self {
        self.healthy = healthy;
        self
    }

    pub(super) fn with_admission_permit(
        mut self,
        permit: Arc<tokio::sync::OwnedSemaphorePermit>,
    ) -> Self {
        self.admission_permit = Some(permit);
        self
    }

    pub fn begin_shutdown(&self) {
        self.accepting.store(false, Ordering::Release);
    }

    fn v1_builder(self) -> impl ConnectTo<Client> {
        self.builder_with(Agent.builder())
    }

    #[cfg(feature = "acp-v2")]
    fn v2_builder(self) -> impl ConnectTo<Client> {
        self.builder_with(Agent.v2())
    }

    fn builder_with<H, R, C>(
        self,
        builder: agent_client_protocol::Builder<Agent, H, R, C>,
    ) -> impl ConnectTo<Client>
    where
        H: HandleDispatchFrom<Client> + 'static,
        R: agent_client_protocol::RunWithConnectionTo<Client> + 'static,
        C: agent_client_protocol::HandleConnectionClose<Client> + 'static,
    {
        let connection = Arc::new(ProtocolConnection::new(
            self.authenticated,
            self.v2_runtime_enabled,
        ));
        let permission_wake = Arc::new(tokio::sync::Notify::new());
        builder
            .with_handler(SemanticHandler {
                application: self.application.clone(),
                connection: connection.clone(),
                accepting: self.accepting.clone(),
                healthy: self.healthy.clone(),
                permission_wake: permission_wake.clone(),
                _admission_permit: self.admission_permit.clone(),
            })
            .with_spawned(move |client| {
                observe_permissions(
                    PermissionObserver {
                        application: self.application,
                        store: self.store,
                        connection,
                        wake: permission_wake,
                        accepting: self.accepting,
                        healthy: self.healthy,
                    },
                    client,
                )
            })
    }
}

impl ConnectTo<Client> for AcpService {
    async fn connect_to(self, client: impl ConnectTo<Agent>) -> agent_client_protocol::Result<()> {
        let accepting = self.accepting.clone();
        let connecting = async move {
            #[cfg(feature = "acp-v2")]
            {
                let v2_runtime_enabled = self.v2_runtime_enabled;
                let mut router = Agent.protocol_router().with_v1(self.clone().v1_builder());
                if v2_runtime_enabled {
                    router = router.with_v2(self.v2_builder());
                }
                router.connect_to(client).await
            }
            #[cfg(not(feature = "acp-v2"))]
            {
                self.v1_builder().connect_to(client).await
            }
        };
        tokio::pin!(connecting);
        tokio::select! {
            result = &mut connecting => result,
            () = wait_until_draining(accepting) => Ok(()),
        }
    }
}

async fn wait_until_draining(accepting: Arc<AtomicBool>) {
    while accepting.load(Ordering::Acquire) {
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
}

pub(super) fn connection_accepting(accepting: &AtomicBool, healthy: &AtomicBool) -> bool {
    accepting.load(Ordering::Acquire) && healthy.load(Ordering::Acquire)
}

pub async fn serve_acp_stream<R, W>(
    reader: R,
    writer: W,
    application: Arc<crate::Application>,
    store: Arc<crate::PostgresStore>,
    connection: AuthenticatedConnection,
    v2_runtime_enabled: bool,
) -> agent_client_protocol::Result<()>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    AcpService::new(application, store, connection, v2_runtime_enabled)
        .connect_to(ByteStreams::new(writer.compat_write(), reader.compat()))
        .await
}

#[derive(Clone)]
struct SemanticHandler {
    application: Arc<crate::Application>,
    connection: Arc<ProtocolConnection>,
    accepting: Arc<AtomicBool>,
    healthy: Arc<AtomicBool>,
    permission_wake: Arc<tokio::sync::Notify>,
    _admission_permit: Option<Arc<tokio::sync::OwnedSemaphorePermit>>,
}

impl HandleDispatchFrom<Client> for SemanticHandler {
    async fn handle_dispatch_from(
        &mut self,
        dispatch: Dispatch,
        _client: ConnectionTo<Client>,
    ) -> agent_client_protocol::Result<Handled<Dispatch>> {
        match dispatch {
            Dispatch::Request(request, responder) => {
                let method = request.method.clone();
                let task_revision = logged_task_revision(&method, &request.params);
                let (result, error_code) = if connection_accepting(&self.accepting, &self.healthy) {
                    let dispatched = dispatch_application(
                        &self.application,
                        &self.connection,
                        method.as_str(),
                        request.params,
                    )
                    .await;
                    let error_code = dispatched
                        .as_ref()
                        .err()
                        .map_or("none", logged_protocol_error);
                    (dispatched.map_err(protocol_sdk_error), error_code)
                } else {
                    (
                        Err(agent_client_protocol::Error::request_cancelled()
                            .data("service is shutting down")),
                        "request_cancelled",
                    )
                };
                let succeeded = result.is_ok();
                log_acp_request(
                    &method,
                    &self.connection.authenticated.transport,
                    result.is_ok(),
                    error_code,
                    task_revision,
                );
                responder.respond_with_result(result.map(|outcome| outcome.value))?;
                if succeeded {
                    self.permission_wake.notify_one();
                }
                Ok(Handled::Yes)
            }
            Dispatch::Notification(notification) => {
                let task_revision =
                    logged_task_revision(&notification.method, &notification.params);
                let error_code = if connection_accepting(&self.accepting, &self.healthy) {
                    dispatch_application(
                        &self.application,
                        &self.connection,
                        notification.method.as_str(),
                        notification.params,
                    )
                    .await
                    .as_ref()
                    .err()
                    .map_or("none", logged_protocol_error)
                } else {
                    "request_cancelled"
                };
                tracing::info!(
                    method = logged_method(&notification.method),
                    transport = ?self.connection.authenticated.transport,
                    error_code,
                    task_revision = task_revision.unwrap_or_default(),
                    task_revision_known = task_revision.is_some(),
                    "ACP notification handled"
                );
                Ok(Handled::Yes)
            }
            Dispatch::Response(_, _) => Ok(Handled::No {
                message: dispatch,
                retry: false,
            }),
        }
    }

    fn describe_chain(&self) -> impl fmt::Debug {
        "kiteframe semantic dispatcher"
    }
}

fn logged_task_revision(method: &str, params: &Value) -> Option<u64> {
    match method {
        "_kiteframe/agent/start"
        | "_kiteframe/task/pause"
        | "_kiteframe/task/resume"
        | "_kiteframe/task/cancel" => params.get("expectedTaskRevision")?.as_u64(),
        _ => None,
    }
}

fn log_acp_request(
    method: &str,
    transport: &crate::TransportKind,
    success: bool,
    error_code: &'static str,
    task_revision: Option<u64>,
) {
    tracing::info!(
        method = logged_method(method),
        transport = ?transport,
        success,
        error_code,
        task_revision = task_revision.unwrap_or_default(),
        task_revision_known = task_revision.is_some(),
        "ACP request handled"
    );
}

fn logged_protocol_error(error: &crate::ProtocolError) -> &'static str {
    match error {
        crate::ProtocolError::StableApplication { code, .. } => code,
        crate::ProtocolError::InvalidPayload(_)
        | crate::ProtocolError::UnsupportedVersion(_)
        | crate::ProtocolError::V2Disabled
        | crate::ProtocolError::McpUnavailable => "invalid_params",
        crate::ProtocolError::UnsupportedMethod(_) => "method_not_found",
        crate::ProtocolError::MissingSession => "missing_session",
        crate::ProtocolError::SessionMismatch => "session_mismatch",
        crate::ProtocolError::AlreadyNegotiated => "already_negotiated",
        crate::ProtocolError::NotNegotiated => "not_negotiated",
        crate::ProtocolError::PermissionCancelled => "permission_cancelled",
        crate::ProtocolError::SessionExpired => "session_expired",
        crate::ProtocolError::WorkingDirectoryMismatch => "working_directory_mismatch",
        crate::ProtocolError::McpConfigurationRequired => "mcp_configuration_required",
        crate::ProtocolError::Application(_) | crate::ProtocolError::UnexpectedResult(_) => {
            "application_failure"
        }
    }
}

fn logged_method(method: &str) -> &'static str {
    match method {
        "initialize" => "initialize",
        "session/new" => "session/new",
        "session/load" => "session/load",
        "session/list" => "session/list",
        "session/resume" => "session/resume",
        "session/close" => "session/close",
        "_kiteframe/workflow/publish" => "_kiteframe/workflow/publish",
        "_kiteframe/definition/publish" => "_kiteframe/definition/publish",
        "_kiteframe/run/start" => "_kiteframe/run/start",
        "_kiteframe/run/get" => "_kiteframe/run/get",
        "_kiteframe/run/answer" => "_kiteframe/run/answer",
        "_kiteframe/run/cancel" => "_kiteframe/run/cancel",
        "_kiteframe/run/recovery/retry" => "_kiteframe/run/recovery/retry",
        "_kiteframe/session/policy/update" => "_kiteframe/session/policy/update",
        "_kiteframe/run/event" => "_kiteframe/run/event",
        "_kiteframe/task/submit" => "_kiteframe/task/submit",
        "_kiteframe/task/get" => "_kiteframe/task/get",
        "_kiteframe/agent/start" => "_kiteframe/agent/start",
        "_kiteframe/agent/get" => "_kiteframe/agent/get",
        "_kiteframe/task/pause" => "_kiteframe/task/pause",
        "_kiteframe/task/resume" => "_kiteframe/task/resume",
        "_kiteframe/task/cancel" => "_kiteframe/task/cancel",
        "_kiteframe/task/events" => "_kiteframe/task/events",
        "_kiteframe/assignment/start" => "_kiteframe/assignment/start",
        "_kiteframe/assignment/get" => "_kiteframe/assignment/get",
        _ => "unknown",
    }
}

pub(super) fn protocol_sdk_error(error: crate::ProtocolError) -> agent_client_protocol::Error {
    crate::protocol::types::encode_protocol_error(&error)
}

#[cfg(test)]
mod tests {
    use std::{
        collections::BTreeSet,
        io::Write,
        sync::{Arc, Mutex},
    };

    #[derive(Clone)]
    struct CaptureLogs(Arc<Mutex<Vec<u8>>>);

    impl<'writer> tracing_subscriber::fmt::MakeWriter<'writer> for CaptureLogs {
        type Writer = Self;

        fn make_writer(&'writer self) -> Self::Writer {
            self.clone()
        }
    }

    impl Write for CaptureLogs {
        fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
            self.0.lock().expect("log capture poisoned").extend(buffer);
            Ok(buffer.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn lifecycle_failure_logs_use_only_allowlisted_coarse_metadata() {
        let captured = Arc::new(Mutex::new(Vec::new()));
        let subscriber = tracing_subscriber::fmt()
            .json()
            .with_max_level(tracing::Level::INFO)
            .with_writer(CaptureLogs(captured.clone()))
            .finish();
        let sensitive_params = serde_json::json!({
            "expectedTaskRevision": 7,
            "objective": "sentinel-objective",
            "constraints": ["sentinel-constraint"],
            "blockedWhen": ["sentinel-blocked"],
            "repository": "sentinel-owner/sentinel-repository",
            "idempotencyKey": "sentinel-idempotency-key",
            "evidenceId": "019ff3d8-9d86-7de0-9070-0f0185d5f413",
            "evidenceDigest": "sentinel-evidence-digest",
            "prompt": "sentinel-prompt",
            "modelOutput": "sentinel-model-output"
        });
        let revision = super::logged_task_revision("_kiteframe/agent/start", &sensitive_params);
        let failures = [
            crate::ProtocolError::from(crate::StoreError::AgentTransitionInvalid(
                "sentinel-invalid-start-detail".to_owned(),
            )),
            crate::ProtocolError::from(crate::StoreError::GoalEvidenceIncomplete),
        ];

        tracing::subscriber::with_default(subscriber, || {
            for error in &failures {
                super::log_acp_request(
                    "_kiteframe/agent/start",
                    &crate::TransportKind::Stdio,
                    false,
                    super::logged_protocol_error(error),
                    revision,
                );
            }
        });

        let logs = String::from_utf8(captured.lock().expect("log capture poisoned").clone())
            .expect("logs are UTF-8");
        let entries = logs
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).expect("JSON log"))
            .collect::<Vec<_>>();
        assert_eq!(entries.len(), 2);
        let allowed = BTreeSet::from([
            "error_code",
            "message",
            "method",
            "success",
            "task_revision",
            "task_revision_known",
            "transport",
        ]);
        let codes = entries
            .iter()
            .map(|entry| {
                let fields = entry["fields"].as_object().expect("structured log fields");
                assert_eq!(
                    fields.keys().map(String::as_str).collect::<BTreeSet<_>>(),
                    allowed
                );
                assert_eq!(fields["method"], "_kiteframe/agent/start");
                assert_eq!(fields["task_revision"], 7);
                assert_eq!(fields["task_revision_known"], true);
                assert_eq!(fields["success"], false);
                fields["error_code"].as_str().unwrap().to_owned()
            })
            .collect::<BTreeSet<_>>();
        assert_eq!(
            codes,
            BTreeSet::from([
                "agent_transition_invalid".to_owned(),
                "goal_evidence_invalid".to_owned(),
            ])
        );
        for sensitive in [
            "sentinel-objective",
            "sentinel-constraint",
            "sentinel-blocked",
            "sentinel-owner/sentinel-repository",
            "sentinel-idempotency-key",
            "019ff3d8-9d86-7de0-9070-0f0185d5f413",
            "sentinel-evidence-digest",
            "sentinel-prompt",
            "sentinel-model-output",
            "sentinel-invalid-start-detail",
        ] {
            assert!(!logs.contains(sensitive), "log leaked: {sensitive}");
        }
    }
}
