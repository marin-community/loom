//! Smoke tests: each fixture binary answers one ACP `initialize` handshake.
//!
//! Besides proving the fixtures boot, this integration-test target is what
//! makes `cargo test --workspace` build the package's *plain* binaries at
//! `target/debug/<name>`: cargo links a package's bins whenever it has an
//! integration test to feed `CARGO_BIN_EXE_<name>`, and the loom-agent probe
//! and Testy suites locate the fixtures there. Without this target a bare
//! `cargo test` run — CI's test job — never produces them.

use std::process::Stdio;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;

/// Spawn `bin`, run one `initialize` round trip, and shut down cleanly.
///
/// The empty params object mirrors how loom's own probe opens a catalogue
/// session: the crate's `InitializeRequest` fills its defaults, and both
/// fixtures must answer it before any test steers their behavior.
async fn assert_handshake(bin: &str) {
    let mut child = Command::new(bin)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("the fixture binary spawns");
    let mut stdin = child.stdin.take().expect("the fixture answers on stdin");
    stdin
        .write_all(
            b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":1}}\n",
        )
        .await
        .expect("writing the initialize line");
    stdin.flush().await.expect("flushing the initialize line");

    let stdout = child.stdout.take().expect("the fixture writes to stdout");
    let mut lines = BufReader::new(stdout).lines();
    let answer = tokio::time::timeout(Duration::from_secs(10), lines.next_line())
        .await
        .expect("the fixture answers within 10s")
        .expect("the fixture keeps stdout open")
        .expect("the answer is one line");
    let value: serde_json::Value = serde_json::from_str(&answer).expect("the answer is JSON");
    assert_eq!(value["id"], 1, "the answer echoes the request id");
    assert!(
        value["result"].is_object(),
        "initialize answers with a result, not an error: {answer}"
    );

    // Clean EOF shutdown: drop stdin and the process must exit successful.
    drop(stdin);
    drop(lines);
    let status = tokio::time::timeout(Duration::from_secs(10), child.wait())
        .await
        .expect("the fixture exits within 10s of EOF")
        .expect("the child is reaped");
    assert!(
        status.success(),
        "the fixture exits cleanly on EOF: {status}"
    );
}

#[tokio::test]
async fn the_catalog_fixture_answers_initialize() {
    assert_handshake(env!("CARGO_BIN_EXE_acp-catalog-fixture")).await;
}

#[tokio::test]
async fn the_testy_fixture_answers_initialize() {
    assert_handshake(env!("CARGO_BIN_EXE_acp-testy")).await;
}
