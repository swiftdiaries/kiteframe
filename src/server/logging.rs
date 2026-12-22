/// Installs the JSON stderr subscriber. A subscriber installed earlier, such
/// as a test's, is kept.
pub fn init_logging() {
    let _ = tracing_subscriber::fmt()
        .json()
        .with_writer(std::io::stderr)
        .with_env_filter("info,agent_client_protocol=off,agent_client_protocol_http=off")
        .try_init();
}
