use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use agent_client_protocol::{Client, ConnectionTo};

use super::{
    ProtocolConnection,
    acp::{connection_accepting, protocol_sdk_error},
};
use crate::protocol::NegotiatedProtocol;
use crate::store::OfferedPermission;

const PERMISSION_ALLOW_ONCE: &str = "allow-once";
const PERMISSION_ALLOW_SESSION: &str = "allow-session";
const PERMISSION_DENY_ONCE: &str = "deny-once";
const PERMISSION_DENY_SESSION: &str = "deny-session";

pub(super) struct PermissionObserver {
    pub(super) application: Arc<crate::Application>,
    pub(super) store: Arc<crate::PostgresStore>,
    pub(super) connection: Arc<ProtocolConnection>,
    pub(super) wake: Arc<tokio::sync::Notify>,
    pub(super) accepting: Arc<AtomicBool>,
    pub(super) healthy: Arc<AtomicBool>,
}

const MAX_INFLIGHT_PERMISSIONS: usize = 32;

pub(super) async fn observe_permissions(
    observer: PermissionObserver,
    client: ConnectionTo<Client>,
) -> agent_client_protocol::Result<()> {
    let PermissionObserver {
        application,
        store,
        connection,
        wake: permission_wake,
        accepting,
        healthy,
    } = observer;
    let mut last_offered = HashMap::<crate::PermissionRequestId, std::time::Instant>::new();
    let mut discovery_session = None;
    let inflight = Arc::new(Mutex::new(HashMap::<
        crate::PermissionRequestId,
        InflightPermission,
    >::new()));
    loop {
        if client.is_incoming_closed() || !accepting.load(Ordering::Acquire) {
            cancel_inflight_permissions(&inflight);
            return Ok(());
        }
        if !healthy.load(Ordering::Acquire) {
            wait_for_permission_wake(&permission_wake).await;
            continue;
        }
        let Some(session_id) = connection.bound_session() else {
            cancel_inflight_permissions(&inflight);
            last_offered.clear();
            wait_for_permission_wake(&permission_wake).await;
            continue;
        };
        if discovery_session.as_ref() != Some(&session_id) {
            discovery_session = Some(session_id.clone());
            last_offered.clear();
        }
        cancel_resolved_permissions(&store, &inflight).await?;
        last_offered.retain(|_, instant| instant.elapsed() < std::time::Duration::from_secs(1));
        let inflight_count = inflight
            .lock()
            .expect("permission inflight lock poisoned")
            .len();
        if inflight_count >= MAX_INFLIGHT_PERMISSIONS {
            wait_for_permission_wake(&permission_wake).await;
            continue;
        }
        while last_offered.len() > MAX_INFLIGHT_PERMISSIONS {
            let Some(oldest) = last_offered
                .iter()
                .min_by_key(|(_, instant)| **instant)
                .map(|(request_id, _)| request_id.clone())
            else {
                break;
            };
            last_offered.remove(&oldest);
        }
        let excluded = inflight
            .lock()
            .expect("permission inflight lock poisoned")
            .keys()
            .cloned()
            .chain(last_offered.keys().cloned())
            .collect::<HashSet<_>>();
        let available = MAX_INFLIGHT_PERMISSIONS - inflight_count;
        let pending = store
            .offer_pending_permissions(
                &session_id,
                &excluded,
                i64::try_from(available.min(MAX_INFLIGHT_PERMISSIONS)).unwrap_or(1),
            )
            .await
            .map_err(|_| agent_client_protocol::Error::internal_error())?;
        for delivery in pending {
            let request_id = delivery.request_id.clone();
            if inflight
                .lock()
                .expect("permission inflight lock poisoned")
                .contains_key(&request_id)
                || last_offered
                    .get(&request_id)
                    .is_some_and(|instant| instant.elapsed() < std::time::Duration::from_secs(1))
            {
                continue;
            }
            if !accepting.load(Ordering::Acquire) {
                return Ok(());
            }
            if !healthy.load(Ordering::Acquire) {
                break;
            }
            let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel();
            inflight
                .lock()
                .expect("permission inflight lock poisoned")
                .insert(request_id.clone(), InflightPermission { cancel: cancel_tx });
            last_offered.insert(request_id.clone(), std::time::Instant::now());
            if let Err(error) = send_permission_request(
                PermissionRuntime {
                    application: application.clone(),
                    connection: connection.clone(),
                    client: client.clone(),
                    inflight: inflight.clone(),
                    accepting: accepting.clone(),
                    healthy: healthy.clone(),
                    cancel: cancel_rx,
                    wake: permission_wake.clone(),
                },
                session_id.clone(),
                delivery,
            ) {
                inflight
                    .lock()
                    .expect("permission inflight lock poisoned")
                    .remove(&request_id);
                return Err(error);
            }
        }
        wait_for_permission_wake(&permission_wake).await;
    }
}

struct InflightPermission {
    cancel: tokio::sync::oneshot::Sender<()>,
}

type InflightPermissions = Arc<Mutex<HashMap<crate::PermissionRequestId, InflightPermission>>>;

async fn cancel_resolved_permissions(
    store: &crate::PostgresStore,
    inflight: &InflightPermissions,
) -> agent_client_protocol::Result<()> {
    let request_ids = inflight
        .lock()
        .expect("permission inflight lock poisoned")
        .keys()
        .cloned()
        .collect::<Vec<_>>();
    if request_ids.is_empty() {
        return Ok(());
    }
    let pending = store
        .pending_permission_request_ids(&request_ids)
        .await
        .map_err(|_| agent_client_protocol::Error::internal_error())?;
    let cancellations = {
        let mut inflight = inflight.lock().expect("permission inflight lock poisoned");
        let resolved = inflight
            .keys()
            .filter(|request_id| !pending.contains(*request_id))
            .cloned()
            .collect::<Vec<_>>();
        resolved
            .into_iter()
            .filter_map(|request_id| inflight.remove(&request_id))
            .collect::<Vec<_>>()
    };
    for cancel in cancellations {
        let _ = cancel.cancel.send(());
    }
    Ok(())
}

fn cancel_inflight_permissions(inflight: &InflightPermissions) {
    let cancellations = {
        let mut inflight = inflight.lock().expect("permission inflight lock poisoned");
        std::mem::take(&mut *inflight)
            .into_values()
            .collect::<Vec<_>>()
    };
    for cancel in cancellations {
        let _ = cancel.cancel.send(());
    }
}

async fn wait_for_permission_wake(wake: &tokio::sync::Notify) {
    tokio::select! {
        () = tokio::time::sleep(std::time::Duration::from_secs(1)) => {}
        () = wake.notified() => {}
    }
}

fn permission_context(
    session_id: crate::SessionId,
    run_id: crate::RunId,
    request_id: crate::PermissionRequestId,
) -> Result<crate::PermissionResponseContext, crate::ProtocolError> {
    Ok(crate::PermissionResponseContext::new(
        session_id,
        run_id,
        request_id.clone(),
        crate::IdempotencyKey::new(format!("acp-permission-{}", request_id.as_uuid()))
            .map_err(|error| crate::ProtocolError::InvalidPayload(error.to_string()))?,
    )
    .with_option(PERMISSION_ALLOW_ONCE, crate::PermissionChoice::AllowOnce)
    .with_option(
        PERMISSION_ALLOW_SESSION,
        crate::PermissionChoice::AllowToolForSession,
    )
    .with_option(PERMISSION_DENY_ONCE, crate::PermissionChoice::DenyOnce)
    .with_option(
        PERMISSION_DENY_SESSION,
        crate::PermissionChoice::DenyToolForSession,
    ))
}

struct PermissionRuntime {
    application: Arc<crate::Application>,
    connection: Arc<ProtocolConnection>,
    client: ConnectionTo<Client>,
    inflight: InflightPermissions,
    accepting: Arc<AtomicBool>,
    healthy: Arc<AtomicBool>,
    cancel: tokio::sync::oneshot::Receiver<()>,
    wake: Arc<tokio::sync::Notify>,
}

struct PermissionResolutionRuntime {
    application: Arc<crate::Application>,
    connection: Arc<ProtocolConnection>,
    inflight: InflightPermissions,
    accepting: Arc<AtomicBool>,
    healthy: Arc<AtomicBool>,
    wake: Arc<tokio::sync::Notify>,
}

fn send_permission_request(
    runtime: PermissionRuntime,
    session_id: crate::SessionId,
    delivery: OfferedPermission,
) -> agent_client_protocol::Result<()> {
    let OfferedPermission {
        request_id,
        run_id,
        pending,
    } = delivery;
    let PermissionRuntime {
        application,
        connection,
        client,
        inflight,
        accepting,
        healthy,
        cancel,
        wake,
    } = runtime;
    let context = permission_context(session_id.clone(), run_id, request_id.clone())
        .map_err(protocol_sdk_error)?;
    match connection.selected().map_err(protocol_sdk_error)? {
        NegotiatedProtocol::V1 => {
            use agent_client_protocol::schema::v1 as acp;
            let request = acp::RequestPermissionRequest::new(
                acp::SessionId::new(session_id.as_uuid().to_string()),
                acp::ToolCall::new(pending.provider_call_id, pending.qualified_name)
                    .status(acp::ToolCallStatus::Pending)
                    .raw_input(pending.arguments)
                    .into(),
                vec![
                    acp::PermissionOption::new(
                        PERMISSION_ALLOW_ONCE,
                        "Allow once",
                        acp::PermissionOptionKind::AllowOnce,
                    ),
                    acp::PermissionOption::new(
                        PERMISSION_ALLOW_SESSION,
                        "Allow for session",
                        acp::PermissionOptionKind::AllowAlways,
                    ),
                    acp::PermissionOption::new(
                        PERMISSION_DENY_ONCE,
                        "Deny once",
                        acp::PermissionOptionKind::RejectOnce,
                    ),
                    acp::PermissionOption::new(
                        PERMISSION_DENY_SESSION,
                        "Deny for session",
                        acp::PermissionOptionKind::RejectAlways,
                    ),
                ],
            );
            let sent = client.send_request(request);
            let cancelled_request_id = request_id.clone();
            client.spawn(async move {
                tokio::select! {
                    result = sent.block_task() => {
                        resolve_permission_response(
                            PermissionResolutionRuntime {
                                application,
                                connection,
                                inflight,
                                accepting,
                                healthy,
                                wake,
                            },
                            result,
                            context,
                        )
                        .await
                    }
                    _ = cancel => {
                        inflight
                            .lock()
                            .expect("permission inflight lock poisoned")
                            .remove(&cancelled_request_id);
                        wake.notify_one();
                        Ok(())
                    }
                }
            })?;
        }
        #[cfg(feature = "acp-v2")]
        NegotiatedProtocol::V2 => {
            use agent_client_protocol::schema::v2 as acp;
            let request = acp::RequestPermissionRequest::new(
                acp::SessionId::new(session_id.as_uuid().to_string()),
                format!("Allow {}?", pending.qualified_name),
                vec![
                    acp::PermissionOption::new(
                        PERMISSION_ALLOW_ONCE,
                        "Allow once",
                        acp::PermissionOptionKind::AllowOnce,
                    ),
                    acp::PermissionOption::new(
                        PERMISSION_ALLOW_SESSION,
                        "Allow for session",
                        acp::PermissionOptionKind::AllowAlways,
                    ),
                    acp::PermissionOption::new(
                        PERMISSION_DENY_ONCE,
                        "Deny once",
                        acp::PermissionOptionKind::RejectOnce,
                    ),
                    acp::PermissionOption::new(
                        PERMISSION_DENY_SESSION,
                        "Deny for session",
                        acp::PermissionOptionKind::RejectAlways,
                    ),
                ],
            )
            .subject(acp::RequestPermissionSubject::from(
                acp::ToolCallUpdate::new(pending.provider_call_id)
                    .title(pending.qualified_name)
                    .status(acp::ToolCallStatus::Pending)
                    .raw_input(pending.arguments),
            ));
            let sent = client.send_request(request);
            let cancelled_request_id = request_id.clone();
            client.spawn(async move {
                tokio::select! {
                    result = sent.block_task() => {
                        resolve_permission_response(
                            PermissionResolutionRuntime {
                                application,
                                connection,
                                inflight,
                                accepting,
                                healthy,
                                wake,
                            },
                            result,
                            context,
                        )
                        .await
                    }
                    _ = cancel => {
                        inflight
                            .lock()
                            .expect("permission inflight lock poisoned")
                            .remove(&cancelled_request_id);
                        wake.notify_one();
                        Ok(())
                    }
                }
            })?;
        }
    }
    Ok(())
}

async fn resolve_permission_response<R: serde::Serialize>(
    runtime: PermissionResolutionRuntime,
    result: agent_client_protocol::Result<R>,
    context: crate::PermissionResponseContext,
) -> agent_client_protocol::Result<()> {
    let PermissionResolutionRuntime {
        application,
        connection,
        inflight,
        accepting,
        healthy,
        wake,
    } = runtime;
    inflight
        .lock()
        .expect("permission inflight lock poisoned")
        .remove(&context.permission_request_id);
    wake.notify_one();
    let result = match result {
        Ok(result) => serde_json::to_value(result).map_err(|error| {
            agent_client_protocol::Error::internal_error().data(error.to_string())
        })?,
        Err(error) => {
            tracing::warn!(code = ?error.code, "ACP permission request failed");
            return Ok(());
        }
    };
    let response_session = context.session_id.clone();
    let command = match connection.decode_permission_response(result, context) {
        Ok(command) => command,
        Err(_) => {
            tracing::warn!("ACP permission response was rejected");
            return Ok(());
        }
    };
    if !connection_accepting(&accepting, &healthy) {
        return Ok(());
    }
    if application
        .dispatch(
            &crate::ApplicationContext {
                connection_principal: connection.authenticated.principal.clone(),
                session_id: Some(response_session),
            },
            command,
        )
        .await
        .is_err()
    {
        tracing::warn!("ACP permission response application failed");
    }
    Ok(())
}
