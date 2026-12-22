use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    io::Write,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use agent_client_protocol::{
    Channel, Client, ConnectTo, RawJsonRpcMessage, TransportBatch, TransportFrame,
    schema::v1::RequestId,
};
use agent_client_protocol_http::HttpClient;
use async_trait::async_trait;
use async_tungstenite::{
    WebSocketStream,
    tokio::{ConnectStream, connect_async},
    tungstenite::{Message as WsMessage, client::IntoClientRequest},
};
use futures::StreamExt;
use http::{HeaderMap, HeaderValue, header::AUTHORIZATION};
use kiteframe::protocol::transport::{
    AcpService, BearerAuthenticator, RemoteService, serve_acp_stream,
};
use kiteframe::{
    Application, AuthenticatedConnection, CatalogTool, ClosedSchema, EffectKind, Engine,
    EngineConfig, InProcessToolRegistry, PermissionRequestId, PersistedAuthorizer, PostgresStore,
    PrincipalId, RecoverySupport, RunId, RunState, Secret, SessionId, ToolCatalogSnapshot,
    TransportKind,
};
use kiteframe_ai::{ModelClient, ModelError, ModelRequest, ModelResponse};
use serde_json::{Value, json};
use sqlx::Row;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines, ReadHalf, WriteHalf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use uuid::Uuid;

struct UnusedModel;

struct ScriptedModel(Mutex<VecDeque<Vec<Value>>>);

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

#[async_trait]
impl ModelClient for UnusedModel {
    async fn respond(&self, _request: ModelRequest) -> Result<ModelResponse, ModelError> {
        Err(ModelError::Protocol(
            "model is not used by transport tests".to_owned(),
        ))
    }
}

#[async_trait]
impl ModelClient for ScriptedModel {
    async fn respond(&self, _request: ModelRequest) -> Result<ModelResponse, ModelError> {
        Ok(ModelResponse {
            items: self
                .0
                .lock()
                .expect("scripted model lock poisoned")
                .pop_front()
                .expect("scripted model response"),
        })
    }
}

fn principal(label: &str) -> PrincipalId {
    PrincipalId::new(format!("transport-{label}-{}", Uuid::now_v7())).unwrap()
}

fn ready_model() -> Arc<AtomicBool> {
    Arc::new(AtomicBool::new(true))
}

async fn application() -> (Arc<Application>, Arc<PostgresStore>) {
    let (application, store, _) = application_with_model(Arc::new(UnusedModel)).await;
    (application, store)
}

async fn application_with_model(
    model: Arc<dyn ModelClient>,
) -> (Arc<Application>, Arc<PostgresStore>, Arc<Engine>) {
    let database_url =
        std::env::var("DATABASE_URL").expect("DATABASE_URL is required for transport conformance");
    let store = Arc::new(PostgresStore::connect(&database_url).await.expect("store"));
    let engine = Arc::new(Engine {
        store: store.clone(),
        model,
        tools: Arc::new(InProcessToolRegistry::new()),
        authorizer: Arc::new(PersistedAuthorizer::new(store.clone())),
        config: EngineConfig::default(),
    });
    (
        Arc::new(Application::new(store.clone(), engine.clone())),
        store,
        engine,
    )
}

#[async_trait]
trait RpcPeer {
    async fn request(&mut self, method: &str, params: Value) -> Value;
    /// Sends a request without reading anything and returns its id.
    async fn send_request(&mut self, method: &str, params: Value) -> i64;
    async fn next_message(&mut self) -> Value;
    async fn respond(&mut self, id: Value, result: Value);
    async fn close(&mut self);

    /// Sends a response, then a request behind it on the same ordered input,
    /// and returns the request's reply. The server reads its input in order,
    /// so the reply proves it has read the response. Permission re-offers the
    /// server sends meanwhile, and their cancellations, are skipped; nothing
    /// else may come first.
    async fn respond_then_request(
        &mut self,
        id: Value,
        result: Value,
        method: &str,
        params: Value,
    ) -> Value
    where
        Self: Send,
    {
        self.respond(id, result).await;
        let id = self.send_request(method, params).await;
        let mut reoffers = Vec::new();
        loop {
            let message = self.next_message().await;
            if message.get("method").is_none() {
                assert_eq!(message["id"], id, "unexpected reply: {message}");
                return message;
            }
            skip_permission_reoffer(&message, &mut reoffers);
        }
    }
}

/// The server re-offers a still-pending permission with a fresh id once the
/// earlier offer is answered, and cancels that re-offer once it sees the
/// request resolved, so a reader waiting for its own reply may see either.
/// Records re-offer ids so a cancellation must name one already seen.
fn skip_permission_reoffer(message: &Value, reoffers: &mut Vec<Value>) {
    match message["method"].as_str() {
        Some("session/request_permission") => reoffers.push(message["id"].clone()),
        Some("$/cancel_request") => assert!(
            reoffers.contains(&message["params"]["requestId"]),
            "a cancellation may only name a skipped re-offer: {message}"
        ),
        _ => panic!("only a permission re-offer may precede a reply: {message}"),
    }
}

struct StdioPeer {
    lines: Lines<BufReader<ReadHalf<tokio::io::DuplexStream>>>,
    writer: WriteHalf<tokio::io::DuplexStream>,
    server: Option<tokio::task::JoinHandle<agent_client_protocol::Result<()>>>,
    next_id: i64,
}

impl StdioPeer {
    fn new(
        application: Arc<Application>,
        store: Arc<PostgresStore>,
        principal: PrincipalId,
    ) -> Self {
        Self::with_v2(application, store, principal, false)
    }

    fn with_v2(
        application: Arc<Application>,
        store: Arc<PostgresStore>,
        principal: PrincipalId,
        v2_runtime_enabled: bool,
    ) -> Self {
        let (client, server) = tokio::io::duplex(64 * 1024);
        let (reader, writer) = tokio::io::split(client);
        let (server_reader, server_writer) = tokio::io::split(server);
        let server = tokio::spawn(serve_acp_stream(
            server_reader,
            server_writer,
            application,
            store,
            AuthenticatedConnection {
                principal,
                transport: TransportKind::Stdio,
            },
            v2_runtime_enabled,
        ));
        Self {
            lines: BufReader::new(reader).lines(),
            writer,
            server: Some(server),
            next_id: 1,
        }
    }

    async fn next_message(&mut self) -> Value {
        let line = self
            .lines
            .next_line()
            .await
            .expect("read stdio message")
            .expect("stdio message before EOF");
        serde_json::from_str(&line).expect("JSON-RPC message")
    }

    async fn respond(&mut self, id: Value, result: Value) {
        let response = json!({"jsonrpc": "2.0", "id": id, "result": result});
        self.writer
            .write_all(format!("{response}\n").as_bytes())
            .await
            .expect("write stdio response");
        self.writer.flush().await.expect("flush stdio response");
    }

    async fn respond_error(&mut self, id: Value) {
        let response = json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {"code": -32800, "message": "client declined response"}
        });
        self.writer
            .write_all(format!("{response}\n").as_bytes())
            .await
            .expect("write stdio error response");
        self.writer
            .flush()
            .await
            .expect("flush stdio error response");
    }
}

#[async_trait]
impl RpcPeer for StdioPeer {
    async fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.send_request(method, params).await;
        let response = self.next_message().await;
        assert_eq!(response["id"], id);
        response
    }

    async fn send_request(&mut self, method: &str, params: Value) -> i64 {
        let id = self.next_id;
        self.next_id += 1;
        let request = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        self.writer
            .write_all(format!("{request}\n").as_bytes())
            .await
            .expect("write stdio request");
        self.writer.flush().await.expect("flush stdio request");
        id
    }

    async fn next_message(&mut self) -> Value {
        StdioPeer::next_message(self).await
    }

    async fn respond(&mut self, id: Value, result: Value) {
        StdioPeer::respond(self, id, result).await;
    }

    async fn close(&mut self) {
        self.writer.shutdown().await.expect("close stdio input");
        self.server
            .take()
            .expect("stdio server")
            .await
            .expect("join stdio server")
            .expect("serve stdio");
    }
}

struct NdjsonPeer {
    lines: Lines<BufReader<ReadHalf<tokio::io::DuplexStream>>>,
    writer: WriteHalf<tokio::io::DuplexStream>,
    server: Option<tokio::task::JoinHandle<std::io::Result<()>>>,
    next_id: i64,
}

impl NdjsonPeer {
    fn new(application: Arc<Application>, principal: PrincipalId) -> Self {
        let (client, server) = tokio::io::duplex(64 * 1024);
        let (reader, writer) = tokio::io::split(client);
        let (server_reader, server_writer) = tokio::io::split(server);
        let connection = AuthenticatedConnection {
            principal,
            transport: TransportKind::Stdio,
        };
        let server = tokio::spawn(async move {
            kiteframe::serve_ndjson(
                BufReader::new(server_reader),
                server_writer,
                application.as_ref(),
                &connection,
            )
            .await
        });
        Self {
            lines: BufReader::new(reader).lines(),
            writer,
            server: Some(server),
            next_id: 1,
        }
    }
}

#[async_trait]
impl RpcPeer for NdjsonPeer {
    async fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.send_request(method, params).await;
        let line = self
            .lines
            .next_line()
            .await
            .expect("read NDJSON response")
            .expect("NDJSON response before EOF");
        let response: Value = serde_json::from_str(&line).expect("JSON-RPC NDJSON response");
        assert_eq!(response["id"], id);
        response
    }

    async fn send_request(&mut self, method: &str, params: Value) -> i64 {
        let id = self.next_id;
        self.next_id += 1;
        let request = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        self.writer
            .write_all(format!("{request}\n").as_bytes())
            .await
            .expect("write NDJSON request");
        self.writer.flush().await.expect("flush NDJSON request");
        id
    }

    async fn next_message(&mut self) -> Value {
        let line = self
            .lines
            .next_line()
            .await
            .expect("read NDJSON message")
            .expect("NDJSON message before EOF");
        serde_json::from_str(&line).expect("JSON-RPC NDJSON message")
    }

    async fn respond(&mut self, id: Value, result: Value) {
        let response = json!({"jsonrpc": "2.0", "id": id, "result": result});
        self.writer
            .write_all(format!("{response}\n").as_bytes())
            .await
            .expect("write NDJSON response");
        self.writer.flush().await.expect("flush NDJSON response");
    }

    async fn close(&mut self) {
        self.writer.shutdown().await.expect("close NDJSON input");
        self.server
            .take()
            .expect("NDJSON server")
            .await
            .expect("join NDJSON server")
            .expect("serve NDJSON");
    }
}

struct HttpPeer {
    channel: Channel,
    driver: Option<tokio::task::JoinHandle<agent_client_protocol::Result<()>>>,
    next_id: i64,
}

impl HttpPeer {
    fn new(address: std::net::SocketAddr, token: &str) -> Self {
        let mut headers = HeaderMap::new();
        headers.insert(
            AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {token}")).unwrap(),
        );
        let http = reqwest::Client::builder()
            .default_headers(headers)
            .build()
            .expect("HTTP client");
        let transport = HttpClient::with_endpoint_and_client(format!("http://{address}/acp"), http)
            .expect("ACP HTTP client");
        let (channel, driver) = ConnectTo::<Client>::into_channel_and_future(transport);
        Self {
            channel,
            driver: Some(tokio::spawn(driver)),
            next_id: 1,
        }
    }

    async fn receive(&mut self) -> Value {
        let frame = self
            .channel
            .rx
            .next()
            .await
            .expect("HTTP message before close");
        serde_json::from_str(&frame.to_json().expect("serialize HTTP message"))
            .expect("JSON-RPC HTTP message")
    }
}

#[async_trait]
impl RpcPeer for HttpPeer {
    async fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.send_request(method, params).await;
        let response = self.receive().await;
        assert_eq!(response["id"], id);
        response
    }

    async fn send_request(&mut self, method: &str, params: Value) -> i64 {
        let id = self.next_id;
        self.next_id += 1;
        let message = RawJsonRpcMessage::request(method.to_owned(), params, RequestId::Number(id))
            .expect("JSON-RPC request");
        self.channel
            .tx
            .unbounded_send(TransportFrame::Single(message))
            .expect("send HTTP request");
        id
    }

    async fn next_message(&mut self) -> Value {
        self.receive().await
    }

    async fn respond(&mut self, id: Value, result: Value) {
        let id = serde_json::from_value(id).expect("JSON-RPC request id");
        self.channel
            .tx
            .unbounded_send(TransportFrame::Single(RawJsonRpcMessage::response(
                id,
                Ok(result),
            )))
            .expect("send HTTP response");
    }

    // Separate POSTs for a response and a request can reach the server in
    // either order, so send both in one batch, which the server reads in order.
    async fn respond_then_request(
        &mut self,
        id: Value,
        result: Value,
        method: &str,
        params: Value,
    ) -> Value {
        let request_id = self.next_id;
        self.next_id += 1;
        let response_id = serde_json::from_value(id).expect("JSON-RPC request id");
        let batch = TransportBatch::from_messages([
            RawJsonRpcMessage::response(response_id, Ok(result)),
            RawJsonRpcMessage::request(method.to_owned(), params, RequestId::Number(request_id))
                .expect("JSON-RPC request"),
        ])
        .expect("non-empty batch");
        self.channel
            .tx
            .unbounded_send(TransportFrame::Batch(batch))
            .expect("send HTTP batch");
        // A permission re-offer arrives on the event stream, as its own frame
        // or batched with other messages, before or alongside the batch reply.
        let mut reoffers = Vec::new();
        loop {
            let frame = self.receive().await;
            let messages = match frame.as_array() {
                Some(messages) => messages.clone(),
                None => vec![frame.clone()],
            };
            let mut replies = Vec::new();
            for message in messages {
                if message.get("method").is_some() {
                    skip_permission_reoffer(&message, &mut reoffers);
                } else {
                    replies.push(message);
                }
            }
            match replies.as_slice() {
                [] => {}
                [reply] if reply["id"] == request_id => return reply.clone(),
                _ => panic!("HTTP batch must reply to exactly its one request: {frame}"),
            }
        }
    }

    async fn close(&mut self) {
        self.channel.tx.close_channel();
        self.driver
            .take()
            .expect("HTTP driver")
            .await
            .expect("join HTTP driver")
            .expect("drive HTTP transport");
    }
}

struct WebSocketPeer {
    socket: WebSocketStream<ConnectStream>,
    next_id: i64,
}

impl WebSocketPeer {
    async fn connect(address: std::net::SocketAddr, token: &str) -> Self {
        let mut request = format!("ws://{address}/acp")
            .into_client_request()
            .expect("WebSocket request");
        request.headers_mut().insert(
            AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {token}")).unwrap(),
        );
        let (socket, response) = connect_async(request).await.expect("connect WebSocket");
        assert_eq!(response.status(), http::StatusCode::SWITCHING_PROTOCOLS);
        Self { socket, next_id: 1 }
    }

    async fn receive(&mut self) -> Value {
        loop {
            match self.socket.next().await.expect("WebSocket message") {
                Ok(WsMessage::Text(text)) => {
                    return serde_json::from_str(&text).expect("JSON-RPC WebSocket message");
                }
                Ok(WsMessage::Ping(_) | WsMessage::Pong(_)) => {}
                Ok(other) => panic!("unexpected WebSocket frame: {other:?}"),
                Err(error) => panic!("WebSocket receive failed: {error}"),
            }
        }
    }
}

#[async_trait]
impl RpcPeer for WebSocketPeer {
    async fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.send_request(method, params).await;
        let response = self.receive().await;
        assert_eq!(response["id"], id);
        response
    }

    async fn send_request(&mut self, method: &str, params: Value) -> i64 {
        let id = self.next_id;
        self.next_id += 1;
        let request = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        self.socket
            .send(WsMessage::Text(request.to_string().into()))
            .await
            .expect("send WebSocket request");
        id
    }

    async fn next_message(&mut self) -> Value {
        self.receive().await
    }

    async fn respond(&mut self, id: Value, result: Value) {
        let response = json!({"jsonrpc": "2.0", "id": id, "result": result});
        self.socket
            .send(WsMessage::Text(response.to_string().into()))
            .await
            .expect("send WebSocket response");
    }

    async fn close(&mut self) {
        self.socket.close(None).await.expect("close WebSocket");
    }
}

struct TestServer {
    address: std::net::SocketAddr,
    shutdown: Option<oneshot::Sender<()>>,
    task: tokio::task::JoinHandle<std::io::Result<()>>,
}

impl TestServer {
    async fn start(service: &RemoteService) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind ACP server");
        let address = listener.local_addr().expect("ACP server address");
        let (shutdown, receiver) = oneshot::channel();
        let router = service.router();
        let task = tokio::spawn(async move {
            axum::serve(listener, router)
                .with_graceful_shutdown(async move {
                    let _ = receiver.await;
                })
                .await
        });
        Self {
            address,
            shutdown: Some(shutdown),
            task,
        }
    }

    async fn stop(mut self) {
        let _ = self.shutdown.take().expect("shutdown sender").send(());
        self.task
            .await
            .expect("join ACP server")
            .expect("serve ACP");
    }
}

fn success(response: Value) -> Value {
    assert!(
        response.get("error").is_none(),
        "JSON-RPC error: {response}"
    );
    response["result"].clone()
}

async fn wait_for_connection_capacity(remote: &RemoteService, expected: usize) {
    tokio::time::timeout(Duration::from_secs(2), async {
        while remote.available_connection_capacity() != expected {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "connection capacity did not become {expected}; observed {}",
            remote.available_connection_capacity()
        )
    });
}

struct PendingPermissionFixture {
    session: Value,
    session_id: SessionId,
    run_id: RunId,
    request_id: PermissionRequestId,
}

async fn create_pending_permission<P: RpcPeer + Send>(
    peer: &mut P,
    store: &PostgresStore,
    engine: &Engine,
    protocol_version: u16,
) -> PendingPermissionFixture {
    let initialize = if protocol_version == 1 {
        json!({
            "protocolVersion": 1,
            "clientCapabilities": {},
            "clientInfo": {"name": "permission-test", "version": "1.0.0"}
        })
    } else {
        json!({
            "protocolVersion": 2,
            "capabilities": {},
            "info": {"name": "permission-test", "version": "2.0.0"}
        })
    };
    success(peer.request("initialize", initialize).await);
    let new_session = if protocol_version == 1 {
        json!({"cwd": "/tmp/kiteframe-permission", "mcpServers": []})
    } else {
        json!({"cwd": "/tmp/kiteframe-permission"})
    };
    let session = success(peer.request("session/new", new_session).await);
    let session_id = SessionId::new(
        Uuid::parse_str(session["sessionId"].as_str().expect("session id")).unwrap(),
    );
    let descriptor = CatalogTool::new(
        "docs/search",
        "docs",
        "Search records",
        ClosedSchema::object("input", BTreeMap::new()),
        ClosedSchema::object("output", BTreeMap::new()),
        BTreeSet::new(),
        EffectKind::ReadOnly,
        RecoverySupport::NotRequired,
    )
    .expect("permission tool");
    let catalog = ToolCatalogSnapshot::new(session_id.clone(), Uuid::now_v7(), [descriptor])
        .expect("permission catalog");
    store
        .append_catalog_epoch(&catalog)
        .await
        .expect("append permission catalog");
    let workflow_name = format!("permission{}", Uuid::now_v7().simple());
    let source = format!(
        "workflow {workflow_name}() -> string {{ start t() }} task t() -> string {{ prompt \"\"\"permission\"\"\" tools [search] on ok(answer: string) {{ done answer }} }}"
    );
    let definition = success(
        peer.request("_kiteframe/workflow/publish", json!({"source": source}))
            .await,
    );
    let started = success(
        peer.request(
            "_kiteframe/run/start",
            json!({
                "sessionId": session["sessionId"],
                "workflowName": workflow_name,
                "version": definition["version"],
                "input": {},
                "idempotencyKey": format!("permission-{}", Uuid::now_v7())
            }),
        )
        .await,
    );
    let run_id = RunId::new(
        Uuid::parse_str(started["id"].as_str().expect("started run id")).expect("run UUID"),
    );
    assert_eq!(engine.tick_run(run_id.clone()).await.expect("tick run"), 1);
    assert_eq!(
        store
            .get_run(session_id.clone(), run_id.clone())
            .await
            .expect("waiting run")
            .state,
        RunState::WaitingForPermission
    );
    let request_id: Uuid = sqlx::query_scalar(
        "SELECT id FROM permission_requests WHERE run_id = $1 AND state = 'pending'",
    )
    .bind(*run_id.as_uuid())
    .fetch_one(store.pool())
    .await
    .expect("pending permission id");
    let request_id = PermissionRequestId::new(request_id);
    PendingPermissionFixture {
        session,
        session_id,
        run_id,
        request_id,
    }
}

async fn exercise_permission<P: RpcPeer + Send>(
    peer: &mut P,
    store: &PostgresStore,
    engine: &Engine,
    protocol_version: u16,
) {
    let PendingPermissionFixture {
        session,
        session_id,
        run_id,
        request_id,
    } = create_pending_permission(peer, store, engine, protocol_version).await;
    let permission = tokio::time::timeout(Duration::from_secs(2), peer.next_message())
        .await
        .expect("transport must emit an unsolicited permission request");
    assert_eq!(permission["method"], "session/request_permission");
    assert_eq!(permission["params"]["sessionId"], session["sessionId"]);
    if protocol_version == 1 {
        assert_eq!(permission["params"]["toolCall"]["status"], "pending");
    } else {
        assert!(permission["params"]["title"].is_string());
        assert_eq!(permission["params"]["subject"]["type"], "tool_call");
    }
    assert!(
        permission["params"]["options"]
            .as_array()
            .expect("permission options")
            .iter()
            .any(|option| option["optionId"] == "deny-once")
    );

    // The unknown-id response carries the opposite choice, so if it were wrongly
    // matched to the permission, the deny assertions below would fail.
    success(
        peer.respond_then_request(
            json!(format!("unknown-{}", Uuid::now_v7())),
            json!({"outcome": {"outcome": "selected", "optionId": "allow-once"}}),
            "_kiteframe/run/get",
            json!({"runId": run_id.as_uuid()}),
        )
        .await,
    );
    assert!(
        !store
            .pending_permission(session_id.clone(), run_id.clone(), request_id.clone())
            .await
            .expect("unknown response leaves permission pending")
            .resolved
    );

    peer.respond(
        permission["id"].clone(),
        json!({"outcome": {"outcome": "selected", "optionId": "deny-once"}}),
    )
    .await;

    // The permission resolves in one transaction and the denied tool call
    // fails in a later one, so wait for the durable denied outcome itself.
    let denied = match tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let state = permission_outcome(store, &run_id, &request_id).await;
            if state["toolCallState"] == "failed" {
                break state;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    {
        Ok(state) => state,
        Err(_) => panic!(
            "deny-once must durably fail the tool call; observed {}",
            permission_outcome(store, &run_id, &request_id).await
        ),
    };
    assert_eq!(denied["permissionState"], "resolved");
    assert_eq!(denied["resolution"], json!({"choice": "deny_once"}));
    assert_eq!(denied["frameState"], "runnable");
    assert_eq!(
        denied["toolCallError"],
        json!({
            "code": "permission_denied",
            "message": "Tool invocation denied by user"
        })
    );

    // The reply to the request queued behind the duplicate proves the server
    // has read the duplicate. Reading the deny removed this id from the pending
    // replies, so the reader drops the duplicate as an unknown id and nothing
    // is dispatched. If it ever were dispatched, the permission is already
    // resolved with the deny's key, so a resolution with another key would
    // fail with an idempotency conflict and change nothing.
    success(
        peer.respond_then_request(
            permission["id"].clone(),
            json!({"outcome": {"outcome": "selected", "optionId": "allow-once"}}),
            "_kiteframe/run/get",
            json!({"runId": run_id.as_uuid()}),
        )
        .await,
    );
    assert_eq!(
        permission_outcome(store, &run_id, &request_id).await,
        denied,
        "a duplicate allow-once response must not change the denied outcome"
    );
    assert_eq!(
        store
            .get_run(session_id.clone(), run_id.clone())
            .await
            .expect("denied run")
            .state,
        RunState::Running
    );
    let event_kinds = store
        .events_after(session_id, run_id, 0, 64)
        .await
        .expect("permission events")
        .into_iter()
        .map(|event| event.kind)
        .collect::<Vec<_>>();
    let requested = event_kinds
        .iter()
        .position(|kind| kind == "permission.requested")
        .expect("permission.requested event");
    let resolved = event_kinds
        .iter()
        .position(|kind| kind == "permission.resolved")
        .expect("permission.resolved event");
    let failed = event_kinds
        .iter()
        .position(|kind| kind == "tool.failed")
        .expect("tool.failed event");
    assert!(requested < resolved && resolved < failed);
    assert_eq!(
        event_kinds
            .iter()
            .filter(|kind| kind.as_str() == "permission.resolved")
            .count(),
        1
    );
}

/// Durable rows a permission response can change: the request, its tool
/// call and frame, and the run's event log.
async fn permission_outcome(
    store: &PostgresStore,
    run_id: &RunId,
    request_id: &PermissionRequestId,
) -> Value {
    let row = sqlx::query(
        "SELECT p.state AS permission_state, p.resolution, p.resolution_idempotency_key, \
                t.state AS tool_call_state, t.error, t.updated_at::text AS tool_call_updated_at, \
                f.state AS frame_state, f.revision AS frame_revision, \
                (SELECT COUNT(*) FROM events e WHERE e.run_id = p.run_id) AS event_count \
         FROM permission_requests p \
         JOIN frames f ON f.id = p.frame_id \
         JOIN tool_calls t ON t.frame_id = p.frame_id AND t.provider_call_id = p.provider_call_id \
         WHERE p.id = $1 AND p.run_id = $2",
    )
    .bind(*request_id.as_uuid())
    .bind(*run_id.as_uuid())
    .fetch_one(store.pool())
    .await
    .expect("permission outcome");
    json!({
        "permissionState": row.get::<String, _>("permission_state"),
        "resolution": row.get::<Option<Value>, _>("resolution"),
        "resolutionKey": row.get::<Option<String>, _>("resolution_idempotency_key"),
        "toolCallState": row.get::<String, _>("tool_call_state"),
        "toolCallError": row.get::<Option<Value>, _>("error"),
        "toolCallUpdatedAt": row.get::<String, _>("tool_call_updated_at"),
        "frameState": row.get::<String, _>("frame_state"),
        "frameRevision": row.get::<i64, _>("frame_revision"),
        "eventCount": row.get::<i64, _>("event_count"),
    })
}

#[tokio::test]
async fn all_transports_correlate_unsolicited_permission_responses() {
    let scripted = VecDeque::from([
        vec![
            json!({"type":"function_call","call_id":"permission-call","name":"docs/search","arguments":{}}),
        ],
        vec![
            json!({"type":"function_call","call_id":"permission-call","name":"docs/search","arguments":{}}),
        ],
        vec![
            json!({"type":"function_call","call_id":"permission-call","name":"docs/search","arguments":{}}),
        ],
        vec![
            json!({"type":"function_call","call_id":"permission-call","name":"docs/search","arguments":{}}),
        ],
    ]);
    let (application, store, engine) =
        application_with_model(Arc::new(ScriptedModel(Mutex::new(scripted)))).await;
    let authenticator = Arc::new(
        BearerAuthenticator::new([
            (Secret::new("permission-http"), principal("permission-http")),
            (
                Secret::new("permission-websocket"),
                principal("permission-websocket"),
            ),
        ])
        .expect("permission bearer bindings"),
    );
    let remote = RemoteService::new(
        application.clone(),
        authenticator,
        store.clone(),
        ready_model(),
    );
    remote.mark_ready();
    let server = TestServer::start(&remote).await;

    let mut stdio = StdioPeer::new(
        application.clone(),
        store.clone(),
        principal("permission-stdio"),
    );
    exercise_permission(&mut stdio, &store, &engine, 1).await;
    stdio.close().await;

    let mut http = HttpPeer::new(server.address, "permission-http");
    exercise_permission(&mut http, &store, &engine, 1).await;
    http.close().await;

    let mut websocket = WebSocketPeer::connect(server.address, "permission-websocket").await;
    exercise_permission(&mut websocket, &store, &engine, 1).await;
    websocket.close().await;

    #[cfg(feature = "acp-v2")]
    {
        let mut v2 = StdioPeer::with_v2(
            application.clone(),
            store.clone(),
            principal("permission-v2"),
            true,
        );
        exercise_permission(&mut v2, &store, &engine, 2).await;
        v2.close().await;
    }

    remote.begin_shutdown();
    server.stop().await;
}

#[tokio::test]
async fn externally_resolved_permissions_cancel_outstanding_sdk_requests() {
    let scripted = VecDeque::from([vec![json!({
        "type": "function_call",
        "call_id": "permission-external-resolution",
        "name": "docs/search",
        "arguments": {}
    })]]);
    let (application, store, engine) =
        application_with_model(Arc::new(ScriptedModel(Mutex::new(scripted)))).await;
    let owner = principal("permission-external-resolution");
    let mut first = StdioPeer::new(application.clone(), store.clone(), owner.clone());
    let PendingPermissionFixture {
        session,
        session_id,
        run_id,
        request_id,
    } = create_pending_permission(&mut first, &store, &engine, 1).await;
    let first_request = tokio::time::timeout(Duration::from_secs(2), first.next_message())
        .await
        .expect("first connection permission request");

    let mut second = StdioPeer::new(application, store.clone(), owner);
    success(
        second
            .request(
                "initialize",
                json!({
                    "protocolVersion": 1,
                    "clientCapabilities": {},
                    "clientInfo": {"name": "permission-resolver", "version": "1.0.0"}
                }),
            )
            .await,
    );
    success(
        second
            .request(
                "session/load",
                json!({
                    "sessionId": session["sessionId"],
                    "cwd": "/tmp/kiteframe-permission",
                    "mcpServers": []
                }),
            )
            .await,
    );
    let second_request = tokio::time::timeout(Duration::from_secs(2), second.next_message())
        .await
        .expect("second connection permission request");
    second
        .respond(
            second_request["id"].clone(),
            json!({"outcome": {"outcome": "selected", "optionId": "deny-once"}}),
        )
        .await;

    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if store
                .pending_permission(session_id.clone(), run_id.clone(), request_id.clone())
                .await
                .expect("externally resolved permission")
                .resolved
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("second connection must resolve permission");

    let cancellation = tokio::time::timeout(Duration::from_secs(3), first.next_message())
        .await
        .expect("first connection SDK request must be cancelled");
    assert_eq!(cancellation["method"], "$/cancel_request");
    assert_eq!(cancellation["params"]["requestId"], first_request["id"]);
    assert!(cancellation.get("id").is_none());

    second.close().await;
    first.close().await;
}

#[tokio::test]
async fn session_rebinding_preserves_an_already_correlated_permission_response() {
    let scripted = VecDeque::from([vec![json!({
        "type": "function_call",
        "call_id": "permission-rebind",
        "name": "docs/search",
        "arguments": {}
    })]]);
    let (application, store, engine) =
        application_with_model(Arc::new(ScriptedModel(Mutex::new(scripted)))).await;
    let mut peer = StdioPeer::new(application, store.clone(), principal("permission-rebind"));
    let PendingPermissionFixture {
        session_id,
        run_id,
        request_id,
        ..
    } = create_pending_permission(&mut peer, &store, &engine, 1).await;
    let permission = tokio::time::timeout(Duration::from_secs(2), peer.next_message())
        .await
        .expect("permission request before session rebind");

    success(
        peer.request(
            "session/new",
            json!({"cwd": "/tmp/kiteframe-rebound", "mcpServers": []}),
        )
        .await,
    );
    peer.respond(
        permission["id"].clone(),
        json!({"outcome": {"outcome": "selected", "optionId": "deny-once"}}),
    )
    .await;

    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if store
                .pending_permission(session_id.clone(), run_id.clone(), request_id.clone())
                .await
                .expect("original permission")
                .resolved
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("captured response must resolve its original session permission");
    peer.close().await;
}

#[tokio::test]
async fn permission_discovery_progresses_past_the_oldest_256_pending_rows() {
    let scripted = VecDeque::from([vec![json!({
        "type": "function_call",
        "call_id": "permission-page-root",
        "name": "docs/search",
        "arguments": {}
    })]]);
    let (application, store, engine) =
        application_with_model(Arc::new(ScriptedModel(Mutex::new(scripted)))).await;
    let owner = principal("permission-page");
    let mut peer = StdioPeer::new(application.clone(), store.clone(), owner.clone());
    let fixture = create_pending_permission(&mut peer, &store, &engine, 1).await;
    let frame_id: Uuid =
        sqlx::query_scalar("SELECT frame_id FROM permission_requests WHERE id = $1")
            .bind(*fixture.request_id.as_uuid())
            .fetch_one(store.pool())
            .await
            .expect("permission frame");
    let descriptor_digest: String =
        sqlx::query_scalar("SELECT descriptor_digest FROM permission_requests WHERE id = $1")
            .bind(*fixture.request_id.as_uuid())
            .fetch_one(store.pool())
            .await
            .expect("permission descriptor");
    sqlx::query(
        "UPDATE permission_requests SET created_at = CURRENT_TIMESTAMP - INTERVAL '10 minutes' WHERE id = $1",
    )
    .bind(*fixture.request_id.as_uuid())
    .execute(store.pool())
    .await
    .expect("age root permission");
    sqlx::query(
        "WITH calls AS ( \
           INSERT INTO tool_calls (id, frame_id, provider_call_id, qualified_name, descriptor_digest, idempotency_key, arguments, state, created_at, updated_at) \
           SELECT gen_random_uuid(), $1, 'overflow-' || n, 'docs/search', $2, 'overflow-key-' || n, '{}'::jsonb, 'waiting_for_permission', CURRENT_TIMESTAMP - INTERVAL '9 minutes' + n * INTERVAL '1 millisecond', CURRENT_TIMESTAMP \
           FROM generate_series(1, 256) AS n \
           RETURNING provider_call_id, created_at \
         ) \
         INSERT INTO permission_requests (id, run_id, frame_id, provider_call_id, qualified_tool, descriptor_digest, input_digest, policy_revision, state, created_at) \
         SELECT gen_random_uuid(), $3, $1, provider_call_id, 'docs/search', $2, 'overflow-input', 0, 'pending', created_at FROM calls",
    )
    .bind(frame_id)
    .bind(&descriptor_digest)
    .bind(*fixture.run_id.as_uuid())
    .execute(store.pool())
    .await
    .expect("overflow permission rows");

    let mut outstanding = Vec::new();
    for _ in 0..32 {
        outstanding.push(
            tokio::time::timeout(Duration::from_secs(2), peer.next_message())
                .await
                .expect("permission window must fill"),
        );
    }
    assert!(
        tokio::time::timeout(Duration::from_millis(200), peer.next_message())
            .await
            .is_err(),
        "an unanswered client must have a bounded outstanding permission window"
    );

    let first_page = outstanding
        .iter()
        .map(|message| {
            message["params"]["toolCall"]["toolCallId"]
                .as_str()
                .unwrap()
                .to_owned()
        })
        .collect::<BTreeSet<_>>();
    let abandoned = outstanding[0]["params"]["toolCall"]["toolCallId"]
        .as_str()
        .unwrap()
        .to_owned();
    peer.close().await;

    let mut lock_tx = store.pool().begin().await.expect("permission row lock");
    let locked = sqlx::query(
        "SELECT id, provider_call_id FROM permission_requests \
         WHERE run_id = $1 AND state = 'pending' AND last_offered_at IS NULL \
         ORDER BY created_at, id LIMIT 1 FOR UPDATE",
    )
    .bind(*fixture.run_id.as_uuid())
    .fetch_one(&mut *lock_tx)
    .await
    .expect("oldest unoffered permission");
    let locked_id: Uuid = locked.get("id");
    let locked_provider_call_id: String = locked.get("provider_call_id");
    sqlx::query(
        "UPDATE permission_requests SET state = 'resolved', resolution = $1, \
         resolution_idempotency_key = $2, resolved_at = CURRENT_TIMESTAMP WHERE id = $3",
    )
    .bind(json!({"kind": "denied"}))
    .bind(format!("locked-resolution-{locked_id}"))
    .bind(locked_id)
    .execute(&mut *lock_tx)
    .await
    .expect("resolve permission while retaining its row lock");

    let producing = Arc::new(AtomicBool::new(true));
    let inserted = Arc::new(AtomicUsize::new(0));
    let (progress_tx, mut progress_rx) = tokio::sync::watch::channel(0_usize);
    let live_store = store.clone();
    let live_run = fixture.run_id.clone();
    let live_descriptor = descriptor_digest.clone();
    let live_producing = producing.clone();
    let live_inserted = inserted.clone();
    let live_inserter = tokio::spawn(async move {
        let producer = Uuid::now_v7().simple().to_string();
        while live_producing.load(Ordering::Acquire) {
            let n = live_inserted.fetch_add(1, Ordering::AcqRel) + 1;
            let provider_call_id = format!("live-{producer}-{n}");
            sqlx::query(
                "WITH call AS ( \
                   INSERT INTO tool_calls (id, frame_id, provider_call_id, qualified_name, descriptor_digest, idempotency_key, arguments, state) \
                   VALUES (gen_random_uuid(), $1, $2, 'docs/search', $3, $4, '{}'::jsonb, 'waiting_for_permission') \
                 ) \
                 INSERT INTO permission_requests (id, run_id, frame_id, provider_call_id, qualified_tool, descriptor_digest, input_digest, policy_revision, state) \
                 VALUES (gen_random_uuid(), $5, $1, $2, 'docs/search', $3, 'live-input', 0, 'pending')",
            )
            .bind(frame_id)
            .bind(&provider_call_id)
            .bind(&live_descriptor)
            .bind(format!("live-key-{producer}-{n}"))
            .bind(*live_run.as_uuid())
            .execute(live_store.pool())
            .await
            .expect("insert sustained permission");
            progress_tx.send_replace(n);
            tokio::task::yield_now().await;
        }
    });
    tokio::time::timeout(Duration::from_secs(2), async {
        while *progress_rx.borrow() < 32 {
            progress_rx.changed().await.expect("producer progress");
        }
    })
    .await
    .expect("sustained producer must start");

    let mut first = StdioPeer::new(application.clone(), store.clone(), owner.clone());
    let mut second = StdioPeer::new(application, store.clone(), owner);
    let (first_initialize, second_initialize) = tokio::join!(
        first.request(
            "initialize",
            json!({"protocolVersion": 1, "clientCapabilities": {}, "clientInfo": {"name": "fairness-first", "version": "1.0.0"}}),
        ),
        second.request(
            "initialize",
            json!({"protocolVersion": 1, "clientCapabilities": {}, "clientInfo": {"name": "fairness-second", "version": "1.0.0"}}),
        ),
    );
    success(first_initialize);
    success(second_initialize);
    let session = fixture.session["sessionId"].clone();
    let (first_load, second_load) = tokio::join!(
        first.request(
            "session/load",
            json!({"sessionId": session, "cwd": "/tmp/kiteframe-permission", "mcpServers": []}),
        ),
        second.request(
            "session/load",
            json!({"sessionId": session, "cwd": "/tmp/kiteframe-permission", "mcpServers": []}),
        ),
    );
    success(first_load);
    success(second_load);

    let (mut first_window, mut second_window) =
        tokio::time::timeout(Duration::from_secs(4), async {
            tokio::join!(
                async {
                    let mut window = Vec::with_capacity(32);
                    for _ in 0..32 {
                        window.push(first.next_message().await);
                    }
                    window
                },
                async {
                    let mut window = Vec::with_capacity(32);
                    for _ in 0..32 {
                        window.push(second.next_message().await);
                    }
                    window
                },
            )
        })
        .await
        .expect("both observers must claim around the locked row");
    assert_eq!(first_window.len(), 32);
    assert_eq!(second_window.len(), 32);
    assert!(
        first_window.iter().chain(&second_window).all(|message| {
            message["params"]["toolCall"]["toolCallId"] != locked_provider_call_id
        }),
        "the locked row must be skipped by both concurrent observers"
    );
    assert!(
        first_window.iter().chain(&second_window).any(|message| {
            !first_page.contains(
                message["params"]["toolCall"]["toolCallId"]
                    .as_str()
                    .unwrap(),
            )
        }),
        "concurrent observers must continue beyond the abandoned window"
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(200), first.next_message())
            .await
            .is_err(),
        "the first observer must retain at most 32 requests"
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(200), second.next_message())
            .await
            .is_err(),
        "the second observer must retain at most 32 requests"
    );

    lock_tx.commit().await.expect("commit locked resolution");
    let locked_state: String =
        sqlx::query_scalar("SELECT state FROM permission_requests WHERE id = $1")
            .bind(locked_id)
            .fetch_one(store.pool())
            .await
            .expect("resolved locked permission");
    assert_eq!(locked_state, "resolved");

    let mut found_tail = false;
    let mut retried_abandoned = false;
    let observe = |message: &Value| {
        let provider_call_id = message["params"]["toolCall"]["toolCallId"]
            .as_str()
            .expect("provider call id");
        (
            provider_call_id == "overflow-256",
            provider_call_id == abandoned,
        )
    };
    for message in first_window.iter().chain(&second_window) {
        let (tail, abandoned) = observe(message);
        found_tail |= tail;
        retried_abandoned |= abandoned;
    }
    tokio::time::timeout(Duration::from_secs(8), async {
        while !(found_tail && retried_abandoned) {
            let message = first_window.pop().expect("full first observer window");
            first
                .respond(
                    message["id"].clone(),
                    json!({"outcome": {"outcome": "cancelled"}}),
                )
                .await;
            let replacement = first.next_message().await;
            let (tail, abandoned) = observe(&replacement);
            found_tail |= tail;
            retried_abandoned |= abandoned;
            first_window.push(replacement);
            assert_eq!(first_window.len(), 32);

            let message = second_window.pop().expect("full second observer window");
            second
                .respond(
                    message["id"].clone(),
                    json!({"outcome": {"outcome": "cancelled"}}),
                )
                .await;
            let replacement = second.next_message().await;
            let (tail, abandoned) = observe(&replacement);
            found_tail |= tail;
            retried_abandoned |= abandoned;
            second_window.push(replacement);
            assert_eq!(second_window.len(), 32);
        }
    })
    .await
    .expect("old permissions must progress under sustained arrivals");
    assert!(found_tail, "the 257th pending permission must be offered");
    assert!(
        retried_abandoned,
        "an abandoned old permission must be retried during sustained inserts"
    );
    assert!(producing.load(Ordering::Acquire));
    let progress_at_targets = *progress_rx.borrow();
    tokio::time::timeout(Duration::from_secs(2), async {
        while *progress_rx.borrow() <= progress_at_targets {
            progress_rx.changed().await.expect("producer remains live");
        }
    })
    .await
    .expect("producer must insert after both historical targets are observed");
    let pending_tail: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM permission_requests WHERE run_id = $1 AND state = 'pending'",
    )
    .bind(*fixture.run_id.as_uuid())
    .fetch_one(store.pool())
    .await
    .expect("pending tail size");
    assert!(
        pending_tail > 64,
        "the producer must keep a nonempty tail beyond both observer windows"
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(200), first.next_message())
            .await
            .is_err(),
        "the first observer must remain bounded during rotation"
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(200), second.next_message())
            .await
            .is_err(),
        "the second observer must remain bounded during rotation"
    );

    producing.store(false, Ordering::Release);
    live_inserter.await.expect("sustained permission producer");
    assert!(inserted.load(Ordering::Acquire) > progress_at_targets);
    first.close().await;
    second.close().await;
}

#[cfg(feature = "acp-v2")]
#[tokio::test]
async fn closing_a_session_cancels_its_outstanding_sdk_requests() {
    let scripted = VecDeque::from([vec![json!({
        "type": "function_call",
        "call_id": "permission-session-close",
        "name": "docs/search",
        "arguments": {}
    })]]);
    let (application, store, engine) =
        application_with_model(Arc::new(ScriptedModel(Mutex::new(scripted)))).await;
    let mut peer = StdioPeer::with_v2(
        application,
        store.clone(),
        principal("permission-session-close"),
        true,
    );
    let PendingPermissionFixture { session, .. } =
        create_pending_permission(&mut peer, &store, &engine, 2).await;
    let permission = tokio::time::timeout(Duration::from_secs(2), peer.next_message())
        .await
        .expect("session permission request");

    success(
        peer.request("session/close", json!({"sessionId": session["sessionId"]}))
            .await,
    );
    let cancellation = tokio::time::timeout(Duration::from_secs(2), peer.next_message())
        .await
        .expect("closing a session must cancel its permission request");
    assert_eq!(cancellation["method"], "$/cancel_request");
    assert_eq!(cancellation["params"]["requestId"], permission["id"]);

    peer.close().await;
}

#[tokio::test]
async fn permission_replays_after_errors_cancellation_and_reconnect() {
    let scripted = VecDeque::from([vec![json!({
        "type": "function_call",
        "call_id": "permission-reconnect",
        "name": "docs/search",
        "arguments": {}
    })]]);
    let (application, store, engine) =
        application_with_model(Arc::new(ScriptedModel(Mutex::new(scripted)))).await;
    let owner = principal("permission-reconnect");
    let mut first = StdioPeer::new(application.clone(), store.clone(), owner.clone());
    let PendingPermissionFixture {
        session,
        session_id,
        run_id,
        request_id,
    } = create_pending_permission(&mut first, &store, &engine, 1).await;

    let first_request = tokio::time::timeout(Duration::from_secs(2), first.next_message())
        .await
        .expect("initial permission request");
    first.respond_error(first_request["id"].clone()).await;

    // The in-flight entry is removed and the retry offered before a response
    // is dispatched, but an error response (and, below, a `cancelled` outcome)
    // never dispatches anything, so the request is still pending once the
    // retry arrives.
    let second_request = tokio::time::timeout(Duration::from_secs(2), first.next_message())
        .await
        .expect("permission retry after error response");
    assert_ne!(second_request["id"], first_request["id"]);
    assert!(
        !store
            .pending_permission(session_id.clone(), run_id.clone(), request_id.clone())
            .await
            .expect("error response leaves permission pending")
            .resolved
    );
    first
        .respond(
            second_request["id"].clone(),
            json!({"outcome": {"outcome": "cancelled"}}),
        )
        .await;

    let disconnected_request = tokio::time::timeout(Duration::from_secs(2), first.next_message())
        .await
        .expect("permission retry after cancelled outcome");
    assert!(
        !store
            .pending_permission(session_id.clone(), run_id.clone(), request_id.clone())
            .await
            .expect("cancelled outcome leaves permission pending")
            .resolved
    );
    first.close().await;

    let mut resumed = StdioPeer::new(application, store.clone(), owner);
    success(
        resumed
            .request(
                "initialize",
                json!({
                    "protocolVersion": 1,
                    "clientCapabilities": {},
                    "clientInfo": {"name": "permission-resume", "version": "1.0.0"}
                }),
            )
            .await,
    );
    success(
        resumed
            .request(
                "session/load",
                json!({
                    "sessionId": session["sessionId"],
                    "cwd": "/tmp/kiteframe-permission",
                    "mcpServers": []
                }),
            )
            .await,
    );
    let replayed = tokio::time::timeout(Duration::from_secs(2), resumed.next_message())
        .await
        .expect("unresolved permission must replay after reconnect");
    assert_eq!(replayed["method"], "session/request_permission");
    assert_ne!(replayed["id"], disconnected_request["id"]);
    resumed
        .respond(
            replayed["id"].clone(),
            json!({"outcome": {"outcome": "selected", "optionId": "deny-once"}}),
        )
        .await;

    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if store
                .pending_permission(session_id.clone(), run_id.clone(), request_id.clone())
                .await
                .expect("replayed permission")
                .resolved
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("replayed permission response must resolve");
    assert_eq!(
        store
            .events_after(session_id, run_id, 0, 64)
            .await
            .expect("reconnect events")
            .into_iter()
            .filter(|event| event.kind == "permission.resolved")
            .count(),
        1
    );
    resumed.close().await;
}

async fn exercise<P: RpcPeer + Send>(peer: &mut P, store: &PostgresStore) -> Value {
    let initialized = success(
        peer.request(
            "initialize",
            json!({
                "protocolVersion": 1,
                "clientCapabilities": {},
                "clientInfo": {"name": "transport-test", "version": "1.0.0"}
            }),
        )
        .await,
    );
    let session = success(
        peer.request(
            "session/new",
            json!({"cwd": "/tmp/kiteframe-transport", "mcpServers": []}),
        )
        .await,
    );
    let session_id = SessionId::new(
        Uuid::parse_str(session["sessionId"].as_str().expect("session id")).unwrap(),
    );
    store
        .append_catalog_epoch(
            &ToolCatalogSnapshot::new(session_id.clone(), Uuid::now_v7(), [])
                .expect("empty catalog"),
        )
        .await
        .expect("append empty catalog");

    let source = "workflow transport() -> string { start t() } task t() -> string { prompt \"\"\"transport sentinel content\"\"\" tools [] on ok(answer: string) { done answer } }";
    let published = success(
        peer.request("_kiteframe/workflow/publish", json!({"source": source}))
            .await,
    );
    let started = success(
        peer.request(
            "_kiteframe/run/start",
            json!({
                "sessionId": session["sessionId"],
                "workflowName": "transport",
                "version": published["version"],
                "input": {},
                "idempotencyKey": "transport-start"
            }),
        )
        .await,
    );
    let current = success(
        peer.request("_kiteframe/run/get", json!({"runId": started["id"]}))
            .await,
    );
    let events = success(
        peer.request(
            "_kiteframe/run/event",
            json!({"runId": started["id"], "after": 0, "limit": 64}),
        )
        .await,
    );

    json!({
        "protocolVersion": initialized["protocolVersion"],
        "published": {
            "name": published["name"],
            "version": published["version"],
            "definitionHash": published["definitionHash"],
        },
        "started": {
            "workflowName": started["workflowName"],
            "version": started["version"],
            "state": started["state"],
            "revision": started["revision"],
        },
        "current": {
            "workflowName": current["workflowName"],
            "version": current["version"],
            "state": current["state"],
            "revision": current["revision"],
        },
        "events": events["events"].as_array().expect("events").iter().map(|event| {
            json!({"sequence": event["sequence"], "kind": event["kind"]})
        }).collect::<Vec<_>>(),
    })
}

async fn exercise_task_api<P: RpcPeer + Send>(
    peer: &mut P,
    protocol_version: u16,
    expected_principal: &PrincipalId,
) -> Value {
    let initialize = if protocol_version == 1 {
        json!({
            "protocolVersion": 1,
            "clientCapabilities": {},
            "clientInfo": {"name": "task-api", "version": "1.0.0"}
        })
    } else {
        json!({
            "protocolVersion": 2,
            "capabilities": {},
            "info": {"name": "task-api", "version": "1.0.0"}
        })
    };
    success(peer.request("initialize", initialize).await);
    let new_session = if protocol_version == 1 {
        json!({"cwd": "/tmp/kiteframe-task-api", "mcpServers": []})
    } else {
        json!({"cwd": "/tmp/kiteframe-task-api"})
    };
    let session = success(peer.request("session/new", new_session).await);
    let missing_workflow = peer
        .request(
            "_kiteframe/run/start",
            json!({
                "sessionId": session["sessionId"],
                "workflowName": format!("missingworkflow_{}", Uuid::now_v7().simple()),
                "version": 1,
                "input": {},
                "idempotencyKey": format!("missing-workflow-{}", Uuid::now_v7()),
            }),
        )
        .await;
    assert_eq!(missing_workflow["error"]["code"], -32000);
    assert!(
        missing_workflow["error"].get("data").is_none(),
        "legacy run-start errors must not gain task codes: {missing_workflow}"
    );

    let agent_name = format!("taskagent_{}", Uuid::now_v7().simple());
    let source = format!(
        r#"agent {agent_name}() -> string {{
  entry inspect()
  events ["transport.task.changed.v1"]
  limits {{ steps: 5 active_execution_seconds: 10 elapsed_seconds: 20 }}
  task inspect() -> string {{
    model coding
    prompt """Inspect the task goal."""
    tools []
    on finished(summary: string) {{ done summary }}
  }}
}}"#
    );
    let published = success(
        peer.request("_kiteframe/definition/publish", json!({"source": source}))
            .await,
    );
    let mut payload: Value =
        serde_json::from_str(include_str!("fixtures/task/babysit_pr.submit.json")).unwrap();
    payload["sessionId"] = session["sessionId"].clone();
    payload["agent"] = json!({"name": agent_name, "version": published["version"]});

    let mut spoofed = payload.clone();
    spoofed["principal"] = json!("spoofed-user");
    let spoofed = peer.request("_kiteframe/task/submit", spoofed).await;
    assert_eq!(spoofed["error"]["code"], -32602);

    let first = success(
        peer.request("_kiteframe/task/submit", payload.clone())
            .await,
    );
    let replay = success(
        peer.request("_kiteframe/task/submit", payload.clone())
            .await,
    );
    assert_eq!(first["id"], replay["id"]);
    assert_eq!(first["principal"], expected_principal.as_str());
    assert_eq!(first["sessionId"], session["sessionId"]);
    assert_eq!(first["agent"]["kind"], "agent");
    assert_eq!(first["agent"]["name"], payload["agent"]["name"]);
    assert_eq!(first["target"], payload["target"]);
    assert_eq!(first["preferences"], payload["preferences"]);
    assert_eq!(first["goal"], payload["goal"]);
    assert_eq!(first["revision"], 0);
    assert!(first.get("idempotencyKey").is_none());
    assert!(first.get("state").is_none());

    let fetched = success(
        peer.request(
            "_kiteframe/task/get",
            json!({"sessionId": session["sessionId"], "taskId": first["id"]}),
        )
        .await,
    );
    assert_eq!(fetched, first);

    let mismatch = peer
        .request(
            "_kiteframe/task/get",
            json!({"sessionId": Uuid::now_v7(), "taskId": first["id"]}),
        )
        .await;
    assert_eq!(mismatch["error"]["code"], -32000);
    assert_eq!(mismatch["error"]["message"], "application request failed");
    assert!(mismatch["error"].get("data").is_none());

    let missing = peer
        .request(
            "_kiteframe/task/get",
            json!({"sessionId": session["sessionId"], "taskId": Uuid::now_v7()}),
        )
        .await;
    assert_eq!(missing["error"]["code"], -32000);
    assert_eq!(
        missing["error"]["data"]["kiteframe_code"],
        "user_task_not_found"
    );

    let mut unknown_nested = payload.clone();
    unknown_nested["goal"]["unknown"] = json!(true);
    let unknown_nested = peer.request("_kiteframe/task/submit", unknown_nested).await;
    assert_eq!(unknown_nested["error"]["code"], -32602);

    let mut invalid_goal = payload.clone();
    invalid_goal["goal"]["objective"] = json!(" ");
    let invalid_goal = peer.request("_kiteframe/task/submit", invalid_goal).await;
    assert_eq!(invalid_goal["error"]["code"], -32602);
    assert_eq!(invalid_goal["error"]["message"], "Invalid params");
    for secret in [
        "Address actionable review feedback",
        "acme/payments",
        "Never merge the pull request",
        "submit-babysit-pr-142",
    ] {
        assert!(!invalid_goal.to_string().contains(secret));
    }

    let mut invalid_idempotency_key = payload.clone();
    invalid_idempotency_key["idempotencyKey"] = json!(" \t\n ");
    let invalid_idempotency_key = peer
        .request("_kiteframe/task/submit", invalid_idempotency_key)
        .await;
    assert_eq!(invalid_idempotency_key["error"]["code"], -32602);
    assert_eq!(
        invalid_idempotency_key["error"]["message"],
        "Invalid params"
    );
    assert!(invalid_idempotency_key["error"].get("data").is_none());

    let missing_agent_name = format!("missingagent_{}", Uuid::now_v7().simple());
    let mut missing_definition = payload.clone();
    missing_definition["agent"] = json!({"name": missing_agent_name, "version": 1});
    missing_definition["idempotencyKey"] = json!(format!("missing-definition-{}", Uuid::now_v7()));
    let missing_definition = peer
        .request("_kiteframe/task/submit", missing_definition)
        .await;
    assert_eq!(
        missing_definition["error"]["data"]["kiteframe_code"],
        "definition_not_found"
    );

    let workflow_name = format!("taskworkflow_{}", Uuid::now_v7().simple());
    let workflow_source = format!(
        "workflow {workflow_name}() -> string {{ start t() }} task t() -> string {{ prompt \"\"\"x\"\"\" tools [] on ok(answer: string) {{ done answer }} }}"
    );
    let workflow = success(
        peer.request(
            "_kiteframe/definition/publish",
            json!({"source": workflow_source}),
        )
        .await,
    );
    let mut wrong_kind = payload.clone();
    wrong_kind["agent"] = json!({"name": workflow_name, "version": workflow["version"]});
    wrong_kind["idempotencyKey"] = json!(format!("wrong-kind-{}", Uuid::now_v7()));
    let wrong_kind = peer.request("_kiteframe/task/submit", wrong_kind).await;
    assert_eq!(
        wrong_kind["error"]["data"]["kiteframe_code"],
        "agent_definition_required"
    );

    let mut conflict = payload;
    conflict["target"]["number"] = json!(143);
    let conflict = peer.request("_kiteframe/task/submit", conflict).await;
    assert_eq!(conflict["error"]["code"], -32000);
    assert_eq!(
        conflict["error"]["data"]["kiteframe_code"],
        "idempotency_conflict"
    );

    json!({
        "taskId": first["id"],
        "sessionId": session["sessionId"],
        "contract": {
            "agent": {
                "kind": first["agent"]["kind"],
                "version": first["agent"]["version"],
            },
            "target": first["target"],
            "preferences": first["preferences"],
            "goal": first["goal"],
            "revision": first["revision"],
        },
    })
}

async fn exercise_agent_publication_boundary<P: RpcPeer + Send>(
    peer: &mut P,
    protocol_version: u16,
) -> Value {
    let initialize = if protocol_version == 1 {
        json!({
            "protocolVersion": 1,
            "clientCapabilities": {},
            "clientInfo": {"name": "agent-boundary", "version": "1.0.0"}
        })
    } else {
        json!({
            "protocolVersion": 2,
            "capabilities": {},
            "info": {"name": "agent-boundary", "version": "1.0.0"}
        })
    };
    success(peer.request("initialize", initialize).await);
    let new_session = if protocol_version == 1 {
        json!({"cwd": "/tmp/kiteframe-agent-boundary", "mcpServers": []})
    } else {
        json!({"cwd": "/tmp/kiteframe-agent-boundary"})
    };
    let session = success(peer.request("session/new", new_session).await);
    let name = format!("transportagent_{}", Uuid::now_v7().simple());
    let sentinel = "transport-agent-source-must-not-leak";
    let source = format!(
        r#"agent {name}() -> string {{
  entry inspect()
  events ["transport.agent.changed.v1"]
  limits {{ steps: 5 active_execution_seconds: 10 elapsed_seconds: 20 }}
  task inspect() -> string {{
    model reasoning
    prompt """{sentinel}"""
    tools []
    on finished(summary: string) {{ done summary }}
  }}
}}"#
    );
    let published = success(
        peer.request("_kiteframe/definition/publish", json!({"source": source}))
            .await,
    );
    assert_eq!(published["kind"], "agent");

    let mismatch = peer
        .request("_kiteframe/workflow/publish", json!({"source": source}))
        .await;
    let runtime = peer
        .request(
            "_kiteframe/run/start",
            json!({
                "sessionId": session["sessionId"],
                "workflowName": name,
                "version": published["version"],
                "input": {},
                "idempotencyKey": format!("agent-boundary-{}", Uuid::now_v7())
            }),
        )
        .await;

    for (response, code) in [
        (&mismatch, "definition_kind_mismatch"),
        (&runtime, "agent_runtime_unavailable"),
    ] {
        assert_eq!(response["error"]["code"], -32000);
        assert_eq!(response["error"]["message"], "application request failed");
        assert_eq!(response["error"]["data"], json!({"kiteframe_code": code}));
        assert!(!response.to_string().contains(sentinel));
    }

    json!({
        "kind": published["kind"],
        "mismatch": mismatch["error"],
        "runtime": runtime["error"],
    })
}

async fn exercise_agent_lifecycle<P: RpcPeer + Send>(
    peer: &mut P,
    store: &PostgresStore,
    protocol_version: u16,
    expected_principal: &PrincipalId,
    agent_name: &str,
) -> Value {
    let initialize = if protocol_version == 1 {
        json!({
            "protocolVersion": 1,
            "clientCapabilities": {},
            "clientInfo": {"name": "agent-lifecycle", "version": "1.0.0"}
        })
    } else {
        json!({
            "protocolVersion": 2,
            "capabilities": {},
            "info": {"name": "agent-lifecycle", "version": "1.0.0"}
        })
    };
    success(peer.request("initialize", initialize).await);
    let new_session = if protocol_version == 1 {
        json!({"cwd": "/tmp/kiteframe-agent-lifecycle", "mcpServers": []})
    } else {
        json!({"cwd": "/tmp/kiteframe-agent-lifecycle"})
    };
    let session = success(peer.request("session/new", new_session).await);
    let source = format!(
        r#"agent {agent_name}(repository: string, pull_request: integer) -> string {{
  entry inspect(repository = repository, pull_request = pull_request)
  limits {{ steps: 5 active_execution_seconds: 10 elapsed_seconds: 20 }}
  task inspect(repository: string, pull_request: integer) -> string {{
    model reasoning
    prompt """Inspect one bounded pull request."""
    tools []
    on finished(summary: string) {{ done summary }}
  }}
}}"#
    );
    let published = success(
        peer.request("_kiteframe/definition/publish", json!({"source": source}))
            .await,
    );
    let mut submission: Value =
        serde_json::from_str(include_str!("fixtures/task/babysit_pr.submit.json")).unwrap();
    submission["sessionId"] = session["sessionId"].clone();
    submission["agent"] = json!({"name": agent_name, "version": published["version"]});
    submission["goal"] = json!({
        "version": 1,
        "objective": "Inspect the pull request safely.",
        "success": [{
            "id": "inspection_complete",
            "statement": "The bounded inspection succeeded.",
            "evidence": "harness.invocation_result"
        }],
        "constraints": ["Do not mutate repository state."],
        "blockedWhen": ["Required context is unavailable."]
    });
    submission["idempotencyKey"] = json!(format!("submit-{agent_name}"));
    let accepted = success(peer.request("_kiteframe/task/submit", submission).await);
    assert_eq!(accepted["principal"], expected_principal.as_str());

    let start_payload = json!({
        "sessionId": session["sessionId"],
        "taskId": accepted["id"],
        "expectedTaskRevision": 0,
        "expectedGoalRevision": 0,
        "idempotencyKey": "start-agent-lifecycle"
    });
    let started = success(
        peer.request("_kiteframe/agent/start", start_payload.clone())
            .await,
    );
    let replay = success(
        peer.request("_kiteframe/agent/start", start_payload.clone())
            .await,
    );
    assert_eq!(started, replay);
    let task_id = Uuid::parse_str(accepted["id"].as_str().unwrap()).unwrap();
    let snapshots: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM agent_runtime_snapshots WHERE task_id = $1")
            .bind(task_id)
            .fetch_one(store.pool())
            .await
            .unwrap();
    assert_eq!(snapshots, 1);

    let fetched = success(
        peer.request(
            "_kiteframe/agent/get",
            json!({"sessionId": session["sessionId"], "taskId": accepted["id"]}),
        )
        .await,
    );
    assert_eq!(fetched, started);

    let stale = peer
        .request(
            "_kiteframe/task/pause",
            json!({
                "sessionId": session["sessionId"], "taskId": accepted["id"],
                "expectedTaskRevision": 0, "expectedGoalRevision": 0,
                "reason": "User paused work.", "idempotencyKey": "stale-pause"
            }),
        )
        .await;
    assert_eq!(
        stale["error"]["data"]["kiteframe_code"],
        "revision_conflict"
    );
    let stale_goal = peer
        .request(
            "_kiteframe/task/pause",
            json!({
                "sessionId": session["sessionId"], "taskId": accepted["id"],
                "expectedTaskRevision": 1, "expectedGoalRevision": 99,
                "reason": "User paused work.", "idempotencyKey": "stale-goal-pause"
            }),
        )
        .await;
    assert_eq!(
        stale_goal["error"]["data"]["kiteframe_code"],
        "revision_conflict"
    );

    let pause_payload = json!({
        "sessionId": session["sessionId"], "taskId": accepted["id"],
        "expectedTaskRevision": 1, "expectedGoalRevision": 0,
        "reason": "User paused work.", "idempotencyKey": "pause-agent-lifecycle"
    });
    let paused = success(
        peer.request("_kiteframe/task/pause", pause_payload.clone())
            .await,
    );
    let pause_replay = success(peer.request("_kiteframe/task/pause", pause_payload).await);
    assert_eq!(paused, pause_replay);
    let resumed = success(
        peer.request(
            "_kiteframe/task/resume",
            json!({
                "sessionId": session["sessionId"], "taskId": accepted["id"],
                "expectedTaskRevision": 2, "expectedGoalRevision": 1,
                "idempotencyKey": "resume-agent-lifecycle"
            }),
        )
        .await,
    );
    let cancelled = success(
        peer.request(
            "_kiteframe/task/cancel",
            json!({
                "sessionId": session["sessionId"], "taskId": accepted["id"],
                "expectedTaskRevision": 3, "expectedGoalRevision": 2,
                "reason": "No longer needed.", "idempotencyKey": "cancel-agent-lifecycle"
            }),
        )
        .await,
    );
    assert_eq!(resumed["goal"]["phase"], "active");
    assert_eq!(cancelled["lifecycle"], "cancelled");
    assert_eq!(cancelled["goal"]["phase"], "active");

    let events_payload = json!({
        "sessionId": session["sessionId"], "taskId": accepted["id"],
        "after": 0, "limit": 1000
    });
    let events = success(
        peer.request("_kiteframe/task/events", events_payload.clone())
            .await,
    );
    let events_replay = success(peer.request("_kiteframe/task/events", events_payload).await);
    assert_eq!(events, events_replay);
    let kinds = events["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|event| event["kind"].clone())
        .collect::<Vec<_>>();
    assert!(kinds.contains(&json!("agent.started")));
    assert!(kinds.contains(&json!("task.paused")));
    assert!(kinds.contains(&json!("task.resumed")));
    assert!(kinds.contains(&json!("task.cancelled")));

    let mut changed_start_payload = start_payload;
    changed_start_payload["expectedTaskRevision"] = json!(99);
    let changed_replay = peer
        .request("_kiteframe/agent/start", changed_start_payload)
        .await;
    let invalid_cursor = peer
        .request(
            "_kiteframe/task/events",
            json!({
                "sessionId": session["sessionId"], "taskId": accepted["id"],
                "after": -1, "limit": 1
            }),
        )
        .await;
    let zero_limit = peer
        .request(
            "_kiteframe/task/events",
            json!({
                "sessionId": session["sessionId"], "taskId": accepted["id"],
                "after": 0, "limit": 0
            }),
        )
        .await;
    let over_limit = peer
        .request(
            "_kiteframe/task/events",
            json!({
                "sessionId": session["sessionId"], "taskId": accepted["id"],
                "after": 0, "limit": 1001
            }),
        )
        .await;
    let unknown = peer
        .request(
            "_kiteframe/agent/get",
            json!({
                "sessionId": session["sessionId"], "taskId": accepted["id"],
                "unknown": true
            }),
        )
        .await;
    for response in [&invalid_cursor, &zero_limit, &over_limit, &unknown] {
        assert_eq!(response["error"]["code"], -32602);
        assert_eq!(response["error"]["message"], "Invalid params");
    }
    assert_eq!(changed_replay["error"]["code"], -32000);
    assert_eq!(
        changed_replay["error"]["message"],
        "application request failed"
    );
    let missing = peer
        .request(
            "_kiteframe/agent/get",
            json!({"sessionId": session["sessionId"], "taskId": Uuid::now_v7()}),
        )
        .await;
    assert_eq!(missing["error"]["code"], -32000);
    assert_eq!(missing["error"]["message"], "application request failed");

    let session_id =
        SessionId::new(Uuid::parse_str(session["sessionId"].as_str().unwrap()).unwrap());
    store
        .close_session_and_cancel_work(session_id, expected_principal)
        .await
        .unwrap();
    let closed = peer
        .request(
            "_kiteframe/agent/get",
            json!({"sessionId": session["sessionId"], "taskId": accepted["id"]}),
        )
        .await;
    assert_eq!(closed["error"]["code"], -32000);
    assert_eq!(closed["error"]["message"], "application request failed");

    let mut result = json!({
        "published": published,
        "accepted": accepted,
        "started": started,
        "startReplay": replay,
        "fetched": fetched,
        "stale": stale["error"],
        "staleGoal": stale_goal["error"],
        "paused": paused,
        "pauseReplay": pause_replay,
        "resumed": resumed,
        "cancelled": cancelled,
        "events": events,
        "eventsReplay": events_replay,
        "changedReplay": changed_replay["error"],
        "invalidCursor": invalid_cursor["error"],
        "zeroLimit": zero_limit["error"],
        "overLimit": over_limit["error"],
        "unknown": unknown["error"],
        "missing": missing["error"],
        "closed": closed["error"],
    });
    normalize_adapter_nondeterminism(&mut result, None);
    result
}

fn normalize_adapter_nondeterminism(value: &mut Value, key: Option<&str>) {
    if key == Some("createdAt") {
        *value = json!("<created-at>");
        return;
    }
    match value {
        Value::Object(object) => {
            for (key, value) in object {
                normalize_adapter_nondeterminism(value, Some(key));
            }
        }
        Value::Array(values) => {
            for value in values {
                normalize_adapter_nondeterminism(value, None);
            }
        }
        Value::String(candidate) if Uuid::parse_str(candidate).is_ok() => {
            *candidate = "<uuid>".to_owned();
        }
        _ => {}
    }
}

#[tokio::test]
async fn private_agent_lifecycle_matches_across_acp_v1_v2_ndjson_and_websocket() {
    let (application, store) = application().await;
    let lifecycle_principal = principal("lifecycle-owner");
    let authenticator = Arc::new(
        BearerAuthenticator::new([(
            Secret::new("lifecycle-websocket-secret"),
            lifecycle_principal.clone(),
        )])
        .unwrap(),
    );
    let remote = RemoteService::with_v2(
        application.clone(),
        authenticator,
        store.clone(),
        ready_model(),
        true,
    );
    remote.mark_ready();
    let server = TestServer::start(&remote).await;
    let agent_name = format!("lifecycle_agent_{}", Uuid::now_v7().simple());

    let mut v1 = StdioPeer::new(
        application.clone(),
        store.clone(),
        lifecycle_principal.clone(),
    );
    let v1_result =
        exercise_agent_lifecycle(&mut v1, &store, 1, &lifecycle_principal, &agent_name).await;
    v1.close().await;

    let mut v2 = StdioPeer::with_v2(
        application.clone(),
        store.clone(),
        lifecycle_principal.clone(),
        true,
    );
    let v2_result =
        exercise_agent_lifecycle(&mut v2, &store, 2, &lifecycle_principal, &agent_name).await;
    v2.close().await;

    let mut ndjson = NdjsonPeer::new(application.clone(), lifecycle_principal.clone());
    let ndjson_result =
        exercise_agent_lifecycle(&mut ndjson, &store, 1, &lifecycle_principal, &agent_name).await;
    ndjson.close().await;

    let mut websocket = WebSocketPeer::connect(server.address, "lifecycle-websocket-secret").await;
    let websocket_result =
        exercise_agent_lifecycle(&mut websocket, &store, 1, &lifecycle_principal, &agent_name)
            .await;
    websocket.close().await;

    assert_eq!(v2_result, v1_result);
    assert_eq!(ndjson_result, v1_result);
    assert_eq!(websocket_result, v1_result);

    remote.begin_shutdown();
    server.stop().await;
}

async fn initialize_agent_peer<P: RpcPeer + Send>(peer: &mut P, protocol_version: u16) {
    let initialize = if protocol_version == 1 {
        json!({
            "protocolVersion": 1,
            "clientCapabilities": {},
            "clientInfo": {"name": "agent-isolation", "version": "1.0.0"}
        })
    } else {
        json!({
            "protocolVersion": 2,
            "capabilities": {},
            "info": {"name": "agent-isolation", "version": "1.0.0"}
        })
    };
    success(peer.request("initialize", initialize).await);
}

async fn new_agent_session<P: RpcPeer + Send>(peer: &mut P, protocol_version: u16) -> Value {
    let params = if protocol_version == 1 {
        json!({"cwd": "/tmp/kiteframe-agent-isolation", "mcpServers": []})
    } else {
        json!({"cwd": "/tmp/kiteframe-agent-isolation"})
    };
    success(peer.request("session/new", params).await)
}

async fn exercise_agent_connection_isolation<Owner, Foreign, SamePrincipal>(
    owner: &mut Owner,
    foreign: &mut Foreign,
    same_principal: &mut SamePrincipal,
    protocol_version: u16,
    agent_name: &str,
    expected_principal: &PrincipalId,
) -> Value
where
    Owner: RpcPeer + Send,
    Foreign: RpcPeer + Send,
    SamePrincipal: RpcPeer + Send,
{
    initialize_agent_peer(owner, protocol_version).await;
    initialize_agent_peer(foreign, protocol_version).await;
    initialize_agent_peer(same_principal, protocol_version).await;
    let owner_session = new_agent_session(owner, protocol_version).await;
    let foreign_session = new_agent_session(foreign, protocol_version).await;
    let _same_principal_session = new_agent_session(same_principal, protocol_version).await;

    let source = format!(
        r#"agent {agent_name}(repository: string, pull_request: integer) -> string {{
  entry inspect(repository = repository, pull_request = pull_request)
  limits {{ steps: 2 active_execution_seconds: 10 elapsed_seconds: 20 }}
  task inspect(repository: string, pull_request: integer) -> string {{
    model reasoning
    prompt """Inspect one bounded pull request."""
    tools []
    on finished(summary: string) {{ done summary }}
  }}
}}"#
    );
    let published = success(
        owner
            .request("_kiteframe/definition/publish", json!({"source": source}))
            .await,
    );
    let mut submission: Value =
        serde_json::from_str(include_str!("fixtures/task/babysit_pr.submit.json")).unwrap();
    submission["sessionId"] = owner_session["sessionId"].clone();
    submission["agent"] = json!({"name": agent_name, "version": published["version"]});
    submission["idempotencyKey"] = json!(format!("isolation-{agent_name}"));
    let accepted = success(owner.request("_kiteframe/task/submit", submission).await);
    assert_eq!(accepted["principal"], expected_principal.as_str());

    let owner_request = json!({
        "sessionId": owner_session["sessionId"],
        "taskId": accepted["id"]
    });
    let foreign_rejection = foreign
        .request(
            "_kiteframe/agent/get",
            json!({
                "sessionId": foreign_session["sessionId"],
                "taskId": accepted["id"]
            }),
        )
        .await;
    let same_principal_other_session_rejection = same_principal
        .request("_kiteframe/agent/get", owner_request)
        .await;
    let expected = json!({"code": -32000, "message": "application request failed"});
    assert_eq!(foreign_rejection["error"], expected);
    assert_eq!(same_principal_other_session_rejection["error"], expected);

    let mut result = json!({
        "published": published,
        "accepted": accepted,
        "foreignPrincipal": foreign_rejection["error"],
        "samePrincipalOtherSession": same_principal_other_session_rejection["error"],
    });
    normalize_adapter_nondeterminism(&mut result, None);
    result
}

#[tokio::test]
async fn agent_connection_and_session_isolation_matches_across_all_adapters() {
    let (application, store) = application().await;
    let owner_principal = principal("isolation-owner");
    let foreign_principal = principal("isolation-foreign");
    let authenticator = Arc::new(
        BearerAuthenticator::new([
            (
                Secret::new("isolation-owner-secret"),
                owner_principal.clone(),
            ),
            (
                Secret::new("isolation-owner-second-secret"),
                owner_principal.clone(),
            ),
            (
                Secret::new("isolation-foreign-secret"),
                foreign_principal.clone(),
            ),
        ])
        .expect("bearer bindings"),
    );
    let remote = RemoteService::with_v2(
        application.clone(),
        authenticator,
        store.clone(),
        ready_model(),
        true,
    );
    remote.mark_ready();
    let server = TestServer::start(&remote).await;
    let agent_name = format!("isolation_agent_{}", Uuid::now_v7().simple());

    let mut v1_owner = StdioPeer::new(application.clone(), store.clone(), owner_principal.clone());
    let mut v1_foreign = StdioPeer::new(
        application.clone(),
        store.clone(),
        foreign_principal.clone(),
    );
    let mut v1_same = StdioPeer::new(application.clone(), store.clone(), owner_principal.clone());
    let v1 = exercise_agent_connection_isolation(
        &mut v1_owner,
        &mut v1_foreign,
        &mut v1_same,
        1,
        &agent_name,
        &owner_principal,
    )
    .await;
    v1_owner.close().await;
    v1_foreign.close().await;
    v1_same.close().await;

    let mut v2_owner = StdioPeer::with_v2(
        application.clone(),
        store.clone(),
        owner_principal.clone(),
        true,
    );
    let mut v2_foreign = StdioPeer::with_v2(
        application.clone(),
        store.clone(),
        foreign_principal.clone(),
        true,
    );
    let mut v2_same = StdioPeer::with_v2(
        application.clone(),
        store.clone(),
        owner_principal.clone(),
        true,
    );
    let v2 = exercise_agent_connection_isolation(
        &mut v2_owner,
        &mut v2_foreign,
        &mut v2_same,
        2,
        &agent_name,
        &owner_principal,
    )
    .await;
    v2_owner.close().await;
    v2_foreign.close().await;
    v2_same.close().await;

    let mut ndjson_owner = NdjsonPeer::new(application.clone(), owner_principal.clone());
    let mut ndjson_foreign = NdjsonPeer::new(application.clone(), foreign_principal);
    let mut ndjson_same = NdjsonPeer::new(application, owner_principal.clone());
    let ndjson = exercise_agent_connection_isolation(
        &mut ndjson_owner,
        &mut ndjson_foreign,
        &mut ndjson_same,
        1,
        &agent_name,
        &owner_principal,
    )
    .await;
    ndjson_owner.close().await;
    ndjson_foreign.close().await;
    ndjson_same.close().await;

    let mut websocket_owner =
        WebSocketPeer::connect(server.address, "isolation-owner-secret").await;
    let mut websocket_foreign =
        WebSocketPeer::connect(server.address, "isolation-foreign-secret").await;
    let mut websocket_same =
        WebSocketPeer::connect(server.address, "isolation-owner-second-secret").await;
    let websocket = exercise_agent_connection_isolation(
        &mut websocket_owner,
        &mut websocket_foreign,
        &mut websocket_same,
        1,
        &agent_name,
        &owner_principal,
    )
    .await;
    websocket_owner.close().await;
    websocket_foreign.close().await;
    websocket_same.close().await;

    assert_eq!(v2, v1);
    assert_eq!(ndjson, v1);
    assert_eq!(websocket, v1);

    remote.begin_shutdown();
    server.stop().await;
}

async fn exercise_legacy_and_agent_error_boundary<P: RpcPeer + Send>(peer: &mut P, ndjson: bool) {
    success(
        peer.request(
            "initialize",
            json!({
                "protocolVersion": 1,
                "clientCapabilities": {},
                "clientInfo": {"name": "legacy-error-boundary", "version": "1.0.0"}
            }),
        )
        .await,
    );

    let mcp_unavailable = peer
        .request(
            "session/new",
            json!({
                "cwd": "/tmp/kiteframe-legacy-errors",
                "mcpServers": [{
                    "type": "http",
                    "name": "docs",
                    "url": "http://127.0.0.1:3010/mcp",
                    "headers": []
                }]
            }),
        )
        .await;
    let expected_mcp = if ndjson {
        json!({
            "code": -32000,
            "message": "MCP attachment is not enabled for this harness"
        })
    } else {
        json!({"code": -32602, "message": "Invalid params"})
    };
    assert_eq!(
        mcp_unavailable,
        json!({"jsonrpc": "2.0", "id": 2, "error": expected_mcp})
    );

    let session = success(
        peer.request(
            "session/new",
            json!({"cwd": "/tmp/kiteframe-legacy-errors", "mcpServers": []}),
        )
        .await,
    );
    let application_fallback = peer
        .request("_kiteframe/workflow/publish", json!({"source": "!"}))
        .await;
    let expected_application = if ndjson {
        json!({
            "code": -32000,
            "message": "application error: unexpected character"
        })
    } else {
        json!({"code": -32000, "message": "application request failed"})
    };
    assert_eq!(
        application_fallback,
        json!({"jsonrpc": "2.0", "id": 4, "error": expected_application})
    );

    let agent_fallback = peer
        .request(
            "_kiteframe/agent/get",
            json!({"sessionId": session["sessionId"], "taskId": Uuid::now_v7()}),
        )
        .await;
    assert_eq!(
        agent_fallback,
        json!({
            "jsonrpc": "2.0",
            "id": 5,
            "error": {"code": -32000, "message": "application request failed"}
        })
    );
}

#[tokio::test]
async fn legacy_errors_keep_base_ndjson_and_websocket_bytes_while_agent_errors_are_coarse() {
    let (application, store) = application().await;
    let websocket_principal = principal("legacy-errors-websocket");
    let authenticator = Arc::new(
        BearerAuthenticator::new([(
            Secret::new("legacy-errors-websocket-secret"),
            websocket_principal,
        )])
        .expect("bearer binding"),
    );
    let remote = RemoteService::new(application.clone(), authenticator, store, ready_model());
    remote.mark_ready();
    let server = TestServer::start(&remote).await;

    let mut ndjson = NdjsonPeer::new(application, principal("legacy-errors-ndjson"));
    exercise_legacy_and_agent_error_boundary(&mut ndjson, true).await;
    ndjson.close().await;

    let mut websocket =
        WebSocketPeer::connect(server.address, "legacy-errors-websocket-secret").await;
    exercise_legacy_and_agent_error_boundary(&mut websocket, false).await;
    websocket.close().await;

    remote.begin_shutdown();
    server.stop().await;
}

#[tokio::test]
async fn agent_publication_and_runtime_errors_match_across_all_adapters() {
    let (application, store) = application().await;
    let websocket_principal = principal("agent-websocket");
    let authenticator = Arc::new(
        BearerAuthenticator::new([(Secret::new("agent-websocket-secret"), websocket_principal)])
            .expect("bearer binding"),
    );
    let remote = RemoteService::with_v2(
        application.clone(),
        authenticator,
        store.clone(),
        ready_model(),
        true,
    );
    remote.mark_ready();
    let server = TestServer::start(&remote).await;

    let mut acp_v1 = StdioPeer::new(application.clone(), store.clone(), principal("agent-v1"));
    let acp_v1_result = exercise_agent_publication_boundary(&mut acp_v1, 1).await;
    acp_v1.close().await;

    let mut acp_v2 = StdioPeer::with_v2(application.clone(), store, principal("agent-v2"), true);
    let acp_v2_result = exercise_agent_publication_boundary(&mut acp_v2, 2).await;
    acp_v2.close().await;

    let mut ndjson = NdjsonPeer::new(application, principal("agent-ndjson"));
    let ndjson_result = exercise_agent_publication_boundary(&mut ndjson, 1).await;
    ndjson.close().await;

    let mut websocket = WebSocketPeer::connect(server.address, "agent-websocket-secret").await;
    let websocket_result = exercise_agent_publication_boundary(&mut websocket, 1).await;
    websocket.close().await;

    assert_eq!(acp_v2_result, acp_v1_result);
    assert_eq!(ndjson_result, acp_v1_result);
    assert_eq!(websocket_result, acp_v1_result);

    remote.begin_shutdown();
    server.stop().await;
}

#[tokio::test]
async fn authenticated_task_submit_and_get_match_across_all_remote_transports() {
    let (application, store) = application().await;
    let websocket_principal = principal("task-websocket");
    let authenticator = Arc::new(
        BearerAuthenticator::new([(
            Secret::new("task-websocket-secret"),
            websocket_principal.clone(),
        )])
        .expect("bearer binding"),
    );
    let remote = RemoteService::with_v2(
        application.clone(),
        authenticator,
        store.clone(),
        ready_model(),
        true,
    );
    remote.mark_ready();
    let server = TestServer::start(&remote).await;

    let v1_principal = principal("task-v1");
    let mut acp_v1 = StdioPeer::new(application.clone(), store.clone(), v1_principal.clone());
    let v1_result = exercise_task_api(&mut acp_v1, 1, &v1_principal).await;
    acp_v1.close().await;

    let isolated_principal = principal("task-isolated");
    let mut isolated = StdioPeer::new(application.clone(), store.clone(), isolated_principal);
    success(
        isolated
            .request(
                "initialize",
                json!({
                    "protocolVersion": 1,
                    "clientCapabilities": {},
                    "clientInfo": {"name": "task-isolation", "version": "1.0.0"}
                }),
            )
            .await,
    );
    let isolated_session = success(
        isolated
            .request(
                "session/new",
                json!({"cwd": "/tmp/kiteframe-task-isolation", "mcpServers": []}),
            )
            .await,
    );
    let isolated_get = isolated
        .request(
            "_kiteframe/task/get",
            json!({
                "sessionId": isolated_session["sessionId"],
                "taskId": v1_result["taskId"],
            }),
        )
        .await;
    assert_eq!(isolated_get["error"]["code"], -32000);
    assert_eq!(
        isolated_get["error"]["data"]["kiteframe_code"],
        "user_task_not_found"
    );
    isolated.close().await;

    let v2_principal = principal("task-v2");
    let mut acp_v2 = StdioPeer::with_v2(application.clone(), store, v2_principal.clone(), true);
    let v2_result = exercise_task_api(&mut acp_v2, 2, &v2_principal).await;
    acp_v2.close().await;

    let ndjson_principal = principal("task-ndjson");
    let mut ndjson = NdjsonPeer::new(application, ndjson_principal.clone());
    let ndjson_result = exercise_task_api(&mut ndjson, 1, &ndjson_principal).await;
    ndjson.close().await;

    let mut websocket = WebSocketPeer::connect(server.address, "task-websocket-secret").await;
    let websocket_result = exercise_task_api(&mut websocket, 1, &websocket_principal).await;
    websocket.close().await;

    assert_eq!(v2_result["contract"], v1_result["contract"]);
    assert_eq!(ndjson_result["contract"], v1_result["contract"]);
    assert_eq!(websocket_result["contract"], v1_result["contract"]);

    remote.begin_shutdown();
    server.stop().await;
}

#[tokio::test]
async fn stdio_websocket_and_streamable_http_are_application_equivalent() {
    let (application, store) = application().await;
    let stdio_principal = principal("stdio");
    let http_principal = principal("http");
    let websocket_principal = principal("websocket");
    let authenticator = Arc::new(
        BearerAuthenticator::new([
            (Secret::new("http-secret"), http_principal),
            (Secret::new("websocket-secret"), websocket_principal),
        ])
        .expect("bearer bindings"),
    );
    let remote = RemoteService::new(
        application.clone(),
        authenticator,
        store.clone(),
        ready_model(),
    );
    remote.mark_ready();
    let server = TestServer::start(&remote).await;

    let mut stdio = StdioPeer::new(application, store.clone(), stdio_principal);
    let stdio_result = exercise(&mut stdio, &store).await;
    stdio.close().await;

    let mut http = HttpPeer::new(server.address, "http-secret");
    let http_result = exercise(&mut http, &store).await;
    http.close().await;

    let mut websocket = WebSocketPeer::connect(server.address, "websocket-secret").await;
    let websocket_result = exercise(&mut websocket, &store).await;
    websocket.close().await;

    assert_eq!(http_result, stdio_result);
    assert_eq!(websocket_result, stdio_result);

    remote.begin_shutdown();
    server.stop().await;
}

#[tokio::test]
async fn remote_admission_is_bounded_and_database_gated() {
    let (application, store) = application().await;
    let authenticator = Arc::new(
        BearerAuthenticator::new([(Secret::new("bounded-secret"), principal("bounded"))])
            .expect("bearer binding"),
    );
    let remote = RemoteService::with_v2_and_limit(
        application,
        authenticator,
        store.clone(),
        ready_model(),
        false,
        1,
    );
    remote.mark_ready();
    let server = TestServer::start(&remote).await;

    for _ in 0..2 {
        let mut rejected = format!("ws://{}/acp", server.address)
            .into_client_request()
            .expect("rejected WebSocket request");
        rejected.headers_mut().insert(
            AUTHORIZATION,
            HeaderValue::from_static("Bearer bounded-secret"),
        );
        rejected.headers_mut().insert(
            http::header::ORIGIN,
            HeaderValue::from_static("https://untrusted.example"),
        );
        let error = connect_async(rejected)
            .await
            .expect_err("disabled CORS must reject WebSocket origins");
        let response = match error {
            async_tungstenite::tungstenite::Error::Http(response) => response,
            other => panic!("expected HTTP origin rejection, got {other:?}"),
        };
        assert_eq!(response.status(), http::StatusCode::FORBIDDEN);
        assert_eq!(remote.available_connection_capacity(), 1);
    }

    let mut failed_upgrade = TcpStream::connect(server.address)
        .await
        .expect("connect raw WebSocket upgrade");
    failed_upgrade
        .write_all(
            format!(
                "GET /acp HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer bounded-secret\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n",
                server.address
            )
            .as_bytes(),
        )
        .await
        .expect("send accepted WebSocket upgrade");
    let mut failed_upgrade = BufReader::new(failed_upgrade);
    let mut status = String::new();
    failed_upgrade
        .read_line(&mut status)
        .await
        .expect("upgrade status");
    assert!(status.contains("101"), "accepted upgrade status: {status}");
    drop(failed_upgrade);
    tokio::time::timeout(Duration::from_secs(2), async {
        while remote.available_connection_capacity() != 1 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("failed downstream upgrade must restore admission capacity");

    let mut first = WebSocketPeer::connect(server.address, "bounded-secret").await;
    success(
        first
            .request(
                "initialize",
                json!({
                    "protocolVersion": 1,
                    "clientCapabilities": {},
                    "clientInfo": {"name": "admission-holder", "version": "1.0.0"}
                }),
            )
            .await,
    );
    assert_eq!(remote.available_connection_capacity(), 0);

    let mut request = format!("ws://{}/acp", server.address)
        .into_client_request()
        .expect("overload WebSocket request");
    request.headers_mut().insert(
        AUTHORIZATION,
        HeaderValue::from_static("Bearer bounded-secret"),
    );
    let error = connect_async(request)
        .await
        .expect_err("connection limit must reject excess work");
    let response = match error {
        async_tungstenite::tungstenite::Error::Http(response) => response,
        other => panic!("expected HTTP overload response, got {other:?}"),
    };
    assert_eq!(response.status(), http::StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(response.headers()[http::header::RETRY_AFTER], "1");
    success(
        first
            .request(
                "session/new",
                json!({"cwd": "/tmp/kiteframe-at-capacity", "mcpServers": []}),
            )
            .await,
    );

    first.close().await;
    wait_for_connection_capacity(&remote, 1).await;
    let mut retried = WebSocketPeer::connect(server.address, "bounded-secret").await;
    retried.close().await;

    store.pool().close().await;
    let response = reqwest::Client::new()
        .get(format!("http://{}/acp", server.address))
        .bearer_auth("bounded-secret")
        .send()
        .await
        .expect("database-gated ACP response");
    assert_eq!(response.status(), reqwest::StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(response.headers()[reqwest::header::RETRY_AFTER], "1");

    remote.begin_shutdown();
    server.stop().await;
}

#[tokio::test]
async fn streamable_http_initialize_with_client_id_is_rejected_at_capacity() {
    let (application, store) = application().await;
    let authenticator = Arc::new(
        BearerAuthenticator::new([(
            Secret::new("http-capacity-secret"),
            principal("http-capacity"),
        )])
        .expect("bearer binding"),
    );
    let remote = RemoteService::with_v2_and_limit(
        application,
        authenticator,
        store,
        ready_model(),
        false,
        1,
    );
    remote.mark_ready();
    let server = TestServer::start(&remote).await;
    let mut holder = WebSocketPeer::connect(server.address, "http-capacity-secret").await;
    success(
        holder
            .request(
                "initialize",
                json!({
                    "protocolVersion": 1,
                    "clientCapabilities": {},
                    "clientInfo": {"name": "capacity-holder", "version": "1.0.0"}
                }),
            )
            .await,
    );
    assert_eq!(remote.available_connection_capacity(), 0);

    let client = reqwest::Client::new();
    let response = client
        .post(format!("http://{}/acp", server.address))
        .bearer_auth("http-capacity-secret")
        .header("Acp-Connection-Id", "client-supplied-id")
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": 1,
                "clientCapabilities": {},
                "clientInfo": {"name": "capacity-contender", "version": "1.0.0"}
            }
        }))
        .send()
        .await
        .expect("overloaded Streamable HTTP initialize");
    assert_eq!(response.status(), reqwest::StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(response.headers()[reqwest::header::RETRY_AFTER], "1");

    let invalid_batch = client
        .post(format!("http://{}/acp", server.address))
        .bearer_auth("http-capacity-secret")
        .header("Acp-Connection-Id", "client-supplied-batch-id")
        .json(&json!([
            {
                "jsonrpc": "2.0",
                "id": 2,
                "method": "initialize",
                "params": {
                    "protocolVersion": 1,
                    "clientCapabilities": {},
                    "clientInfo": {"name": "batch-contender", "version": "1.0.0"}
                }
            },
            {
                "jsonrpc": "2.0",
                "id": 3,
                "method": "session/delete",
                "params": {}
            }
        ]))
        .send()
        .await
        .expect("invalid Streamable HTTP initialize batch");
    assert_eq!(invalid_batch.status(), reqwest::StatusCode::BAD_REQUEST);
    assert!(
        invalid_batch
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .is_none()
    );

    let malformed = client
        .post(format!("http://{}/acp", server.address))
        .bearer_auth("http-capacity-secret")
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body("{not-json")
        .send()
        .await
        .expect("malformed Streamable HTTP request");
    assert_eq!(malformed.status(), reqwest::StatusCode::BAD_REQUEST);
    assert!(
        malformed
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .is_none()
    );
    assert_eq!(remote.available_connection_capacity(), 0);

    holder.close().await;
    wait_for_connection_capacity(&remote, 1).await;
    remote.begin_shutdown();
    server.stop().await;
}

#[tokio::test]
async fn valid_streamable_http_connection_remains_usable_at_capacity() {
    let (application, store) = application().await;
    let authenticator = Arc::new(
        BearerAuthenticator::new([(
            Secret::new("http-existing-secret"),
            principal("http-existing"),
        )])
        .expect("bearer binding"),
    );
    let remote = RemoteService::with_v2_and_limit(
        application,
        authenticator,
        store,
        ready_model(),
        false,
        1,
    );
    remote.mark_ready();
    let server = TestServer::start(&remote).await;
    let client = reqwest::Client::new();

    let initialized = client
        .post(format!("http://{}/acp", server.address))
        .bearer_auth("http-existing-secret")
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": 1,
                "clientCapabilities": {},
                "clientInfo": {"name": "existing-client", "version": "1.0.0"}
            }
        }))
        .send()
        .await
        .expect("initialize Streamable HTTP connection");
    assert_eq!(initialized.status(), reqwest::StatusCode::OK);
    let connection_id = initialized.headers()["acp-connection-id"]
        .to_str()
        .expect("connection id header")
        .to_owned();
    assert_eq!(remote.available_connection_capacity(), 0);

    let follow_up = client
        .post(format!("http://{}/acp", server.address))
        .bearer_auth("http-existing-secret")
        .header("Acp-Connection-Id", &connection_id)
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "session/new",
            "params": {"cwd": "/tmp/http-existing", "mcpServers": []}
        }))
        .send()
        .await
        .expect("follow up on admitted Streamable HTTP connection");
    assert_eq!(follow_up.status(), reqwest::StatusCode::ACCEPTED);
    assert!(
        follow_up
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .is_none()
    );

    let deleted = client
        .delete(format!("http://{}/acp", server.address))
        .bearer_auth("http-existing-secret")
        .header("Acp-Connection-Id", connection_id)
        .send()
        .await
        .expect("delete Streamable HTTP connection");
    assert_eq!(deleted.status(), reqwest::StatusCode::ACCEPTED);
    wait_for_connection_capacity(&remote, 1).await;
    remote.begin_shutdown();
    server.stop().await;
}

#[tokio::test]
async fn failed_streamable_http_initialization_leaves_no_admission_orphan() {
    let (application, store) = application().await;
    let authenticator = Arc::new(
        BearerAuthenticator::new([(
            Secret::new("http-failure-secret"),
            principal("http-failure"),
        )])
        .expect("bearer binding"),
    );
    let remote = RemoteService::with_v2_and_limit(
        application,
        authenticator,
        store,
        ready_model(),
        false,
        1,
    );
    remote.mark_ready();
    let server = TestServer::start(&remote).await;
    let client = reqwest::Client::new();

    let rejected = client
        .post(format!("http://{}/acp", server.address))
        .bearer_auth("http-failure-secret")
        .header("Acp-Connection-Id", "untrusted-failure-id")
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "invalid",
                "clientCapabilities": {},
                "clientInfo": {"name": "rejected-client", "version": "1.0.0"}
            }
        }))
        .send()
        .await
        .expect("rejected Streamable HTTP initialize");
    assert_eq!(rejected.status(), reqwest::StatusCode::OK);
    assert!(rejected.headers().get("acp-connection-id").is_none());
    assert!(
        rejected
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .is_none()
    );
    let rejected: Value = rejected.json().await.expect("JSON-RPC rejection");
    assert_eq!(rejected["error"]["code"], -32602);
    wait_for_connection_capacity(&remote, 1).await;

    let initialized = client
        .post(format!("http://{}/acp", server.address))
        .bearer_auth("http-failure-secret")
        .header("Acp-Connection-Id", "untrusted-success-id")
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "initialize",
            "params": {
                "protocolVersion": 1,
                "clientCapabilities": {},
                "clientInfo": {"name": "successful-client", "version": "1.0.0"}
            }
        }))
        .send()
        .await
        .expect("successful Streamable HTTP initialize");
    assert_eq!(initialized.status(), reqwest::StatusCode::OK);
    let connection_id = initialized.headers()["acp-connection-id"]
        .to_str()
        .expect("server-owned connection id")
        .to_owned();
    assert_ne!(connection_id, "untrusted-success-id");
    assert_eq!(remote.available_connection_capacity(), 0);

    let deleted = client
        .delete(format!("http://{}/acp", server.address))
        .bearer_auth("http-failure-secret")
        .header("Acp-Connection-Id", connection_id)
        .send()
        .await
        .expect("delete successful Streamable HTTP connection");
    assert_eq!(deleted.status(), reqwest::StatusCode::ACCEPTED);
    wait_for_connection_capacity(&remote, 1).await;
    remote.begin_shutdown();
    server.stop().await;
}

#[tokio::test(flavor = "current_thread")]
async fn remote_surface_separates_auth_upgrade_protocol_and_application_failures() {
    let captured = Arc::new(Mutex::new(Vec::new()));
    let subscriber = tracing_subscriber::fmt()
        .json()
        .with_env_filter("info,agent_client_protocol=off,agent_client_protocol_http=off")
        .with_writer(CaptureLogs(captured.clone()))
        .finish();
    tracing::subscriber::set_global_default(subscriber).expect("install transport log capture");
    let (application, store) = application().await;
    let owner = principal("remote-owner");
    let authenticator = Arc::new(
        BearerAuthenticator::new([(Secret::new("sentinel-bearer-secret"), owner.clone())])
            .expect("bearer binding"),
    );
    assert!(!format!("{authenticator:?}").contains("sentinel-bearer-secret"));
    let model_ready = Arc::new(AtomicBool::new(false));
    let remote = RemoteService::new(
        application,
        authenticator,
        store.clone(),
        model_ready.clone(),
    );
    remote.mark_ready();
    let server = TestServer::start(&remote).await;
    let base = format!("http://{}", server.address);
    let client = reqwest::Client::new();

    assert_eq!(
        client
            .get(format!("{base}/readyz"))
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::SERVICE_UNAVAILABLE
    );
    model_ready.store(true, Ordering::Release);

    assert_eq!(
        client
            .get(format!("{base}/acp"))
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        client
            .get(format!("{base}/acp"))
            .bearer_auth("wrong")
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::FORBIDDEN
    );
    assert_eq!(
        client
            .get(format!("{base}/acp"))
            .bearer_auth("sentinel-bearer-secret")
            .header("Upgrade", "websocket")
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::UPGRADE_REQUIRED
    );
    assert_eq!(
        client
            .get(format!("{base}/acp"))
            .bearer_auth("sentinel-bearer-secret")
            .header("Connection", "Upgrade")
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::UPGRADE_REQUIRED
    );
    assert_eq!(
        client
            .get(format!("{base}/acp"))
            .bearer_auth("sentinel-bearer-secret")
            .header("Upgrade", "websocket")
            .header("Connection", "Upgrade")
            .header("Sec-WebSocket-Version", "13")
            .header("Sec-WebSocket-Key", "!!!!!!!!!!!!!!!!!!!!!!!!")
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::UPGRADE_REQUIRED
    );
    assert_eq!(
        client
            .post(format!("{base}/acp"))
            .bearer_auth("sentinel-bearer-secret")
            .header("Content-Type", "application/json")
            .body("{")
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::BAD_REQUEST
    );
    assert_eq!(
        client
            .get(format!("{base}/healthz"))
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::OK
    );
    assert_eq!(
        client
            .get(format!("{base}/readyz"))
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::OK
    );
    for absent in ["/health", "/workflows", "/events"] {
        assert_eq!(
            client
                .get(format!("{base}{absent}"))
                .send()
                .await
                .unwrap()
                .status(),
            reqwest::StatusCode::NOT_FOUND
        );
    }

    let mut peer = HttpPeer::new(server.address, "sentinel-bearer-secret");
    success(
        peer.request(
            "initialize",
            json!({
                "protocolVersion": 1,
                "clientCapabilities": {},
                "clientInfo": {"name": "auth-test", "version": "1.0.0"}
            }),
        )
        .await,
    );
    let injected = peer
        .request(
            "session/new",
            json!({
                "cwd": "/tmp/kiteframe-auth",
                "mcpServers": [],
                "principal": "attacker"
            }),
        )
        .await;
    assert_eq!(injected["error"]["code"], -32602);
    let hostile_key = peer
        .request(
            "session/new",
            json!({
                "cwd": "/tmp/kiteframe-auth",
                "mcpServers": [{
                    "name": "sentinel-private-content",
                    "command": "/bin/false",
                    "args": [],
                    "env": []
                }]
            }),
        )
        .await;
    assert_eq!(hostile_key["error"]["code"], -32602, "{hostile_key}");
    assert!(!hostile_key.to_string().contains("sentinel-private-content"));
    let hostile_method = peer.request("sentinel-private-content", json!({})).await;
    assert_eq!(hostile_method["error"]["code"], -32601);
    assert!(
        !hostile_method
            .to_string()
            .contains("sentinel-private-content")
    );
    let no_session = peer
        .request("_kiteframe/run/get", json!({"runId": Uuid::now_v7()}))
        .await;
    assert_eq!(no_session["error"]["code"], -32000);
    let created = success(
        peer.request(
            "session/new",
            json!({"cwd": "/tmp/kiteframe-auth", "mcpServers": []}),
        )
        .await,
    );
    let session_id =
        SessionId::new(Uuid::parse_str(created["sessionId"].as_str().unwrap()).unwrap());
    assert_eq!(
        store
            .resume_session(session_id.clone(), &owner)
            .await
            .expect("owner session")
            .principal,
        owner
    );
    assert!(
        store
            .resume_session(session_id.clone(), &PrincipalId::new("attacker").unwrap(),)
            .await
            .is_err()
    );
    let mut invalid_task: Value =
        serde_json::from_str(include_str!("fixtures/task/babysit_pr.submit.json")).unwrap();
    invalid_task["sessionId"] = created["sessionId"].clone();
    invalid_task["goal"]["objective"] = json!(" ");
    let invalid_task = peer.request("_kiteframe/task/submit", invalid_task).await;
    assert_eq!(invalid_task["error"]["code"], -32602);
    assert_eq!(invalid_task["error"]["message"], "Invalid params");
    let missing_task = peer
        .request(
            "_kiteframe/task/get",
            json!({"sessionId": created["sessionId"], "taskId": Uuid::now_v7()}),
        )
        .await;
    assert_eq!(
        missing_task["error"]["data"]["kiteframe_code"],
        "user_task_not_found"
    );
    store
        .append_catalog_epoch(
            &ToolCatalogSnapshot::new(session_id.clone(), Uuid::now_v7(), [])
                .expect("empty catalog"),
        )
        .await
        .expect("append empty catalog");
    success(
        peer.request(
            "_kiteframe/workflow/publish",
            json!({
                "source": "workflow redaction() -> string { start t() } task t() -> string { prompt \"\"\"sentinel-private-content\"\"\" tools [] on ok(answer: string) { done answer } }"
            }),
        )
        .await,
    );
    let agent_name = format!("redaction_agent_{}", Uuid::now_v7().simple());
    let agent_source = format!(
        r#"agent {agent_name}(repository: string, pull_request: integer) -> string {{
  entry inspect(repository = repository, pull_request = pull_request)
  limits {{ steps: 2 active_execution_seconds: 10 elapsed_seconds: 20 }}
  task inspect(repository: string, pull_request: integer) -> string {{
    model reasoning
    prompt """sentinel-agent-prompt"""
    tools []
    on finished(summary: string) {{ done summary }}
  }}
}}"#
    );
    let published_agent = success(
        peer.request(
            "_kiteframe/definition/publish",
            json!({"source": agent_source}),
        )
        .await,
    );
    let accepted_agent_task = success(
        peer.request(
            "_kiteframe/task/submit",
            json!({
                "sessionId": created["sessionId"],
                "agent": {"name": agent_name, "version": published_agent["version"]},
                "target": {
                    "type": "github_pull_request",
                    "repository": "sentinel-owner/sentinel-repository",
                    "number": 142
                },
                "preferences": {"harnessRole": "reasoning"},
                "goal": {
                    "version": 1,
                    "objective": "sentinel-agent-objective",
                    "success": [{
                        "id": "inspection_complete",
                        "statement": "sentinel-criterion-statement",
                        "evidence": "harness.invocation_result"
                    }],
                    "constraints": ["sentinel-agent-constraint"],
                    "blockedWhen": ["sentinel-blocked-condition"]
                },
                "idempotencyKey": "sentinel-submit-key"
            }),
        )
        .await,
    );
    success(
        peer.request(
            "_kiteframe/agent/start",
            json!({
                "sessionId": created["sessionId"],
                "taskId": accepted_agent_task["id"],
                "expectedTaskRevision": 0,
                "expectedGoalRevision": 0,
                "idempotencyKey": "sentinel-start-key"
            }),
        )
        .await,
    );
    let invalid_start = peer
        .request(
            "_kiteframe/agent/start",
            json!({
                "sessionId": created["sessionId"],
                "taskId": accepted_agent_task["id"],
                "expectedTaskRevision": 1,
                "expectedGoalRevision": 0,
                "idempotencyKey": "sentinel-invalid-start-key"
            }),
        )
        .await;
    assert_eq!(
        invalid_start["error"]["data"]["kiteframe_code"],
        "task_transition_invalid"
    );
    let stale_pause = peer
        .request(
            "_kiteframe/task/pause",
            json!({
                "sessionId": created["sessionId"],
                "taskId": accepted_agent_task["id"],
                "expectedTaskRevision": 0,
                "expectedGoalRevision": 0,
                "reason": "sentinel-stale-pause-reason",
                "idempotencyKey": "sentinel-stale-pause-key"
            }),
        )
        .await;
    assert_eq!(
        stale_pause["error"]["data"]["kiteframe_code"],
        "revision_conflict"
    );
    success(
        peer.request(
            "_kiteframe/task/pause",
            json!({
                "sessionId": created["sessionId"],
                "taskId": accepted_agent_task["id"],
                "expectedTaskRevision": 1,
                "expectedGoalRevision": 0,
                "reason": "sentinel-pause-reason",
                "idempotencyKey": "sentinel-pause-key"
            }),
        )
        .await,
    );
    success(
        peer.request(
            "_kiteframe/task/cancel",
            json!({
                "sessionId": created["sessionId"],
                "taskId": accepted_agent_task["id"],
                "expectedTaskRevision": 2,
                "expectedGoalRevision": 1,
                "reason": "sentinel-cancel-reason",
                "idempotencyKey": "sentinel-cancel-key"
            }),
        )
        .await,
    );
    peer.close().await;

    let mut draining_websocket =
        WebSocketPeer::connect(server.address, "sentinel-bearer-secret").await;
    success(
        draining_websocket
            .request(
                "initialize",
                json!({
                    "protocolVersion": 1,
                    "clientCapabilities": {},
                    "clientInfo": {"name": "shutdown-test", "version": "1.0.0"}
                }),
            )
            .await,
    );
    model_ready.store(false, Ordering::Release);
    let unhealthy = draining_websocket
        .request(
            "session/new",
            json!({"cwd": "/tmp/kiteframe-model-unready", "mcpServers": []}),
        )
        .await;
    assert_eq!(unhealthy["error"]["code"], -32800);
    model_ready.store(true, Ordering::Release);
    remote.begin_shutdown();
    let stopped = draining_websocket
        .request(
            "session/new",
            json!({"cwd": "/tmp/kiteframe-after-shutdown", "mcpServers": []}),
        )
        .await;
    assert_eq!(stopped["error"]["code"], -32800);
    assert_eq!(
        client
            .get(format!("{base}/readyz"))
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::SERVICE_UNAVAILABLE
    );
    tokio::time::timeout(Duration::from_secs(1), server.stop())
        .await
        .expect("idle WebSocket must not block graceful shutdown");
    drop(draining_websocket);

    let logs = String::from_utf8(captured.lock().expect("log capture poisoned").clone())
        .expect("logs are UTF-8");
    assert!(logs.contains("ACP request handled"));
    assert!(logs.contains("_kiteframe/task/submit"));
    assert!(logs.contains("_kiteframe/task/get"));
    assert!(logs.contains("_kiteframe/agent/start"));
    assert!(logs.contains("_kiteframe/task/pause"));
    assert!(logs.contains("_kiteframe/task/cancel"));
    assert!(logs.contains("\"error_code\":\"revision_conflict\""));
    assert!(logs.contains("\"error_code\":\"task_transition_invalid\""));
    assert!(logs.contains("\"task_revision\":1"));
    assert!(logs.contains("\"task_revision\":2"));
    assert!(!logs.contains("sentinel-bearer-secret"));
    assert!(!logs.contains("sentinel-private-content"));
    for secret in [
        "Address actionable review feedback",
        "sentinel-agent-prompt",
        "sentinel-agent-objective",
        "sentinel-criterion-statement",
        "sentinel-agent-constraint",
        "sentinel-blocked-condition",
        "sentinel-owner/sentinel-repository",
        "sentinel-stale-pause-reason",
        "sentinel-stale-pause-key",
        "sentinel-invalid-start-key",
        "sentinel-pause-reason",
        "sentinel-pause-key",
        "sentinel-cancel-reason",
        "sentinel-cancel-key",
        "acme/payments",
        "Never merge the pull request",
        "submit-babysit-pr-142",
    ] {
        assert!(!logs.contains(secret), "log leaked: {secret}");
    }
}

#[test]
fn acp_service_is_an_sdk_agent_component() {
    fn assert_component<T: ConnectTo<Client>>() {}
    assert_component::<AcpService>();
}
