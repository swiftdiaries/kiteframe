//! Agent Client Protocol (ACP) client over a child process's stdio.
//!
//! [`AcpStdioClient`] spawns an ACP agent with an explicit environment,
//! exchanges newline-delimited JSON-RPC frames with it, and bounds frame size,
//! pending requests, and shutdown time. It knows ACP's wire types and nothing
//! of Kiteframe's harness model; Kiteframe's ACP adapter maps between the two.

mod client;
mod command;

pub use client::{
    AcpError, AcpInbound, AcpPreparedRequest, AcpStdioClient, AgentCapabilities, ContentBlock,
    Implementation, InitializeResponse, McpCapabilities, NewSessionResponse, PermissionToolCall,
    PromptCapabilities, PromptResponse, RequestPermission, SessionNotification, SessionUpdate,
    StopReason, WirePermissionOption, canonical_request_id,
};
#[cfg(feature = "test-support")]
pub use client::{AcpTestBarrier, AcpTestBarrierPoint};
pub use command::{AcpCommand, AcpLimits};
