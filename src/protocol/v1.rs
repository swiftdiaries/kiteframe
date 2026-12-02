use std::path::Path;

use agent_client_protocol::schema::{ProtocolVersion, v1 as acp};
use serde_json::Value;

use crate::{McpServerConfig, Secret, SessionId};

use super::{
    ApplicationCommand, ApplicationResult, NewSession, PermissionResponseContext, ProtocolAdapter,
    ProtocolError, ResumeSession, encode_application_result,
};

/// Stable ACP v1 adapter. Standard ACP messages use SDK DTOs; private wire DTOs
/// below exist only to translate Kiteframe extensions into application commands.
#[derive(Clone, Copy, Debug, Default)]
pub struct V1Adapter;

impl V1Adapter {
    pub fn initialize(&self, params: Value) -> Result<Value, ProtocolError> {
        let request: acp::InitializeRequest = decode(params)?;
        if request.protocol_version != ProtocolVersion::V1 {
            return Err(ProtocolError::UnsupportedVersion(
                request.protocol_version.as_u16(),
            ));
        }

        let mut response = acp::InitializeResponse::new(ProtocolVersion::V1)
            .agent_capabilities(acp::AgentCapabilities::new().load_session(true))
            .agent_info(acp::Implementation::new("kiteframe", crate::VERSION));
        response.meta = request.meta;
        serde_json::to_value(response)
            .map_err(|error| ProtocolError::InvalidPayload(error.to_string()))
    }

    pub fn decode_session(
        &self,
        method: &str,
        params: Value,
    ) -> Result<ApplicationCommand, ProtocolError> {
        match method {
            "session/new" => {
                let request: acp::NewSessionRequest = decode(params)?;
                ensure_empty_directories(&request.additional_directories)?;
                Ok(ApplicationCommand::NewSession(NewSession {
                    working_directory: path_string(&request.cwd)?,
                    mcp_servers: mcp_servers(request.mcp_servers)?,
                }))
            }
            "session/load" => {
                let request: acp::LoadSessionRequest = decode(params)?;
                ensure_empty_directories(&request.additional_directories)?;
                Ok(ApplicationCommand::ResumeSession(ResumeSession {
                    session_id: session_id(request.session_id)?,
                    working_directory: path_string(&request.cwd)?,
                    mcp_servers: mcp_servers(request.mcp_servers)?,
                }))
            }
            _ => Err(ProtocolError::UnsupportedMethod(method.to_owned())),
        }
    }

    pub fn decode_permission(
        &self,
        params: Value,
    ) -> Result<acp::RequestPermissionRequest, ProtocolError> {
        decode(params)
    }

    pub fn decode_extension(
        method: &str,
        params: Value,
    ) -> Result<ApplicationCommand, ProtocolError> {
        <Self as ProtocolAdapter>::decode_extension(&Self, method, params)
    }

    #[must_use]
    pub fn encode_error(error: &ProtocolError) -> agent_client_protocol::Error {
        super::types::encode_protocol_error(error)
    }
}

impl ProtocolAdapter for V1Adapter {
    fn decode_extension(
        &self,
        method: &str,
        params: Value,
    ) -> Result<ApplicationCommand, ProtocolError> {
        super::extension::decode_extension(method, params)
    }

    fn decode_permission_response(
        &self,
        result: Value,
        context: PermissionResponseContext,
    ) -> Result<ApplicationCommand, ProtocolError> {
        let response: acp::RequestPermissionResponse = decode(result)?;
        match response.outcome {
            acp::RequestPermissionOutcome::Selected(selected) => {
                context.resolve(selected.option_id.0.as_ref())
            }
            acp::RequestPermissionOutcome::Cancelled => Err(ProtocolError::PermissionCancelled),
            _ => Err(ProtocolError::InvalidPayload(
                "unsupported ACP permission outcome".to_owned(),
            )),
        }
    }

    fn encode_session_result(
        &self,
        method: &str,
        result: ApplicationResult,
    ) -> Result<Value, ProtocolError> {
        let response = match (method, result) {
            ("session/new", ApplicationResult::Session(session)) => {
                serde_json::to_value(acp::NewSessionResponse::new(acp::SessionId::new(
                    session.view.id.as_uuid().to_string(),
                )))
            }
            ("session/load", ApplicationResult::Session(_)) => {
                serde_json::to_value(acp::LoadSessionResponse::new())
            }
            _ => return Err(ProtocolError::UnexpectedResult(method.to_owned())),
        };
        response.map_err(|error| ProtocolError::InvalidPayload(error.to_string()))
    }

    fn encode_result(&self, result: ApplicationResult) -> Result<Value, ProtocolError> {
        encode_application_result(result)
    }
}

fn decode<T: serde::de::DeserializeOwned>(params: Value) -> Result<T, ProtocolError> {
    serde_json::from_value(params).map_err(|error| ProtocolError::InvalidPayload(error.to_string()))
}

fn session_id(id: acp::SessionId) -> Result<SessionId, ProtocolError> {
    uuid::Uuid::parse_str(&id.0)
        .map(SessionId::new)
        .map_err(|error| ProtocolError::InvalidPayload(error.to_string()))
}

fn path_string(path: &Path) -> Result<String, ProtocolError> {
    if !path.is_absolute() {
        return Err(ProtocolError::InvalidPayload(
            "working directory must be absolute".to_owned(),
        ));
    }
    path.to_str()
        .map(ToOwned::to_owned)
        .ok_or_else(|| ProtocolError::InvalidPayload("working directory is not UTF-8".to_owned()))
}

fn ensure_empty_directories(
    additional_directories: &[std::path::PathBuf],
) -> Result<(), ProtocolError> {
    if !additional_directories.is_empty() {
        return Err(ProtocolError::InvalidPayload(
            "additional directories are not supported".to_owned(),
        ));
    }
    Ok(())
}

fn mcp_servers(servers: Vec<acp::McpServer>) -> Result<Vec<McpServerConfig>, ProtocolError> {
    servers
        .into_iter()
        .map(|server| match server {
            acp::McpServer::Stdio(server) => Ok(McpServerConfig::Stdio {
                alias: server.name,
                program: server
                    .command
                    .to_str()
                    .map(ToOwned::to_owned)
                    .ok_or_else(|| {
                        ProtocolError::InvalidPayload("MCP command is not UTF-8".to_owned())
                    })?,
                args: server.args,
                env: server
                    .env
                    .into_iter()
                    .map(|entry| (entry.name, Secret::new(entry.value)))
                    .collect(),
            }),
            acp::McpServer::Http(server) => Ok(McpServerConfig::StreamableHttp {
                alias: server.name,
                url: server.url.parse().map_err(|error| {
                    ProtocolError::InvalidPayload(format!("invalid MCP URL: {error}"))
                })?,
                headers: server
                    .headers
                    .into_iter()
                    .map(|header| (header.name, Secret::new(header.value)))
                    .collect(),
            }),
            acp::McpServer::Sse(_) => Err(ProtocolError::InvalidPayload(
                "SSE MCP servers are not supported; use streamable HTTP".to_owned(),
            )),
            _ => Err(ProtocolError::InvalidPayload(
                "unsupported MCP server configuration".to_owned(),
            )),
        })
        .collect()
}
