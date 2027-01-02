//! Conformance tests for the crate-migrated ACP client against the upstream
//! reference agent: `agent-client-protocol-test`'s Testy, built as the
//! `acp-testy` fixture binary. The SDK validates clients with this same
//! deterministic agent, so a passing round trip here is the strongest signal
//! loom's client speaks v1 as the reference implementation expects — no live
//! harness, no credentials.
//!
//! Each surface the session stack uses rides the real crate connection paths:
//! the catalogue probe, the transient launch validation a custom agent's
//! create form runs, and the one-shot prompt (the relay, the bridge, and the
//! dispatch handler in between).

mod common;

use std::time::Duration;

use loom_agent::acp::probe::LiveSession;
use loom_agent::acp::{
    prompt_once, validate_launch, AcpLaunch, AcpPromptEffort, AcpPromptModel, NewOrLoad,
};
use loom_agent::backend::TransientSessionRegistry;

/// A fresh-session launch of the reference agent in `cwd`.
fn testy_launch(cwd: std::path::PathBuf) -> AcpLaunch {
    AcpLaunch {
        additional_directories: Vec::new(),
        adapter_cmd: common::fixture_bin("acp-testy"),
        cwd: cwd.clone(),
        env: vec![],
        env_clear: false,
        mcp_servers: vec![],
        new_or_load: NewOrLoad::New { cwd, meta: None },
        mode: None,
        initial_model: None,
        initial_effort: None,
        initial_fast: None,
        harness: String::new(),
        goal: None,
        setup_timeout: Duration::from_secs(10),
    }
}

#[tokio::test]
async fn the_probe_handshakes_with_the_reference_agent() {
    // Testy advertises a verbosity selector but no model control. A harness
    // with no model surface cannot be catalogued — the probe refuses it with
    // the modelless error rather than journaling an empty handshake, and the
    // picker stays raw-id-only for such an adapter.
    let error = match LiveSession::open(&common::fixture_bin("acp-testy"), "testy", &[]).await {
        Err(error) => error,
        Ok(_) => panic!("the reference agent advertises no model selector"),
    };
    assert!(
        error.to_string().contains("advertised no models"),
        "unexpected probe failure: {error}"
    );
}

/// The transient flows spawn a real relay supervisor, so isolate its sockets
/// in a throwaway home like the server integration fixtures do. A test binary
/// runs from `target/debug/deps`, so the sibling-`tapestry` resolution the
/// production launcher uses cannot find the supervisor — point at it
/// explicitly. A suite launched from inside a container session also inherits
/// `LOOM_RUNNER`, whose container placement refuses a temp-directory cwd.
fn isolated_home() -> tempfile::TempDir {
    let home = tempfile::tempdir().expect("isolated weaver home");
    std::env::set_var("WEAVER_HOME", home.path());
    std::env::set_var("WEAVER_TAPESTRY_BIN", common::workspace_bin("tapestry"));
    std::env::set_var("LOOM_RUNNER", "local");
    home
}

#[tokio::test]
#[serial_test::serial]
async fn launch_validation_accepts_the_reference_agent() {
    let _home = isolated_home();
    let db = loom_agent::db::connect_in_memory().await.unwrap();
    let registry = TransientSessionRegistry::default();
    let cwd = tempfile::tempdir().unwrap();
    validate_launch(
        &db,
        &registry,
        testy_launch(cwd.path().to_path_buf()),
        Duration::from_secs(30),
    )
    .await
    .expect("a fresh reference-agent session passes launch validation");
}

#[tokio::test]
#[serial_test::serial]
async fn a_one_shot_prompt_round_trips_with_the_reference_agent() {
    let _home = isolated_home();
    let db = loom_agent::db::connect_in_memory().await.unwrap();
    let registry = TransientSessionRegistry::default();
    let cwd = tempfile::tempdir().unwrap();
    let output = prompt_once(
        &db,
        &registry,
        testy_launch(cwd.path().to_path_buf()),
        "echo testy-conformance",
        AcpPromptModel::Default,
        AcpPromptEffort::Default,
        Duration::from_secs(30),
    )
    .await
    .expect("the transient relay session starts")
    .expect("the reference agent answers the echo scenario");
    assert!(
        output.text.contains("testy-conformance"),
        "the echoed prose arrived over the bridged connection: {output:?}"
    );
}

#[tokio::test]
#[serial_test::serial]
async fn a_cancelled_permission_round_trips_the_schema_shaped_payload() {
    let _home = isolated_home();
    let db = loom_agent::db::connect_in_memory().await.unwrap();
    let registry = TransientSessionRegistry::default();
    let cwd = tempfile::tempdir().unwrap();
    // The callbacks scenario raises `session/request_permission`, which the
    // transient handler cancels. The reference agent strict-deserializes the
    // response as RequestPermissionResponse — a flat, schema-less
    // {"outcome": "cancelled"} would kill the connection at that step. The
    // scenario then refuses at its elicitation stage (loom advertises no
    // elicitation capability), which is exactly how far a correctly
    // cancelled exchange gets.
    let error = prompt_once(
        &db,
        &registry,
        testy_launch(cwd.path().to_path_buf()),
        "callbacks",
        AcpPromptModel::Default,
        AcpPromptEffort::Default,
        Duration::from_secs(30),
    )
    .await
    .expect_err("the callbacks scenario ends at the elicitation refusal");
    assert!(
        format!("{error:#}").contains("client does not support form elicitation"),
        "the prompt must get past the cancelled permission exchange: {error:#}"
    );
}
