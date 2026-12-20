use axum::response::{IntoResponse, Response};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use http::{
    HeaderMap, HeaderValue, Method, StatusCode,
    header::{CONNECTION, SEC_WEBSOCKET_KEY, SEC_WEBSOCKET_VERSION, UPGRADE},
};

use super::TransportKind;

#[derive(Debug)]
pub(super) struct UpgradeIncompatible;

impl IntoResponse for UpgradeIncompatible {
    fn into_response(self) -> Response {
        let mut response = (
            StatusCode::UPGRADE_REQUIRED,
            "A valid WebSocket upgrade is required",
        )
            .into_response();
        response
            .headers_mut()
            .insert(UPGRADE, HeaderValue::from_static("websocket"));
        response
            .headers_mut()
            .insert(SEC_WEBSOCKET_VERSION, HeaderValue::from_static("13"));
        response
    }
}

pub(super) fn classify_transport(
    method: &Method,
    headers: &HeaderMap,
) -> Result<TransportKind, UpgradeIncompatible> {
    if !websocket_intent(headers) {
        return Ok(TransportKind::StreamableHttp);
    }
    let valid = method == Method::GET
        && header_eq(headers, UPGRADE, "websocket")
        && header_contains_token(headers, CONNECTION, "upgrade")
        && header_eq(headers, SEC_WEBSOCKET_VERSION, "13")
        && headers
            .get(SEC_WEBSOCKET_KEY)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| STANDARD.decode(value).ok())
            .is_some_and(|nonce| nonce.len() == 16);
    if valid {
        Ok(TransportKind::WebSocket)
    } else {
        Err(UpgradeIncompatible)
    }
}

fn websocket_intent(headers: &HeaderMap) -> bool {
    headers.contains_key(UPGRADE)
        || header_contains_token(headers, CONNECTION, "upgrade")
        || headers.contains_key(SEC_WEBSOCKET_KEY)
        || headers.contains_key(SEC_WEBSOCKET_VERSION)
}

fn header_eq(headers: &HeaderMap, name: http::header::HeaderName, expected: &str) -> bool {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.eq_ignore_ascii_case(expected))
}

fn header_contains_token(
    headers: &HeaderMap,
    name: http::header::HeaderName,
    expected: &str,
) -> bool {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| {
            value
                .split(',')
                .any(|token| token.trim().eq_ignore_ascii_case(expected))
        })
}
