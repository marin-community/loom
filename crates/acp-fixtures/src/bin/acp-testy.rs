//! The upstream Testy agent over stdio, as a spawnable binary.
//!
//! Mirrors `agent-client-protocol-test`'s own `testy` bin: the deterministic
//! agent used to validate ACP clients without a live harness. Loom's suites
//! spawn this process the same way they would spawn a real adapter.

use agent_client_protocol::{ConnectTo, Result};

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .init();

    agent_client_protocol_test::testy::v1::Testy::new()
        .connect_to(agent_client_protocol::Stdio::new())
        .await
}
