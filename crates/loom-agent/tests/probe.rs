//! Live catalogue-probe tests against the ACP fixture adapters.
//!
//! The fixture binaries are built as part of the workspace (`acp-fixtures`);
//! these tests spawn them exactly as the reconcile path spawns a real
//! harness's adapter, so CI validates the crate-based probe without any live
//! harness credentials.

use loom_agent::acp::probe::{LiveSession, ProbeSession};
use loom_agent::catalog::selectors::{self, Selector};

/// Locate a built fixture binary in the workspace target directory.
fn fixture_bin(name: &str) -> String {
    let profile = if cfg!(debug_assertions) { "debug" } else { "release" };
    let path = match std::env::var("CARGO_TARGET_DIR") {
        Ok(dir) => std::path::PathBuf::from(dir).join(profile).join(name),
        Err(_) => std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target")
            .join(profile)
            .join(name),
    };
    assert!(
        path.exists(),
        "fixture binary {} not built; run `cargo build -p acp-fixtures`",
        path.display()
    );
    path.display().to_string()
}

#[tokio::test]
async fn a_probe_lists_models_and_reads_each_models_options() {
    let command = fixture_bin("acp-catalog-fixture");
    let mut session = LiveSession::open(&command, "claude", &[])
        .await
        .expect("probe opens the fixture adapter");

    let handshake = session.handshake().clone();
    assert_eq!(handshake.version, "0.2.0");
    let ids: Vec<&str> = handshake
        .models
        .iter()
        .map(|model| model.id.as_str())
        .collect();
    assert_eq!(
        ids,
        ["fixture-alpha", "fixture-beta", "fixture-gamma"],
        "the fixture's model table is what the probe lists"
    );

    let options = session
        .fetch_model("fixture-beta")
        .await
        .expect("per-model fetch succeeds");
    let normalized = selectors::normalize(&options);
    assert_eq!(
        normalized
            .effort
            .iter()
            .map(|choice| choice.id.as_str())
            .collect::<Vec<_>>(),
        ["low", "medium", "high"],
        "beta's per-model effort options come back from the adapter"
    );
    assert!(
        selectors::find(&options, Selector::Fast).is_some(),
        "the fixture advertises a fast toggle"
    );
}

#[tokio::test]
async fn a_probe_reports_a_failing_model_without_dying() {
    let command = fixture_bin("acp-catalog-fixture");
    let mut session = LiveSession::open(
        &format!("ACP_FIXTURE_FAIL_MODELS=fixture-beta {command}"),
        "claude",
        &[],
    )
    .await
    .expect("probe opens the fixture adapter");

    assert!(
        session.fetch_model("fixture-beta").await.is_err(),
        "a per-model failure surfaces as an error"
    );
    assert!(
        session.fetch_model("fixture-alpha").await.is_ok(),
        "the same session serves the next fetch"
    );
}

#[tokio::test]
async fn a_hanging_adapter_hits_the_request_timeout() {
    std::env::set_var("LOOM_ACP_REQUEST_TIMEOUT_MS", "200");
    let command = fixture_bin("acp-catalog-fixture");
    let start = std::time::Instant::now();
    let result = LiveSession::open(
        &format!("ACP_FIXTURE_HANG_METHOD=session/new {command}"),
        "claude",
        &[],
    )
    .await;
    assert!(result.is_err(), "a silent session/new fails the open");
    assert!(
        start.elapsed() < std::time::Duration::from_secs(15),
        "the per-call timeout bounds the failure, not a 30s hang"
    );
    std::env::remove_var("LOOM_ACP_REQUEST_TIMEOUT_MS");
}

#[tokio::test]
#[ignore = "live harness probe — set LOOM_LIVE_PROBE_CMD to an installed adapter command and run with --ignored"]
async fn a_live_harness_probe_lists_models() {
    let command = std::env::var("LOOM_LIVE_PROBE_CMD").expect("LOOM_LIVE_PROBE_CMD names the adapter command");
    let mut session = LiveSession::open(&command, "opencode", &[])
        .await
        .expect("probe opens the live adapter");
    let handshake = session.handshake().clone();
    assert!(!handshake.models.is_empty(), "a signed-in harness lists models");
    let first = &handshake.models[0];
    let options = session
        .fetch_model(&first.id)
        .await
        .expect("a live per-model fetch succeeds");
    assert!(!options.is_empty());
}
