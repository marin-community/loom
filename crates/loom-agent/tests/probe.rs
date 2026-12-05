//! Live catalogue-probe tests against the ACP fixture adapters.
//!
//! The fixture binaries are built as part of the workspace (`acp-fixtures`);
//! these tests spawn them exactly as the reconcile path spawns a real
//! harness's adapter, so CI validates the crate-based probe without any live
//! harness credentials.

use loom_agent::acp::probe::{LiveSession, ProbeSession};
use loom_agent::catalog::selectors::{self, Selector};

mod common;

/// The fixture lists bare model ids and separate per-model options only when
/// the probe's `initialize` delivered cursor's `parameterizedModelPicker`
/// opt-in under `clientCapabilities._meta` — the same request shape the live
/// session sends. A regression that moves the opt-in (or drops the wrapper)
/// makes the fixture answer Cursor-style bundled ids and fails the exact
/// assertions below — the failure mode that broke live cursor launches in
/// session dn7snecj.
#[tokio::test]
#[serial_test::serial]
async fn a_probe_lists_models_and_reads_each_models_options() {
    let command = common::fixture_bin("acp-catalog-fixture");
    let mut session = LiveSession::open(&command, "cursor-agent", &[])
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
#[serial_test::serial]
async fn a_probe_reports_a_failing_model_without_dying() {
    let command = common::fixture_bin("acp-catalog-fixture");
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
#[serial_test::serial]
async fn a_hanging_adapter_hits_the_request_timeout() {
    let _restore = common::EnvRestore::set(&[("LOOM_ACP_REQUEST_TIMEOUT_MS", "200")]);
    let command = common::fixture_bin("acp-catalog-fixture");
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
}

/// A harness that does not opt into the parameterized picker — claude sends
/// no initialize `_meta` — gets Cursor's bundled shape: the model's defaults
/// ride the id in brackets and no separate per-model options exist. This is
/// the surface a shape-regressed probe would store in the catalogue, and the
/// ids the live session (which does opt in) would then reject.
#[tokio::test]
#[serial_test::serial]
async fn a_probe_without_the_parameterized_opt_in_sees_bundled_ids() {
    let command = common::fixture_bin("acp-catalog-fixture");
    let session = LiveSession::open(&command, "claude", &[])
        .await
        .expect("probe opens the fixture adapter");

    let ids: Vec<&str> = session
        .handshake()
        .models
        .iter()
        .map(|model| model.id.as_str())
        .collect();
    assert_eq!(
        ids,
        [
            "fixture-alpha[effort=low,fast=true]",
            "fixture-beta[effort=low,fast=true]",
            "fixture-gamma[fast=true]",
        ],
        "without the opt-in the fixture bundles each model's defaults into its id"
    );
}

/// Cursor persists `set_config_option` selections to its account config, so
/// the probe isolates the adapter's state in a throwaway directory. The
/// fixture models the persistence: a cursor-harness probe's fetch writes its
/// `cli-config.json` inside the probe's state dir, and a harness with no
/// isolation env (claude) redirects nothing.
#[tokio::test]
#[serial_test::serial]
async fn a_cursor_probe_keeps_adapter_state_out_of_the_operator_config() {
    let command = common::fixture_bin("acp-catalog-fixture");

    let mut cursor = LiveSession::open(&command, "cursor-agent", &[])
        .await
        .expect("the cursor probe opens");
    cursor
        .fetch_model("fixture-beta")
        .await
        .expect("the isolated fetch succeeds");
    let dir = cursor
        .state_dir()
        .expect("the cursor probe isolates its state");
    let written: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(dir.join("cli-config.json"))
            .expect("the fetch wrote cursor-style config into the probe state"),
    )
    .expect("the written config is JSON");
    assert_eq!(written["model"], "fixture-beta");

    let mut claude = LiveSession::open(&command, "claude", &[])
        .await
        .expect("the claude probe opens");
    claude
        .fetch_model("fixture-beta")
        .await
        .expect("the unisolated fetch succeeds");
    assert!(
        claude.state_dir().is_none(),
        "a harness with no probe env redirects no adapter state"
    );
}

/// An adapter that rate-limits back-to-back option reads is satisfied by a
/// harness that declares a probe pace (cursor-agent) and rejects an unpaced
/// one (claude) — the per-harness pacing the registry owns.
#[tokio::test]
#[serial_test::serial]
async fn a_paced_harness_satisfies_a_rate_limiting_adapter() {
    let command = format!(
        "ACP_FIXTURE_MIN_INTERVAL_MS=100 {}",
        common::fixture_bin("acp-catalog-fixture")
    );
    let mut paced = LiveSession::open(&command, "cursor-agent", &[])
        .await
        .expect("the paced probe opens");
    paced
        .fetch_model("fixture-alpha")
        .await
        .expect("the first paced fetch is allowed");
    paced
        .fetch_model("fixture-beta")
        .await
        .expect("the pace keeps fetches past the adapter's rate limit");

    let mut unpaced = LiveSession::open(&command, "claude", &[])
        .await
        .expect("the unpaced probe opens");
    unpaced
        .fetch_model("fixture-alpha")
        .await
        .expect("the first fetch is allowed");
    assert!(
        unpaced.fetch_model("fixture-beta").await.is_err(),
        "back-to-back fetches trip the adapter's rate limit"
    );
}

#[tokio::test]
#[serial_test::serial]
#[ignore = "live harness probe — set LOOM_LIVE_PROBE_CMD to an installed adapter command and run with --ignored"]
async fn a_live_harness_probe_lists_models() {
    let command = std::env::var("LOOM_LIVE_PROBE_CMD")
        .expect("LOOM_LIVE_PROBE_CMD names the adapter command");
    let mut session = LiveSession::open(&command, "opencode", &[])
        .await
        .expect("probe opens the live adapter");
    let handshake = session.handshake().clone();
    assert!(
        !handshake.models.is_empty(),
        "a signed-in harness lists models"
    );
    let first = &handshake.models[0];
    let options = session
        .fetch_model(&first.id)
        .await
        .expect("a live per-model fetch succeeds");
    assert!(!options.is_empty());
}
