use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use agent_client_protocol_http::{AcpHttpServer, CorsOptions, ServerOptions};
use axum::{
    Router,
    body::Body,
    extract::{Request, State},
    response::{IntoResponse, Response},
    routing::{any, get},
};
use http::{
    HeaderValue, StatusCode,
    header::{AUTHORIZATION, WWW_AUTHENTICATE},
};
use tower::ServiceExt;

use super::{
    AcpService, AuthError, AuthenticatedConnection, ConnectionAuthenticator, TransportKind,
    admission::{AdmissionCleanup, AdmissionReservation},
    streamable_http::streamable_http_creates_connection,
    websocket::classify_transport,
};
use crate::PrincipalId;

#[derive(Clone)]
pub struct RemoteService {
    state: Arc<RemoteState>,
}

struct RemoteState {
    application: Arc<crate::Application>,
    store: Arc<crate::PostgresStore>,
    authenticator: Arc<dyn ConnectionAuthenticator>,
    ready: Arc<AtomicBool>,
    model_ready: Arc<AtomicBool>,
    v2_runtime_enabled: bool,
    routers: tokio::sync::RwLock<HashMap<RouterKey, Router>>,
    admission: Arc<tokio::sync::Semaphore>,
    admission_gate: Arc<tokio::sync::Mutex<()>>,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct RouterKey {
    principal: PrincipalId,
    transport: TransportKind,
}

impl RemoteService {
    #[must_use]
    pub fn new(
        application: Arc<crate::Application>,
        authenticator: Arc<dyn ConnectionAuthenticator>,
        store: Arc<crate::PostgresStore>,
        model_ready: Arc<AtomicBool>,
    ) -> Self {
        Self::with_v2_and_limit(application, authenticator, store, model_ready, false, 64)
    }

    #[must_use]
    pub fn with_v2(
        application: Arc<crate::Application>,
        authenticator: Arc<dyn ConnectionAuthenticator>,
        store: Arc<crate::PostgresStore>,
        model_ready: Arc<AtomicBool>,
        v2_runtime_enabled: bool,
    ) -> Self {
        Self::with_v2_and_limit(
            application,
            authenticator,
            store,
            model_ready,
            v2_runtime_enabled,
            64,
        )
    }

    #[must_use]
    pub fn with_v2_and_limit(
        application: Arc<crate::Application>,
        authenticator: Arc<dyn ConnectionAuthenticator>,
        store: Arc<crate::PostgresStore>,
        model_ready: Arc<AtomicBool>,
        v2_runtime_enabled: bool,
        max_connections: usize,
    ) -> Self {
        Self {
            state: Arc::new(RemoteState {
                application,
                store,
                authenticator,
                ready: Arc::new(AtomicBool::new(false)),
                model_ready,
                v2_runtime_enabled,
                routers: tokio::sync::RwLock::new(HashMap::new()),
                admission: Arc::new(tokio::sync::Semaphore::new(max_connections.max(1))),
                admission_gate: Arc::new(tokio::sync::Mutex::new(())),
            }),
        }
    }

    pub fn router(&self) -> Router {
        Router::new()
            .route("/acp", any(handle_acp))
            .route("/healthz", get(healthz))
            .route("/readyz", get(readyz))
            .with_state(self.state.clone())
    }

    pub fn mark_ready(&self) {
        self.state.ready.store(true, Ordering::Release);
    }

    pub fn begin_shutdown(&self) {
        self.state.ready.store(false, Ordering::Release);
    }

    #[must_use]
    pub fn available_connection_capacity(&self) -> usize {
        self.state.admission.available_permits()
    }
}

async fn healthz() -> &'static str {
    "ok"
}

async fn readyz(State(state): State<Arc<RemoteState>>) -> Response {
    if !state.ready.load(Ordering::Acquire) || !state.model_ready.load(Ordering::Acquire) {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    if !database_healthy(&state).await {
        return retryable_response(StatusCode::SERVICE_UNAVAILABLE);
    }
    StatusCode::OK.into_response()
}

async fn handle_acp(State(state): State<Arc<RemoteState>>, mut request: Request<Body>) -> Response {
    let principal = match state.authenticator.authenticate(request.headers()) {
        Ok(principal) => principal,
        Err(error) => return auth_response(error),
    };
    request.headers_mut().remove(AUTHORIZATION);
    if !state.ready.load(Ordering::Acquire) || !state.model_ready.load(Ordering::Acquire) {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    if !database_healthy(&state).await {
        return retryable_response(StatusCode::SERVICE_UNAVAILABLE);
    }
    let transport = match classify_transport(request.method(), request.headers()) {
        Ok(transport) => transport,
        Err(error) => return error.into_response(),
    };
    let key = RouterKey {
        principal: principal.clone(),
        transport,
    };
    let creates_connection = if transport == TransportKind::WebSocket {
        true
    } else {
        match streamable_http_creates_connection(&mut request).await {
            Ok(creates_connection) => creates_connection,
            Err(response) => return response,
        }
    };
    let mut admission_guard = if creates_connection {
        Some(state.admission_gate.clone().lock_owned().await)
    } else {
        None
    };
    if creates_connection && state.admission.available_permits() == 0 {
        return retryable_response(StatusCode::TOO_MANY_REQUESTS);
    }
    let authenticated = AuthenticatedConnection {
        principal,
        transport,
    };
    let (router, mut cleanup) = if transport == TransportKind::WebSocket {
        let permit = match state.admission.clone().try_acquire_owned() {
            Ok(permit) => permit,
            Err(_) => return retryable_response(StatusCode::TOO_MANY_REQUESTS),
        };
        // The exact factory token and its cleanup guard are armed together,
        // before dispatch introduces the next cancellation point.
        let (reservation, cleanup) = AdmissionCleanup::new(
            permit,
            admission_guard
                .take()
                .expect("WebSocket admission owns the gate"),
        );
        (
            acp_connection_router(state.clone(), authenticated, Some(reservation)),
            Some(cleanup),
        )
    } else {
        let router = if let Some(router) = state.routers.read().await.get(&key).cloned() {
            router
        } else {
            let mut routers = state.routers.write().await;
            routers
                .entry(key)
                .or_insert_with(|| acp_connection_router(state.clone(), authenticated, None))
                .clone()
        };
        (router, None)
    };
    let response = router
        .oneshot(request)
        .await
        .expect("the ACP SDK router is infallible");
    if response.status() == StatusCode::SWITCHING_PROTOCOLS
        && let Some(cleanup) = cleanup.take()
    {
        cleanup.reap_after(std::time::Duration::from_secs(1));
    }
    response
}

fn acp_connection_router(
    state: Arc<RemoteState>,
    authenticated: AuthenticatedConnection,
    reservation: Option<Arc<AdmissionReservation>>,
) -> Router {
    let application = state.application.clone();
    let store = state.store.clone();
    let v2_runtime_enabled = state.v2_runtime_enabled;
    let accepting = state.ready.clone();
    let healthy = state.model_ready.clone();
    AcpHttpServer::new(move || {
        let permit = match &reservation {
            Some(reservation) => reservation.claim(),
            None => state.admission.clone().try_acquire_owned().ok(),
        };
        let service = AcpService::new(
            application.clone(),
            store.clone(),
            authenticated.clone(),
            v2_runtime_enabled,
        )
        .with_accepting(accepting.clone())
        .with_health(healthy.clone());
        match permit {
            Some(permit) => service.with_admission_permit(Arc::new(permit)),
            None => service.with_accepting(Arc::new(AtomicBool::new(false))),
        }
    })
    .with_options(ServerOptions {
        path: "/acp".to_owned(),
        cors: CorsOptions::disabled(),
        health_endpoint: false,
    })
    .into_router()
}

async fn database_healthy(state: &RemoteState) -> bool {
    matches!(
        tokio::time::timeout(std::time::Duration::from_secs(2), state.store.ping()).await,
        Ok(Ok(()))
    )
}

fn retryable_response(status: StatusCode) -> Response {
    let mut response = status.into_response();
    response
        .headers_mut()
        .insert(http::header::RETRY_AFTER, HeaderValue::from_static("1"));
    response
}

fn auth_response(error: AuthError) -> Response {
    match error {
        AuthError::MissingAuthorization | AuthError::InvalidAuthorization => {
            let mut response =
                (StatusCode::UNAUTHORIZED, "Bearer authorization is required").into_response();
            response
                .headers_mut()
                .insert(WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
            response
        }
        AuthError::Unauthorized => StatusCode::FORBIDDEN.into_response(),
        AuthError::NoBindings | AuthError::DuplicateBinding => {
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}
