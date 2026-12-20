use serde::Deserialize;
use serde_json::Value;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt};

use super::{AuthenticatedConnection, ProtocolConnection, dispatch::dispatch_application};

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NdjsonRequest {
    pub jsonrpc: String,
    #[serde(default)]
    pub id: Option<Value>,
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

/// Compatibility helper for existing in-process tests. The executable uses the
/// SDK `Stdio` component and all semantic dispatch still goes through
/// `dispatch_method` below.
pub async fn serve_ndjson<R, W>(
    reader: R,
    mut writer: W,
    application: &crate::Application,
    connection: &AuthenticatedConnection,
) -> std::io::Result<()>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let connection = ProtocolConnection::new(connection.clone(), false);
    let mut lines = reader.lines();
    while let Some(line) = lines.next_line().await? {
        if let Some(payload) = handle_line(&line, application, &connection).await {
            writer
                .write_all(&serde_json::to_vec(&payload).expect("JSON value serializes"))
                .await?;
            writer.write_all(b"\n").await?;
            writer.flush().await?;
        }
    }
    Ok(())
}

async fn handle_line(
    line: &str,
    application: &crate::Application,
    connection: &ProtocolConnection,
) -> Option<Value> {
    let raw = match serde_json::from_str::<Value>(line) {
        Ok(raw) => raw,
        Err(_) => return Some(error_response(Value::Null, RpcError::parse_error())),
    };
    let Some(object) = raw.as_object() else {
        return Some(error_response(Value::Null, RpcError::invalid_request()));
    };
    let raw_id = object.get("id");
    let valid_id = raw_id.is_none_or(|id| id.is_null() || id.is_string() || id.is_number());
    let request_id = raw_id.filter(|_| valid_id).cloned().unwrap_or(Value::Null);
    let valid_envelope = object.get("jsonrpc").and_then(Value::as_str) == Some("2.0")
        && object.get("method").is_some_and(Value::is_string)
        && object
            .get("params")
            .is_none_or(|params| params.is_object() || params.is_array());
    let notification = raw_id.is_none();
    let request = serde_json::from_value::<NdjsonRequest>(raw);
    let Ok(request) = request else {
        return Some(error_response(request_id, RpcError::invalid_request()));
    };
    if !valid_envelope || !valid_id {
        return Some(error_response(request_id, RpcError::invalid_request()));
    }
    let method = request.method;
    let response = dispatch_method(application, connection, &method, request.params).await;
    if notification {
        return None;
    }
    Some(match response {
        Ok(value) => serde_json::json!({"jsonrpc": "2.0", "id": request_id, "result": value}),
        Err(error) => error_response(request_id, RpcError::from_method(&method, error)),
    })
}

#[derive(Debug)]
struct RpcError {
    code: i32,
    message: String,
    data: Option<Value>,
}

impl RpcError {
    fn parse_error() -> Self {
        Self {
            code: -32700,
            message: "Parse error".to_owned(),
            data: None,
        }
    }

    fn invalid_request() -> Self {
        Self {
            code: -32600,
            message: "Invalid Request".to_owned(),
            data: None,
        }
    }

    fn from_method(method: &str, error: crate::ProtocolError) -> Self {
        if is_agent_lifecycle_method(method) {
            return match error {
                crate::ProtocolError::UnsupportedMethod(_)
                | crate::ProtocolError::InvalidPayload(_)
                | crate::ProtocolError::UnsupportedVersion(_)
                | crate::ProtocolError::V2Disabled
                | crate::ProtocolError::UnexpectedResult(_)
                | crate::ProtocolError::StableApplication { .. } => Self::from(error),
                _ => Self {
                    code: -32000,
                    message: "application request failed".to_owned(),
                    data: None,
                },
            };
        }
        Self::from(error)
    }
}

fn is_agent_lifecycle_method(method: &str) -> bool {
    matches!(
        method,
        "_kiteframe/agent/start"
            | "_kiteframe/agent/get"
            | "_kiteframe/task/pause"
            | "_kiteframe/task/resume"
            | "_kiteframe/task/cancel"
            | "_kiteframe/task/events"
    )
}

impl From<crate::ProtocolError> for RpcError {
    fn from(error: crate::ProtocolError) -> Self {
        match error {
            crate::ProtocolError::UnsupportedMethod(_) => Self {
                code: -32601,
                message: "Method not found".to_owned(),
                data: None,
            },
            crate::ProtocolError::InvalidPayload(_)
            | crate::ProtocolError::UnsupportedVersion(_)
            | crate::ProtocolError::V2Disabled => Self {
                code: -32602,
                message: "Invalid params".to_owned(),
                data: None,
            },
            crate::ProtocolError::UnexpectedResult(_) => Self {
                code: -32603,
                message: "Internal error".to_owned(),
                data: None,
            },
            crate::ProtocolError::StableApplication { code, .. } => Self {
                code: -32000,
                message: "application request failed".to_owned(),
                data: Some(serde_json::json!({"kiteframe_code": code})),
            },
            crate::ProtocolError::MissingSession | crate::ProtocolError::SessionMismatch => Self {
                code: -32000,
                message: "application request failed".to_owned(),
                data: None,
            },
            error => Self {
                code: -32000,
                message: error.to_string(),
                data: None,
            },
        }
    }
}

fn error_response(id: Value, error: RpcError) -> Value {
    let mut response = serde_json::json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {"code": error.code, "message": error.message}
    });
    if let Some(data) = error.data {
        response["error"]["data"] = data;
    }
    response
}

async fn dispatch_method(
    application: &crate::Application,
    connection: &ProtocolConnection,
    method: &str,
    params: Value,
) -> Result<Value, crate::ProtocolError> {
    dispatch_application(application, connection, method, params)
        .await
        .map(|outcome| outcome.value)
}

#[cfg(test)]
mod tests {
    #[test]
    fn ndjson_request_is_a_standard_json_rpc_request_without_transport_semantics() {
        let request: super::NdjsonRequest = serde_json::from_value(serde_json::json!({
            "jsonrpc":"2.0", "id": 1, "method":"_kiteframe/run/get",
            "params":{"runId":"019ff3d8-9d86-7de0-9070-0f0185d5f413"}
        }))
        .unwrap();
        assert_eq!(request.jsonrpc, "2.0");
        assert_eq!(
            request.params["runId"],
            "019ff3d8-9d86-7de0-9070-0f0185d5f413"
        );
        assert!(
            serde_json::from_value::<super::NdjsonRequest>(serde_json::json!({
                "session_id":"019ff3d8-9d86-7de0-9070-0f0185d5f413", "method":"initialize",
                "payload":{}
            }))
            .is_err()
        );
    }

    #[test]
    fn runtime_disabled_v2_is_reported_as_a_negotiation_error() {
        let sdk_error = serde_json::to_value(super::super::acp::protocol_sdk_error(
            crate::ProtocolError::V2Disabled,
        ))
        .expect("serialize SDK error");
        assert_eq!(sdk_error["code"], -32602);

        let ndjson_error = super::RpcError::from(crate::ProtocolError::V2Disabled);
        assert_eq!(ndjson_error.code, -32602);
    }
}
