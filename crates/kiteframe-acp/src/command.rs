use std::ffi::OsString;
use std::path::PathBuf;
use std::time::Duration;

/// The ACP agent to spawn.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AcpCommand {
    pub program: PathBuf,
    pub args: Vec<OsString>,
    /// Which build of the agent `program` runs. The client never reads it;
    /// callers compare it with the revision they expect.
    pub source_revision: String,
}

/// Bounds on one ACP connection and on the caller's retries.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AcpLimits {
    /// Largest frame, in bytes, either side may send. A larger inbound frame
    /// fails the connection; a larger outbound one fails only the call that built it.
    pub max_frame_bytes: usize,
    /// How long shutdown waits for the agent to exit before killing it.
    pub shutdown_grace: Duration,
    /// How many connections a caller may try before a prompt is accepted.
    /// The client never reads it.
    pub max_pre_accept_attempts: u32,
}
