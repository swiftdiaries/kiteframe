//! Transports that carry ACP into the application: NDJSON over stdio, the ACP
//! SDK byte stream, and remote Streamable HTTP and WebSocket serving behind
//! bearer authentication.

mod acp;
mod admission;
mod auth;
mod connection;
mod dispatch;
mod ndjson;
mod permissions;
mod remote;
mod streamable_http;
mod websocket;

use crate::PrincipalId;

pub use acp::{AcpService, serve_acp_stream};
pub use auth::{
    AuthError, BearerAuthenticator, ConnectionAuthenticator, StaticBearerAuthenticator,
};
pub use connection::ProtocolConnection;
pub use ndjson::{NdjsonRequest, serve_ndjson};
pub use remote::RemoteService;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum TransportKind {
    Stdio,
    WebSocket,
    StreamableHttp,
}

#[derive(Clone, Debug)]
pub struct AuthenticatedConnection {
    pub principal: PrincipalId,
    pub transport: TransportKind,
}
