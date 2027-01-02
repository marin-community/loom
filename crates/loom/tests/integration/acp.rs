//! The loom ACP client end to end: a real relay supervisor runs the scripted
//! `fake-acp-agent.mjs`, and `loom::acp` drives it over JSON-RPC while the HTTP
//! `sessions.chat`, `sessions.prompt.create`, `sessions.permissions.answer`,
//! `sessions.config.set`, and `sessions.interrupt` operations exercise the same
//! session. The suite shares the server's `AppState` (its ACP registry is
//! `Arc`-shared), so `loom::acp::start`/`attach` register into the very
//! registry the operations read.

use std::path::Path;
use std::time::Duration;

use futures_util::StreamExt;
use serde_json::{json, Value};
use serial_test::serial;
use tokio::sync::broadcast;

use loom::acp::{self, AcpLaunch, AcpPromptEffort, AcpPromptModel, NewOrLoad, SseEvent};
use loom::backend;
use loom::session::{self as session_mod, NewSession};

use crate::fixtures::{branch_tag_value, TestServer};
use weaver_api::operations::sessions;

fn editable_text(chat: &Value) -> Option<&str> {
    chat["pending_inputs"]
        .as_array()?
        .iter()
        .find(|input| input["editable"] == true)?["text"]
        .as_str()
}

/// The relay command that launches the scripted fake ACP agent over stdio.
fn agent_cmd() -> String {
    crate::fixtures::fake_acp_agent_cmd()
}

/// Set an env var for the test's duration, restoring the prior value on drop.
struct EnvVarSet {
    name: &'static str,
    prev: Option<std::ffi::OsString>,
}
impl EnvVarSet {
    fn set(name: &'static str, value: &str) -> Self {
        let prev = std::env::var_os(name);
        std::env::set_var(name, value);
        Self { name, prev }
    }
}
impl Drop for EnvVarSet {
    fn drop(&mut self) {
        match &self.prev {
            Some(v) => std::env::set_var(self.name, v),
            None => std::env::remove_var(self.name),
        }
    }
}

/// Insert a fresh (branch, session) pair directly — the session row `acp::start`
/// binds a relay to. `term_session` doubles as the relay name.
async fn make_session(ts: &TestServer, id: &str) {
    make_session_of_kind(ts, id, "claude").await;
}

/// [`make_session`] for a named agent kind: the fresh task resolves its mode
/// vocabulary through this column, so tests of permission postures must pin
/// the harness they mean.
async fn make_session_of_kind(ts: &TestServer, id: &str, kind: &str) {
    let branch =
        weaver_core::branch::upsert(&ts.state.db, &ts.cwd(), &format!("weaver/{id}"), "main")
            .await
            .unwrap();
    session_mod::insert(
        &ts.state.db,
        &NewSession {
            id: id.to_string(),
            branch_id: branch.id,
            work_dir: ts.cwd(),
            term_session: format!("weaver-{id}"),
            agent_kind: kind.to_string(),
            model: String::new(),
            effort: String::new(),
            status: "running".to_string(),
            github_repo: None,
            parent_branch_id: None,
            managed_by: None,
            created_by: None,
            protocol: "acp".to_string(),
            origin: "user".to_string(),
            class: "interactive".to_string(),
            tracking_issue_id: None,
        },
    )
    .await
    .unwrap();
}

/// Bring up a fresh ACP session (relay + handshake + task) with the given launch
/// mode and optional goal.
pub(super) async fn start_new(ts: &TestServer, id: &str, mode: Option<&str>, goal: Option<&str>) {
    start_new_with_env(ts, id, mode, goal, vec![]).await;
}

/// [`start_new`] with an explicit agent kind on the session row: the fresh
/// task resolves its permission posture through this column, so tests of
/// mode vocabularies must pin the harness they mean.
async fn start_new_of_kind(
    ts: &TestServer,
    id: &str,
    mode: Option<&str>,
    goal: Option<&str>,
    kind: &str,
) {
    make_session_of_kind(ts, id, kind).await;
    let launch = fresh_launch(ts, mode, goal, vec![]);
    acp::start(&ts.state.acp_ctx(), id, launch)
        .await
        .expect("acp session starts");
}

async fn start_new_with_env(
    ts: &TestServer,
    id: &str,
    mode: Option<&str>,
    goal: Option<&str>,
    env: Vec<(String, String)>,
) {
    make_session(ts, id).await;
    let launch = fresh_launch(ts, mode, goal, env);
    acp::start(&ts.state.acp_ctx(), id, launch)
        .await
        .expect("acp session starts");
}

/// A fresh-session launch of the scripted fake adapter.
fn fresh_launch(
    ts: &TestServer,
    mode: Option<&str>,
    goal: Option<&str>,
    env: Vec<(String, String)>,
) -> AcpLaunch {
    let cwd = ts.repo_path().to_path_buf();
    AcpLaunch {
        additional_directories: Vec::new(),
        adapter_cmd: agent_cmd(),
        cwd: cwd.clone(),
        env,
        env_clear: false,
        mcp_servers: vec![],
        new_or_load: NewOrLoad::New { cwd, meta: None },
        mode: mode.map(str::to_string),
        initial_model: None,
        initial_effort: None,
        initial_fast: None,
        harness: String::new(),
        goal: goal.map(str::to_string),
        setup_timeout: Duration::from_secs(5),
    }
}

fn transient_launch(ts: &TestServer, env: Vec<(String, String)>) -> AcpLaunch {
    let cwd = ts.repo_path().to_path_buf();
    AcpLaunch {
        additional_directories: Vec::new(),
        adapter_cmd: agent_cmd(),
        cwd: cwd.clone(),
        env,
        env_clear: false,
        mcp_servers: vec![],
        new_or_load: NewOrLoad::New { cwd, meta: None },
        mode: None,
        initial_model: None,
        initial_effort: None,
        initial_fast: None,
        harness: String::new(),
        goal: None,
        setup_timeout: Duration::from_secs(5),
    }
}

/// A live adapter that withholds a setup response must not keep create/start
/// open forever or leave its detached relay behind.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn silent_setup_stage_times_out_and_cleans_provider_state() {
    let ts = TestServer::start().await;
    make_session(&ts, "acp-setup-timeout").await;
    let cwd = ts.repo_path().to_path_buf();
    let launch = AcpLaunch {
        additional_directories: Vec::new(),
        adapter_cmd: agent_cmd(),
        cwd: cwd.clone(),
        env: vec![(
            "FAKE_ACP_IGNORE_METHOD".to_string(),
            "session/new".to_string(),
        )],
        env_clear: false,
        mcp_servers: vec![],
        new_or_load: NewOrLoad::New { cwd, meta: None },
        mode: None,
        initial_model: None,
        initial_effort: None,
        initial_fast: None,
        harness: String::new(),
        goal: Some("say:never starts".to_string()),
        setup_timeout: Duration::from_millis(150),
    };

    let error = acp::start(&ts.state.acp_ctx(), "acp-setup-timeout", launch)
        .await
        .expect_err("silent session/new times out");
    assert!(error.to_string().contains("session/new"), "{error}");
    assert!(error.to_string().contains("timed out"), "{error}");
    let session = session_mod::get(&ts.state.db, "acp-setup-timeout")
        .await
        .unwrap()
        .unwrap();
    assert!(session.acp_session_id.is_none());
    assert_eq!(session.acp_ack_seq, 0);
    assert!(session.acp_inflight.is_none());
    assert!(session.current_mode.is_none());
    assert!(!ts.state.acp.is_live("acp-setup-timeout"));
    assert!(!backend::has_session(&session.term_session).await);
}

/// A setup request rejected while the adapter's location plugins are still
/// activating is retried in place instead of failing the session start.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn transient_setup_error_retries_until_the_adapter_is_ready() {
    let ts = TestServer::start().await;
    start_new_with_env(
        &ts,
        "acp-readiness-retry",
        None,
        None,
        vec![("FAKE_ACP_UNAVAILABLE_ATTEMPTS".to_string(), "1".to_string())],
    )
    .await;
    assert!(ts.state.acp.is_live("acp-readiness-retry"));
    ts.client
        .post(
            "/api/sessions/prompt/create",
            json!({ "text": "say:ready", "session": "acp-readiness-retry" }),
        )
        .await
        .unwrap();
    let chat = poll_chat(
        &ts,
        "acp-readiness-retry",
        Duration::from_secs(5),
        |blocks| {
            blocks.iter().any(|block| {
                block["kind"] == "agent_message" && block["payload"]["text"] == "ready"
            }) && blocks.iter().any(|block| {
                block["kind"] == "turn_end" && block["payload"]["stop_reason"] == "end_turn"
            })
        },
    )
    .await;
    assert!(!chat["blocks"].as_array().unwrap().is_empty());
}

/// An exhausted transient setup failure must not erase the loadable session id:
/// the next wake/adoption needs it to `session/load` instead of opening fresh
/// and re-sending the goal.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn transient_setup_failure_preserves_the_acp_session_id() {
    let ts = TestServer::start().await;
    make_session(&ts, "acp-readiness-keep").await;
    session_mod::set_acp(&ts.state.db, "acp-readiness-keep", "ses-existing")
        .await
        .unwrap();
    let cwd = ts.repo_path().to_path_buf();
    let launch = AcpLaunch {
        additional_directories: Vec::new(),
        adapter_cmd: agent_cmd(),
        cwd,
        env: vec![(
            "FAKE_ACP_UNAVAILABLE_ATTEMPTS".to_string(),
            "99".to_string(),
        )],
        env_clear: false,
        mcp_servers: vec![],
        new_or_load: NewOrLoad::Load {
            acp_session_id: "ses-existing".to_string(),
            meta: None,
        },
        mode: None,
        initial_model: None,
        initial_effort: None,
        initial_fast: None,
        harness: String::new(),
        goal: None,
        setup_timeout: Duration::from_millis(200),
    };
    let error = acp::start(&ts.state.acp_ctx(), "acp-readiness-keep", launch)
        .await
        .expect_err("an unavailable adapter still fails after the retries");
    assert!(error.to_string().contains("session/load"), "{error}");
    let session = session_mod::get(&ts.state.db, "acp-readiness-keep")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(session.acp_session_id.as_deref(), Some("ses-existing"));
    assert!(session.acp_inflight.is_none());
    assert!(!ts.state.acp.is_live("acp-readiness-keep"));
    assert!(!backend::has_session(&session.term_session).await);
}

#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn transient_prompt_uses_acp_and_cleans_its_relay() {
    let ts = TestServer::start().await;
    let before = backend::list_sessions().await.unwrap();

    let output = acp::prompt_once(
        &ts.state.db,
        ts.state.acp.transient_sessions(),
        transient_launch(&ts, vec![]),
        "say:summary",
        AcpPromptModel::Exact("fake-fast"),
        AcpPromptEffort::Exact("low"),
        Duration::from_secs(5),
    )
    .await
    .expect("transient ACP prompt succeeds")
    .expect("fake-fast is advertised");
    assert_eq!(output.text, "summary");
    assert_eq!(output.model.as_deref(), Some("fake-fast"));
    assert_eq!(backend::list_sessions().await.unwrap(), before);
}

#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disposable_launch_validation_rejects_unavailable_modes_and_cleans_its_relay() {
    let ts = TestServer::start().await;
    let before = backend::list_sessions().await.unwrap();
    let mut launch = transient_launch(
        &ts,
        vec![("FAKE_ACP_MODES".to_string(), "default,plan".to_string())],
    );
    launch.mode = Some("auto".to_string());
    launch.initial_model = Some("fake-deep".to_string());
    launch.initial_effort = Some("high".to_string());

    let error = acp::validate_launch(
        &ts.state.db,
        ts.state.acp.transient_sessions(),
        launch,
        Duration::from_secs(5),
    )
    .await
    .expect_err("the adapter does not advertise auto mode");
    assert!(
        error
            .to_string()
            .contains("launch mode 'auto' is not available"),
        "{error}"
    );
    assert!(error.to_string().contains("default, plan"), "{error}");

    let mut launch = transient_launch(&ts, vec![]);
    launch.initial_model = Some("claude-unavailable".to_string());
    let error = acp::validate_launch(
        &ts.state.db,
        ts.state.acp.transient_sessions(),
        launch,
        Duration::from_secs(5),
    )
    .await
    .expect_err("the adapter does not advertise the requested model");
    assert!(
        error
            .to_string()
            .contains("failed to select launch model 'claude-unavailable'"),
        "{error}"
    );
    assert!(
        error.to_string().contains("fake-fast, fake-deep"),
        "{error}"
    );
    assert_eq!(backend::list_sessions().await.unwrap(), before);
}

#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disposable_launch_validation_reports_advertised_model_selection_failure() {
    let ts = TestServer::start().await;
    let before = backend::list_sessions().await.unwrap();
    let cause = "provider connection closed while selecting model";
    let mut launch = transient_launch(
        &ts,
        vec![("FAKE_ACP_CONFIG_ERROR".to_string(), cause.to_string())],
    );
    launch.initial_model = Some("fake-deep".to_string());

    let error = acp::validate_launch(
        &ts.state.db,
        ts.state.acp.transient_sessions(),
        launch,
        Duration::from_secs(5),
    )
    .await
    .expect_err("selecting an advertised model can still fail");
    let message = error.to_string();
    // Preserve the actual adapter failure instead of diagnosing model availability.
    assert!(message.contains(cause), "{message}");
    assert!(message.contains("session/set_config_option"), "{message}");
    assert!(message.contains("fake-deep"), "{message}");
    assert!(!message.contains("not available"), "{message}");
    assert_eq!(backend::list_sessions().await.unwrap(), before);
}

#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn transient_prompt_failures_fall_back_without_leaking_relays() {
    let ts = TestServer::start().await;
    let before = backend::list_sessions().await.unwrap();

    let missing_model = acp::prompt_once(
        &ts.state.db,
        ts.state.acp.transient_sessions(),
        transient_launch(&ts, vec![]),
        "say:unused",
        AcpPromptModel::FirstContaining(&["haiku", "luna"]),
        AcpPromptEffort::Prefer("low"),
        Duration::from_secs(5),
    )
    .await
    .unwrap();
    assert!(missing_model.is_none());

    let missing_effort = acp::prompt_once(
        &ts.state.db,
        ts.state.acp.transient_sessions(),
        transient_launch(&ts, vec![]),
        "say:unused",
        AcpPromptModel::Exact("fake-fast"),
        AcpPromptEffort::Exact("ultra"),
        Duration::from_secs(5),
    )
    .await
    .unwrap();
    assert!(missing_effort.is_none());

    let empty = acp::prompt_once(
        &ts.state.db,
        ts.state.acp.transient_sessions(),
        transient_launch(&ts, vec![]),
        "think:not returned",
        AcpPromptModel::Exact("fake-fast"),
        AcpPromptEffort::Exact("low"),
        Duration::from_secs(5),
    )
    .await
    .unwrap();
    assert!(empty.is_none());

    let oversized = acp::prompt_once(
        &ts.state.db,
        ts.state.acp.transient_sessions(),
        transient_launch(&ts, vec![]),
        &format!("say:{}", "x".repeat(33 * 1024)),
        AcpPromptModel::Exact("fake-fast"),
        AcpPromptEffort::Exact("low"),
        Duration::from_secs(5),
    )
    .await
    .unwrap();
    assert!(oversized.is_none());

    let cancelled = acp::prompt_once(
        &ts.state.db,
        ts.state.acp.transient_sessions(),
        transient_launch(&ts, vec![]),
        "permission:file.txt",
        AcpPromptModel::Exact("fake-fast"),
        AcpPromptEffort::Exact("low"),
        Duration::from_secs(5),
    )
    .await
    .unwrap();
    assert!(cancelled.is_none());

    let timeout = acp::prompt_once(
        &ts.state.db,
        ts.state.acp.transient_sessions(),
        transient_launch(
            &ts,
            vec![(
                "FAKE_ACP_IGNORE_METHOD".to_string(),
                "session/prompt".to_string(),
            )],
        ),
        "say:late",
        AcpPromptModel::Exact("fake-fast"),
        AcpPromptEffort::Exact("low"),
        Duration::from_millis(100),
    )
    .await
    .expect_err("silent prompt times out");
    assert!(timeout.to_string().contains("timed out"), "{timeout}");

    assert_eq!(backend::list_sessions().await.unwrap(), before);
}

/// Collect broadcast SSE events until `until` matches one (or the timeout).
async fn drain_events(
    rx: &mut broadcast::Receiver<SseEvent>,
    timeout: Duration,
    until: impl Fn(&SseEvent) -> bool,
) -> Vec<SseEvent> {
    let deadline = tokio::time::Instant::now() + timeout;
    let mut out = Vec::new();
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        match tokio::time::timeout(remaining, rx.recv()).await {
            Ok(Ok(ev)) => {
                let stop = until(&ev);
                out.push(ev);
                if stop {
                    break;
                }
            }
            Ok(Err(broadcast::error::RecvError::Lagged(_))) => {}
            Ok(Err(_)) => break,
            Err(_) => break,
        }
    }
    out
}

/// Poll `sessions.chat` until `pred` accepts the block list, returning the chat body.
async fn poll_chat(
    ts: &TestServer,
    id: &str,
    timeout: Duration,
    pred: impl Fn(&[Value]) -> bool,
) -> Value {
    poll_chat_state(ts, id, timeout, |chat| {
        let empty = vec![];
        pred(chat["blocks"].as_array().unwrap_or(&empty))
    })
    .await
}

/// Poll `sessions.chat` until `pred` accepts the whole snapshot.
async fn poll_chat_state(
    ts: &TestServer,
    id: &str,
    timeout: Duration,
    pred: impl Fn(&Value) -> bool,
) -> Value {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let chat = ts
            .client
            .post("/api/sessions/chat", json!({ "session": id }))
            .await
            .unwrap();
        if pred(&chat) {
            return chat;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!("chat never satisfied the predicate; last: {chat}");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn kinds(blocks: &[Value]) -> Vec<String> {
    blocks
        .iter()
        .map(|b| b["kind"].as_str().unwrap_or("").to_string())
        .collect()
}

fn count_kind(blocks: &[Value], kind: &str) -> usize {
    blocks.iter().filter(|b| b["kind"] == kind).count()
}

async fn poll_metadata(ts: &TestServer, id: &str, timeout: Duration) -> Value {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let chat = ts
            .client
            .post("/api/sessions/chat", json!({ "session": id }))
            .await
            .unwrap();
        if chat["metadata"]["commands"]
            .as_array()
            .is_some_and(|commands| !commands.is_empty())
        {
            return chat["metadata"].clone();
        }
        if tokio::time::Instant::now() >= deadline {
            panic!("ACP metadata was never advertised; last: {chat}");
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// The adapter owns command discovery and live permission/model/reasoning
/// controls. The `sessions.chat` snapshot exposes the initial state, a config write
/// waits for the ACP response, and the refreshed full option set is returned
/// and broadcast over SSE.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn composer_metadata_and_config_options_round_trip() {
    let ts = TestServer::start().await;
    start_new(&ts, "acp-meta", None, None).await;

    let metadata = poll_metadata(&ts, "acp-meta", Duration::from_secs(5)).await;
    let commands = metadata["commands"].as_array().unwrap();
    assert!(commands.iter().any(|command| command["name"] == "resume"));
    assert!(commands.iter().any(|command| {
        command["name"] == "review" && command["input"]["hint"] == "instructions"
    }));
    let options = metadata["config_options"].as_array().unwrap();
    assert!(options
        .iter()
        .any(|option| { option["id"] == "model" && option["currentValue"] == "fake-fast" }));
    assert!(options.iter().any(|option| {
        option["category"] == "thought_level" && option["currentValue"] == "medium"
    }));
    assert!(options
        .iter()
        .any(|option| { option["category"] == "mode" && option["currentValue"] == "default" }));
    assert!(options
        .iter()
        .any(|option| { option["id"] == "fast-mode" && option["currentValue"] == false }));

    let mut rx = ts
        .state
        .acp
        .get("acp-meta")
        .expect("task registered")
        .subscribe();
    let changed = ts
        .client
        .post(
            "/api/sessions/config/set",
            json!({ "config_id": "model", "value": "fake-deep", "session": "acp-meta" }),
        )
        .await
        .expect("model config changes");
    assert_eq!(changed["value"], "fake-deep");
    assert!(changed["metadata"]["config_options"]
        .as_array()
        .unwrap()
        .iter()
        .any(|option| option["id"] == "model" && option["currentValue"] == "fake-deep"));

    let events = drain_events(&mut rx, Duration::from_secs(5), |event| {
        event.event == "metadata"
            && event.data["config_options"]
                .as_array()
                .is_some_and(|options| {
                    options.iter().any(|option| {
                        option["id"] == "model" && option["currentValue"] == "fake-deep"
                    })
                })
    })
    .await;
    assert!(
        events.iter().any(|event| event.event == "metadata"),
        "the refreshed option set was broadcast: {events:?}"
    );

    let changed = ts
        .client
        .post(
            "/api/sessions/config/set",
            json!({ "config_id": "mode", "value": "acceptEdits", "session": "acp-meta" }),
        )
        .await
        .expect("permission posture changes");
    assert!(changed["metadata"]["config_options"]
        .as_array()
        .unwrap()
        .iter()
        .any(|option| option["id"] == "mode" && option["currentValue"] == "acceptEdits"));
    let session = session_mod::get(&ts.state.db, "acp-meta")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(session.current_mode.as_deref(), Some("acceptEdits"));

    let changed = ts
        .client
        .post(
            "/api/sessions/config/set",
            json!({ "config_id": "fast-mode", "value": true, "session": "acp-meta" }),
        )
        .await
        .expect("boolean config changes");
    assert_eq!(changed["value"], true);
}

/// Composer controls belong to the durable conversation, not only the live
/// ACP task. A provider that exits after an account/resource error must leave
/// its last model, effort, command, and config snapshot inspectable.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn composer_metadata_survives_live_task_loss() {
    let ts = TestServer::start().await;
    start_new(&ts, "acp-durable-metadata", None, None).await;
    poll_metadata(&ts, "acp-durable-metadata", Duration::from_secs(5)).await;

    ts.client
        .post(
            "/api/sessions/config/set",
            json!({
                "config_id": "model",
                "value": "fake-deep",
                "session": "acp-durable-metadata"
            }),
        )
        .await
        .expect("model config changes");
    ts.client
        .post(
            "/api/sessions/config/set",
            json!({
                "config_id": "thought_level",
                "value": "high",
                "session": "acp-durable-metadata"
            }),
        )
        .await
        .expect("effort config changes");

    assert!(ts.state.acp.stop("acp-durable-metadata"));
    let chat = ts
        .client
        .post(
            "/api/sessions/chat",
            json!({ "session": "acp-durable-metadata" }),
        )
        .await
        .expect("durable chat remains available");
    let options = chat["metadata"]["config_options"].as_array().unwrap();
    assert!(options
        .iter()
        .any(|option| option["id"] == "model" && option["currentValue"] == "fake-deep"));
    assert!(options.iter().any(|option| {
        option["category"] == "thought_level" && option["currentValue"] == "high"
    }));
    assert!(!chat["metadata"]["commands"].as_array().unwrap().is_empty());

    // A Loom restart re-attaches to the surviving relay without another ACP
    // handshake. The new live handle must start with the durable snapshot
    // instead of masking it with an empty in-memory value.
    acp::attach(&ts.state.acp_ctx(), "acp-durable-metadata")
        .await
        .expect("relay re-attaches");
    let attached = ts
        .client
        .post(
            "/api/sessions/chat",
            json!({ "session": "acp-durable-metadata" }),
        )
        .await
        .expect("re-attached chat remains available");
    let attached_options = attached["metadata"]["config_options"].as_array().unwrap();
    assert!(attached_options
        .iter()
        .any(|option| option["id"] == "model" && option["currentValue"] == "fake-deep"));
    assert!(attached_options.iter().any(|option| {
        option["category"] == "thought_level" && option["currentValue"] == "high"
    }));
}

/// Launch selectors can already be active in the underlying runtime while an
/// adapter's initial configOptions still reflect its own defaults. The
/// handshake reconciles both selectors through ACP before exposing metadata.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn launch_model_and_effort_replace_adapter_config_defaults() {
    let ts = TestServer::start().await;
    make_session(&ts, "acp-launch-config").await;
    let cwd = ts.repo_path().to_path_buf();
    let launch = AcpLaunch {
        additional_directories: Vec::new(),
        adapter_cmd: agent_cmd(),
        cwd: cwd.clone(),
        env: vec![],
        env_clear: false,
        mcp_servers: vec![],
        new_or_load: NewOrLoad::New { cwd, meta: None },
        mode: None,
        initial_model: Some("fake-deep".to_string()),
        initial_effort: Some("high".to_string()),
        initial_fast: None,
        harness: String::new(),
        goal: None,
        setup_timeout: Duration::from_secs(5),
    };
    acp::start(&ts.state.acp_ctx(), "acp-launch-config", launch)
        .await
        .expect("acp session starts");

    let metadata = poll_metadata(&ts, "acp-launch-config", Duration::from_secs(5)).await;
    let options = metadata["config_options"].as_array().unwrap();
    assert!(options
        .iter()
        .any(|option| option["id"] == "model" && option["currentValue"] == "fake-deep"));
    assert!(options.iter().any(|option| {
        option["category"] == "thought_level" && option["currentValue"] == "high"
    }));
}

/// A loaded ACP conversation owns its restored live selectors. Launch-time
/// defaults must not overwrite model or effort choices made before restart.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn load_preserves_adapter_restored_model_and_effort() {
    let ts = TestServer::start().await;
    make_session(&ts, "acp-load-config").await;
    let cwd = ts.repo_path().to_path_buf();
    let launch = AcpLaunch {
        additional_directories: Vec::new(),
        adapter_cmd: agent_cmd(),
        cwd: cwd.clone(),
        env: vec![],
        env_clear: false,
        mcp_servers: vec![],
        new_or_load: NewOrLoad::Load {
            acp_session_id: "fake-loaded".to_string(),
            meta: None,
        },
        mode: None,
        initial_model: None,
        initial_effort: None,
        initial_fast: None,
        harness: String::new(),
        goal: None,
        setup_timeout: Duration::from_secs(5),
    };
    acp::start(&ts.state.acp_ctx(), "acp-load-config", launch)
        .await
        .expect("acp session loads");

    let metadata = poll_metadata(&ts, "acp-load-config", Duration::from_secs(5)).await;
    let options = metadata["config_options"].as_array().unwrap();
    assert!(options
        .iter()
        .any(|option| option["id"] == "model" && option["currentValue"] == "fake-fast"));
    assert!(options.iter().any(|option| {
        option["category"] == "thought_level" && option["currentValue"] == "medium"
    }));
}

/// A cursor session's wake re-opens the adapter on the *account* default —
/// whatever the account config last recorded, which the catalogue probe keeps
/// steering — not on the session's last live choice. The load launch must
/// re-apply the last acknowledged model, or every post-restart cursor session
/// drifts to a model nobody chose for it (the composer chip and the session
/// row disagreeing).
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cursor_load_reapplies_the_persisted_model_over_the_adapter_default() {
    let ts = TestServer::start().await;
    make_session_of_kind(&ts, "acp-cursor-load-reapply", "cursor-agent").await;
    // The last acknowledged composer metadata: the session sat on fake-deep
    // while the restarted adapter would restore its own default, fake-fast.
    let persisted = serde_json::json!({
        "config_options": [
            {
                "id": "model",
                "name": "Model",
                "category": "model",
                "type": "select",
                "currentValue": "fake-deep",
                "options": [],
            }
        ],
    });
    session_mod::set_acp_metadata(
        &ts.state.db,
        "acp-cursor-load-reapply",
        &persisted.to_string(),
    )
    .await
    .unwrap();
    let cwd = ts.repo_path().to_path_buf();
    let launch = AcpLaunch {
        additional_directories: Vec::new(),
        adapter_cmd: agent_cmd(),
        cwd: cwd.clone(),
        env: vec![],
        env_clear: false,
        mcp_servers: vec![],
        new_or_load: NewOrLoad::Load {
            acp_session_id: "fake-loaded".to_string(),
            meta: None,
        },
        mode: None,
        initial_model: None,
        initial_effort: None,
        initial_fast: None,
        harness: "cursor-agent".to_string(),
        goal: None,
        setup_timeout: Duration::from_secs(5),
    };
    acp::start(&ts.state.acp_ctx(), "acp-cursor-load-reapply", launch)
        .await
        .expect("the cursor session loads");

    let metadata = poll_metadata(&ts, "acp-cursor-load-reapply", Duration::from_secs(5)).await;
    let options = metadata["config_options"].as_array().unwrap();
    assert!(
        options
            .iter()
            .any(|option| option["id"] == "model" && option["currentValue"] == "fake-deep"),
        "the load re-applies the session's model instead of the adapter default: {options:?}"
    );
}

/// 1. New session end to end: prompt → journal has user_message + agent_message +
///    turn_end; SSE delivered delta + block + turn events.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn new_session_end_to_end() {
    let ts = TestServer::start().await;
    start_new(&ts, "acp-e2e", None, None).await;

    // Subscribe before prompting so no event is missed.
    let mut rx = ts
        .state
        .acp
        .get("acp-e2e")
        .expect("task registered")
        .subscribe();

    let res = ts
        .client
        .post(
            "/api/sessions/prompt/create",
            json!({ "text": "say:hello", "session": "acp-e2e" }),
        )
        .await
        .unwrap();
    assert_eq!(res["queued"], false, "an idle session dispatches at once");
    assert_eq!(res["turn"], 0);

    let events = drain_events(&mut rx, Duration::from_secs(10), |e| {
        e.event == "turn" && e.data["state"] == "ended"
    })
    .await;

    let sending = events
        .iter()
        .position(|e| e.event == "queue" && e.data["pending_inputs"][0]["state"] == "delivering")
        .expect("claimed input is announced before its turn starts");
    let opening = events
        .iter()
        .position(|e| e.event == "block" && e.data["kind"] == "user_message")
        .expect("the user_message block");
    assert!(sending < opening);

    assert!(
        events
            .iter()
            .any(|e| e.event == "turn" && e.data["state"] == "started"),
        "a turn-started event"
    );
    assert!(
        events
            .iter()
            .any(|e| e.event == "delta" && e.data["kind"] == "agent_message"),
        "an agent_message delta streamed"
    );
    assert!(
        events.iter().any(|e| e.event == "block"
            && e.data["kind"] == "agent_message"
            && e.data["payload"]["text"] == "hello"),
        "a consolidated agent_message block"
    );
    assert!(
        events
            .iter()
            .any(|e| e.event == "block" && e.data["kind"] == "user_message"),
        "the user_message block"
    );
    assert!(
        events.iter().any(|e| e.event == "turn"
            && e.data["state"] == "ended"
            && e.data["stop_reason"] == "end_turn"),
        "a turn-ended event with end_turn"
    );

    let chat = ts
        .client
        .post("/api/sessions/chat", json!({ "session": "acp-e2e" }))
        .await
        .unwrap();
    let blocks = chat["blocks"].as_array().unwrap();
    let ks = kinds(blocks);
    assert!(ks.contains(&"user_message".to_string()));
    assert!(ks.contains(&"agent_message".to_string()));
    assert!(ks.contains(&"turn_end".to_string()));
    assert_eq!(
        chat["live_turn"],
        Value::Null,
        "turn ended, nothing in flight"
    );

    // The SessionView exposes the ACP fields.
    let view = ts
        .client
        .post("/api/sessions/get", json!({ "session": "acp-e2e" }))
        .await
        .unwrap();
    assert_eq!(view["protocol"], "acp");
    assert!(view["acp_session_id"]
        .as_str()
        .unwrap()
        .starts_with("fake-session-"));
}

#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tool_updates_do_not_split_streaming_prose() {
    let ts = TestServer::start().await;
    start_new(&ts, "acp-tool-interleave", None, None).await;
    let mut rx = ts.state.acp.get("acp-tool-interleave").unwrap().subscribe();

    ts.client
        .post(
            "/api/sessions/prompt/create",
            json!({ "text": "tool-update-between-chunks", "session": "acp-tool-interleave" }),
        )
        .await
        .unwrap();
    drain_events(&mut rx, Duration::from_secs(10), |e| {
        e.event == "turn" && e.data["state"] == "ended"
    })
    .await;

    let chat = ts
        .client
        .post(
            "/api/sessions/chat",
            json!({ "session": "acp-tool-interleave" }),
        )
        .await
        .unwrap();
    let blocks = chat["blocks"].as_array().unwrap();
    let messages: Vec<&Value> = blocks
        .iter()
        .filter(|block| block["kind"] == "agent_message")
        .collect();
    assert_eq!(messages.len(), 1, "tool updates are not prose boundaries");
    assert_eq!(messages[0]["payload"]["text"], "Rerunning");
    assert_eq!(count_kind(blocks, "tool_call"), 1);
}

#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn first_tool_update_still_marks_a_prose_boundary() {
    let ts = TestServer::start().await;
    start_new(&ts, "acp-tool-update-first", None, None).await;
    let mut rx = ts
        .state
        .acp
        .get("acp-tool-update-first")
        .unwrap()
        .subscribe();

    ts.client
        .post(
            "/api/sessions/prompt/create",
            json!({ "text": "tool-update-without-start", "session": "acp-tool-update-first" }),
        )
        .await
        .unwrap();
    drain_events(&mut rx, Duration::from_secs(10), |e| {
        e.event == "turn" && e.data["state"] == "ended"
    })
    .await;

    let chat = ts
        .client
        .post(
            "/api/sessions/chat",
            json!({ "session": "acp-tool-update-first" }),
        )
        .await
        .unwrap();
    let messages: Vec<&Value> = chat["blocks"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|block| block["kind"] == "agent_message")
        .collect();
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0]["payload"]["text"], "before");
    assert_eq!(messages[1]["payload"]["text"], "after");
}

#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interleaved_thought_deltas_do_not_split_prose() {
    let ts = TestServer::start().await;
    start_new(&ts, "acp-thought-interleave", None, None).await;
    let mut rx = ts
        .state
        .acp
        .get("acp-thought-interleave")
        .unwrap()
        .subscribe();

    ts.client
        .post(
            "/api/sessions/prompt/create",
            json!({ "text": "thought-between-chunks", "session": "acp-thought-interleave" }),
        )
        .await
        .unwrap();
    drain_events(&mut rx, Duration::from_secs(10), |e| {
        e.event == "turn" && e.data["state"] == "ended"
    })
    .await;

    let chat = ts
        .client
        .post(
            "/api/sessions/chat",
            json!({ "session": "acp-thought-interleave" }),
        )
        .await
        .unwrap();
    let blocks = chat["blocks"].as_array().unwrap();
    let messages: Vec<&Value> = blocks
        .iter()
        .filter(|block| block["kind"] == "agent_message")
        .collect();
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0]["payload"]["text"], "Rerunning");
    assert_eq!(count_kind(blocks, "thought"), 1);
}

#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_subscription_replays_uncommitted_prose() {
    let ts = TestServer::start().await;
    start_new(&ts, "acp-live-snapshot", None, None).await;
    let handle = ts.state.acp.get("acp-live-snapshot").unwrap();
    let mut rx = handle.subscribe();
    handle
        .prompt(
            "think:checking|say:already answered|wait:30000".to_string(),
            None,
            vec![],
        )
        .await
        .unwrap();
    let events = drain_events(&mut rx, Duration::from_secs(10), |event| {
        event.event == "delta" && event.data["text"] == "answered"
    })
    .await;
    assert!(events.iter().any(|event| event.data["text"] == "answered"));

    let mut subscription = handle.subscribe_with_snapshot().await.unwrap();
    assert_eq!(subscription.snapshot.event, "snapshot");
    assert_eq!(subscription.snapshot.data["live_turn"], 0);
    assert_eq!(
        subscription.snapshot.data["deltas"],
        json!([
            {"turn": 0, "kind": "agent_message", "text": "already answered"},
            {"turn": 0, "kind": "thought", "text": "checking"},
        ])
    );
    let (journal, _) = loom::chat::list_page(&ts.state.db, "acp-live-snapshot", None, 20)
        .await
        .unwrap();
    assert!(!journal.iter().any(|block| block.kind == "agent_message"));

    handle.cancel().await.unwrap();
    let tail = drain_events(&mut subscription.events, Duration::from_secs(10), |event| {
        event.event == "turn" && event.data["state"] == "ended"
    })
    .await;
    assert_eq!(
        tail.iter().filter(|event| event.event == "delta").count(),
        0
    );
    assert!(
        tail.iter()
            .any(|event| event.event == "block"
                && event.data["payload"]["text"] == "already answered")
    );
    let idle = handle.subscribe_with_snapshot().await.unwrap();
    assert_eq!(idle.snapshot.data["live_turn"], Value::Null);
    assert_eq!(idle.snapshot.data["deltas"], json!([]));

    handle
        .prompt("toolwait:30000:checks running".to_string(), None, vec![])
        .await
        .unwrap();
    drain_events(&mut rx, Duration::from_secs(10), |event| {
        event.event == "tool" && event.data["title"] == "checks running"
    })
    .await;
    let working = handle.subscribe_with_snapshot().await.unwrap();
    assert_eq!(working.snapshot.data["tools"][0]["title"], "checks running");
    assert_eq!(working.snapshot.data["tools"][0]["status"], "in_progress");
    handle.cancel().await.unwrap();
}

/// 1b. The `sessions.chat.stream` operation streams the same events over SSE.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn chat_stream_route_delivers_sse() {
    let ts = TestServer::start().await;
    start_new(&ts, "acp-sse", None, None).await;

    // Opening the stream subscribes the broadcast before we prompt.
    let url = format!(
        "http://{}/api/sessions/chat/stream?session=acp-sse",
        ts.addr
    );
    let resp = reqwest::Client::new().get(&url).send().await.unwrap();
    assert!(resp.status().is_success());

    ts.client
        .post(
            "/api/sessions/prompt/create",
            json!({ "text": "say:streamed", "session": "acp-sse" }),
        )
        .await
        .unwrap();

    let mut stream = resp.bytes_stream();
    let mut body = String::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while tokio::time::Instant::now() < deadline {
        let remaining = deadline - tokio::time::Instant::now();
        match tokio::time::timeout(remaining, stream.next()).await {
            Ok(Some(Ok(chunk))) => {
                body.push_str(&String::from_utf8_lossy(&chunk));
                if body.contains("\"state\":\"ended\"") {
                    break;
                }
            }
            _ => break,
        }
    }
    assert!(
        body.contains("event: turn"),
        "stream carried turn events: {body}"
    );
    assert!(
        body.contains("event: block"),
        "stream carried block events: {body}"
    );
    assert!(
        body.contains("event: delta"),
        "stream carried delta events: {body}"
    );
}

/// 1c. claude-agent-acp can finish the owning prompt, then autonomously resume
/// when a background task completes. That continuation has no prompt response;
/// its cost-bearing task-notification usage update is the only terminal
/// boundary. The final prose must become durable immediately and must not ride
/// the next user's first tool/message boundary into the next turn.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn claude_task_notification_flushes_autonomous_prose() {
    let ts = TestServer::start().await;
    start_new(&ts, "acp-task-notification", None, None).await;
    let mut rx = ts
        .state
        .acp
        .get("acp-task-notification")
        .unwrap()
        .subscribe();

    ts.client
        .post(
            "/api/sessions/prompt/create",
            json!({
                "text": "task-notification:100:background finished",
                "session": "acp-task-notification"
            }),
        )
        .await
        .unwrap();

    let saw_background_block = std::cell::Cell::new(false);
    let events = drain_events(&mut rx, Duration::from_secs(5), |event| {
        if event.event == "block"
            && event.data["turn"] == 0
            && event.data["kind"] == "agent_message"
            && event.data["payload"]["text"] == "background finished"
        {
            saw_background_block.set(true);
        }
        saw_background_block.get()
            && event.event == "turn"
            && event.data["turn"] == 0
            && event.data["state"] == "ended"
    })
    .await;
    assert!(events.iter().any(|event| {
        event.event == "block"
            && event.data["turn"] == 0
            && event.data["kind"] == "agent_message"
            && event.data["payload"]["text"] == "background finished"
    }));

    let chat = poll_chat_state(
        &ts,
        "acp-task-notification",
        Duration::from_secs(5),
        |chat| {
            chat["live_turn"].is_null()
                && chat["blocks"].as_array().unwrap().iter().any(|block| {
                    block["turn"] == 0
                        && block["kind"] == "agent_message"
                        && block["payload"]["text"] == "background finished"
                })
        },
    )
    .await;
    assert_eq!(
        count_kind(chat["blocks"].as_array().unwrap(), "turn_end"),
        1,
        "the task-notification settles the existing turn without duplicating its durable end"
    );

    ts.client
        .post(
            "/api/sessions/prompt/create",
            json!({ "text": "say:next turn", "session": "acp-task-notification" }),
        )
        .await
        .unwrap();
    let chat = poll_chat(
        &ts,
        "acp-task-notification",
        Duration::from_secs(5),
        |blocks| {
            blocks.iter().any(|block| {
                block["turn"] == 1
                    && block["kind"] == "agent_message"
                    && block["payload"]["text"] == "next turn"
            })
        },
    )
    .await;
    assert!(chat["blocks"].as_array().unwrap().iter().any(|block| {
        block["turn"] == 0
            && block["kind"] == "agent_message"
            && block["payload"]["text"] == "background finished"
    }));
}

/// 2. Tool call: a live `tool` SSE, then one journaled `tool_call` block at a
///    terminal status carrying the diff content.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tool_call_live_then_journaled() {
    let ts = TestServer::start().await;
    start_new(&ts, "acp-tool", None, None).await;
    let mut rx = ts.state.acp.get("acp-tool").unwrap().subscribe();

    ts.client
        .post(
            "/api/sessions/prompt/create",
            json!({ "text": "tool:edit", "session": "acp-tool" }),
        )
        .await
        .unwrap();

    let events = drain_events(&mut rx, Duration::from_secs(10), |e| {
        e.event == "turn" && e.data["state"] == "ended"
    })
    .await;

    assert!(
        events.iter().any(|e| e.event == "tool"
            && e.data["status"] == "in_progress"
            && e.data["tool_kind"] == "edit"),
        "a live in-progress tool event"
    );
    let tool_blocks: Vec<&SseEvent> = events
        .iter()
        .filter(|e| e.event == "block" && e.data["kind"] == "tool_call")
        .collect();
    assert_eq!(
        tool_blocks.len(),
        1,
        "exactly one journaled tool_call block"
    );
    assert_eq!(tool_blocks[0].data["payload"]["status"], "completed");
    let content = tool_blocks[0].data["payload"]["content"]
        .as_array()
        .unwrap();
    assert!(
        content.iter().any(|c| c["type"] == "diff"
            && c["old"] == "fn unchanged() {}\nold line\n// unchanged tail\n"
            && c["new"] == "fn unchanged() {}\nnew line\n// unchanged tail\n"),
        "the diff content survived: {content:?}"
    );

    let chat = ts
        .client
        .post("/api/sessions/chat", json!({ "session": "acp-tool" }))
        .await
        .unwrap();
    let blocks = chat["blocks"].as_array().unwrap();
    assert_eq!(
        count_kind(blocks, "tool_call"),
        1,
        "one tool_call in the journal"
    );
}

/// 3a. Permission auto-answer: under an explicit full-access mode or Codex's
///     Loom-reviewed `agent` mode, the request is answered by policy and the
///     turn completes without a REST call. The `agent` case pins the harness
///     vocabulary through the session's agent kind — a codex session, whose
///     `agent` mode is the no-prompt posture Loom answers on its behalf.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn permission_auto_answered_under_no_prompt_modes() {
    let ts = TestServer::start().await;
    for (id, mode, kind) in [
        ("acp-auto-full", "bypassPermissions", "claude"),
        ("acp-auto-agent", "agent", "codex"),
    ] {
        start_new_of_kind(&ts, id, Some(mode), None, kind).await;
        let mut rx = ts.state.acp.get(id).unwrap().subscribe();

        ts.client
            .post(
                "/api/sessions/prompt/create",
                json!({ "text": "permission:secret|say:done", "session": id }),
            )
            .await
            .unwrap();

        let events = drain_events(&mut rx, Duration::from_secs(10), |e| {
            e.event == "turn" && e.data["state"] == "ended"
        })
        .await;
        assert!(
            events.iter().any(|e| e.event == "turn"
                && e.data["state"] == "ended"
                && e.data["stop_reason"] == "end_turn"),
            "{mode} turn completed after the auto-answer"
        );
        let permission_events: Vec<_> = events
            .iter()
            .filter(|e| e.event == "block" && e.data["kind"] == "permission_request")
            .collect();
        assert_eq!(permission_events.len(), 1, "{mode} publishes one decision");
        assert_eq!(
            permission_events[0].data["payload"]["outcome"]["automatic"], true,
            "{mode} publishes the decision already resolved"
        );

        let chat = ts
            .client
            .post("/api/sessions/chat", json!({ "session": id }))
            .await
            .unwrap();
        let blocks = chat["blocks"].as_array().unwrap();
        let perm = blocks
            .iter()
            .find(|b| b["kind"] == "permission_request")
            .expect("a permission_request block");
        assert_eq!(
            perm["payload"]["outcome"]["option_id"], "allow-once",
            "{mode} selected the one-shot grant"
        );
        assert_eq!(
            perm["payload"]["outcome"]["by"], "policy",
            "{mode} was answered by policy"
        );
        assert!(
            blocks
                .iter()
                .any(|b| b["kind"] == "agent_message" && b["payload"]["text"] == "done"),
            "{mode} continued past the permission"
        );
    }
}

/// 3a'. The same mode id must not cross harness vocabularies: a *fresh*
///      cursor-agent session in its ordinary `agent` mode routes tool approval
///      through the client, so the permission stays open — the kind-agnostic
///      reading would auto-answer it, because `agent` is Codex's no-prompt
///      posture. A fresh task resolves the mode through the session's agent
///      kind, exactly as a recovered task does.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_fresh_cursor_session_does_not_auto_approve_its_ordinary_mode() {
    let ts = TestServer::start().await;
    start_new_of_kind(&ts, "acp-cursor-agent", Some("agent"), None, "cursor-agent").await;

    ts.client
        .post(
            "/api/sessions/prompt/create",
            json!({ "text": "permission:cursor-file|say:never", "session": "acp-cursor-agent" }),
        )
        .await
        .unwrap();

    // The request appears as an open permission_request block: no auto-answer.
    let chat = poll_chat(&ts, "acp-cursor-agent", Duration::from_secs(10), |blocks| {
        blocks
            .iter()
            .any(|b| b["kind"] == "permission_request" && b["payload"]["outcome"].is_null())
    })
    .await;
    let blocks = chat["blocks"].as_array().unwrap();
    let perm = blocks
        .iter()
        .find(|b| b["kind"] == "permission_request")
        .expect("the permission request is journaled");
    assert!(
        perm["payload"]["outcome"].is_null(),
        "Cursor's ordinary 'agent' mode must route approval through the client"
    );
    assert!(
        !blocks.iter().any(|b| b["kind"] == "turn_end"),
        "the turn stays blocked on the open permission"
    );
}

/// A restricted session never leaves an unmatched tool approval open for a
/// human and never honors a permissive ACP mode. Loom selects the adapter's
/// one-shot rejection from the stamped session policy.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restricted_session_rejects_unmatched_permission_requests() {
    let ts = TestServer::start().await;
    start_new(&ts, "acp-restricted", Some("bypassPermissions"), None).await;
    sqlx::query("UPDATE sessions SET policy_restricted = 1 WHERE id = ?")
        .bind("acp-restricted")
        .execute(&ts.state.db)
        .await
        .unwrap();

    ts.client
        .post(
            "/api/sessions/prompt/create",
            json!({
                "text": "permission:outside-policy|say:continued",
                "session": "acp-restricted"
            }),
        )
        .await
        .unwrap();

    let chat = poll_chat(&ts, "acp-restricted", Duration::from_secs(10), |blocks| {
        blocks.iter().any(|block| block["kind"] == "turn_end")
    })
    .await;
    let permission = chat["blocks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|block| block["kind"] == "permission_request")
        .expect("permission request is journaled");
    assert_eq!(permission["payload"]["outcome"]["option_id"], "reject");
    assert_eq!(permission["payload"]["outcome"]["by"], "restricted-profile");
}

/// 3b. Permission REST-answer: under `default` the request stays open until a
///     `sessions.permissions.answer` answers it, then the turn completes.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn permission_answered_over_rest() {
    let ts = TestServer::start().await;
    start_new(&ts, "acp-rest", Some("default"), None).await;

    ts.client
        .post(
            "/api/sessions/prompt/create",
            json!({ "text": "permission:edit-file|say:granted", "session": "acp-rest" }),
        )
        .await
        .unwrap();

    // The request appears as an open permission_request block (no auto-answer).
    let chat = poll_chat(&ts, "acp-rest", Duration::from_secs(10), |blocks| {
        blocks
            .iter()
            .any(|b| b["kind"] == "permission_request" && b["payload"]["outcome"].is_null())
    })
    .await;
    let request_id = chat["blocks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["kind"] == "permission_request")
        .unwrap()["payload"]["request_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(chat["live_turn"], 0, "the turn is blocked, still in flight");

    // The session's own bearer token cannot approve the ACP prompt it caused.
    // Only a human principal may cross this boundary, regardless of whether
    // the call arrives through a CLI, MCP adapter, or raw REST.
    let session = ts
        .client
        .invoke::<sessions::get::Op>(&sessions::get::Input {
            session: "acp-rest".to_string(),
        })
        .await
        .unwrap();
    let token = loom::auth::create_session_token(
        &ts.state.db,
        Some("rjpower"),
        &session.id,
        &session.branch.id,
    )
    .await
    .unwrap();
    let scoped = weaver_api::Client::new(format!("http://{}", ts.addr)).with_token(Some(token));
    let error = scoped
        .post(
            "/api/sessions/permissions/answer",
            json!({ "request_id": request_id, "option_id": "allow-once", "session": "acp-rest" }),
        )
        .await
        .unwrap_err();
    assert!(error.to_string().contains("human operator"));

    // Answering an unknown id is a 404.
    assert!(
        ts.client
            .post(
                "/api/sessions/permissions/answer",
                json!({ "request_id": "nope", "option_id": "allow-once", "session": "acp-rest" }),
            )
            .await
            .is_err(),
        "unknown request id 404s"
    );

    let res = ts
        .client
        .post(
            "/api/sessions/permissions/answer",
            json!({ "request_id": request_id, "option_id": "allow-once", "session": "acp-rest" }),
        )
        .await
        .unwrap();
    assert_eq!(res["resolved"], true);

    // The agent got the answer and the turn completed.
    let chat = poll_chat(&ts, "acp-rest", Duration::from_secs(10), |blocks| {
        blocks.iter().any(|b| b["kind"] == "turn_end")
    })
    .await;
    let blocks = chat["blocks"].as_array().unwrap();
    let perm = blocks
        .iter()
        .find(|b| b["kind"] == "permission_request")
        .unwrap();
    assert_eq!(perm["payload"]["outcome"]["option_id"], "allow-once");
    assert_eq!(perm["payload"]["outcome"]["by"], "manual");
    assert_eq!(perm["payload"]["outcome"]["automatic"], false);

    // Answering again is a 409 (already resolved).
    assert!(
        ts.client
            .post(
                "/api/sessions/permissions/answer",
                json!({
                    "request_id": request_id,
                    "option_id": "allow-once",
                    "session": "acp-rest"
                }),
            )
            .await
            .is_err(),
        "a resolved request 409s"
    );
}

#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn permission_answer_reports_journal_failure() {
    let request_id = "4242";
    let _permission_id = EnvVarSet::set("FAKE_ACP_PERMISSION_ID", request_id);
    let ts = TestServer::start().await;
    let id = "acp-permission-journal-failure";
    start_new(&ts, id, Some("default"), None).await;
    ts.client
        .post(
            "/api/sessions/prompt/create",
            json!({ "text": "permission:edit-file", "session": id }),
        )
        .await
        .unwrap();
    poll_chat(&ts, id, Duration::from_secs(10), |blocks| {
        blocks.iter().any(|b| b["kind"] == "permission_request")
    })
    .await;
    sqlx::query(
        "CREATE TRIGGER fail_permission_update BEFORE UPDATE OF payload ON chat_blocks
         WHEN OLD.kind = 'permission_request'
         BEGIN SELECT RAISE(FAIL, 'forced permission journal failure'); END",
    )
    .execute(&ts.state.db)
    .await
    .unwrap();

    let response = reqwest::Client::new()
        .post(format!(
            "{}/api/sessions/permissions/answer",
            ts.client.base()
        ))
        .json(&json!({ "request_id": request_id, "option_id": "allow-once", "session": id }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::CONFLICT);
    assert_eq!(
        loom::chat::permission_outcome(&ts.state.db, id, request_id)
            .await
            .unwrap(),
        loom::chat::PermissionOutcome::Open
    );
}

/// A permission-mode change during a live turn applies to the next turn. The
/// running turn keeps its captured posture, so selecting full access cannot
/// auto-approve a request raised by an older restricted turn.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn permission_policy_uses_the_turn_start_mode() {
    let ts = TestServer::start().await;
    start_new(&ts, "acp-turn-mode", Some("default"), None).await;

    ts.client
        .post(
            "/api/sessions/prompt/create",
            json!({
                "text": "wait:250|permission:old-turn|say:old-done",
                "session": "acp-turn-mode"
            }),
        )
        .await
        .unwrap();
    let live = ts
        .client
        .post("/api/sessions/chat", json!({ "session": "acp-turn-mode" }))
        .await
        .unwrap();
    assert_eq!(live["effective_mode"], "default");

    ts.client
        .post(
            "/api/sessions/config/set",
            json!({
                "config_id": "mode",
                "value": "bypassPermissions",
                "session": "acp-turn-mode"
            }),
        )
        .await
        .expect("next-turn mode changes while the turn is live");

    let blocked = poll_chat(&ts, "acp-turn-mode", Duration::from_secs(10), |blocks| {
        blocks.iter().any(|b| b["kind"] == "permission_request")
    })
    .await;
    assert_eq!(blocked["effective_mode"], "default");
    let old_permission = blocked["blocks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["kind"] == "permission_request")
        .unwrap();
    assert_eq!(old_permission["payload"]["effective_mode"], "default");
    assert!(
        old_permission["payload"]["outcome"].is_null(),
        "the next-turn full-access selection must not approve the old turn"
    );
    let request_id = old_permission["payload"]["request_id"].as_str().unwrap();
    ts.client
        .post(
            "/api/sessions/permissions/answer",
            json!({
                "request_id": request_id,
                "option_id": "allow-once",
                "session": "acp-turn-mode"
            }),
        )
        .await
        .unwrap();
    poll_chat(&ts, "acp-turn-mode", Duration::from_secs(10), |blocks| {
        blocks.iter().any(|b| b["kind"] == "turn_end")
    })
    .await;

    // A fresh turn captures the selected full-access posture and can apply the
    // explicit no-prompt policy safely.
    ts.client
        .post(
            "/api/sessions/prompt/create",
            json!({ "text": "permission:new-turn|say:new-done", "session": "acp-turn-mode" }),
        )
        .await
        .unwrap();
    let completed = poll_chat(&ts, "acp-turn-mode", Duration::from_secs(10), |blocks| {
        blocks
            .iter()
            .any(|b| b["kind"] == "agent_message" && b["payload"]["text"] == "new-done")
    })
    .await;
    let new_permission = completed["blocks"]
        .as_array()
        .unwrap()
        .iter()
        .rfind(|b| b["kind"] == "permission_request")
        .unwrap();
    assert_eq!(
        new_permission["payload"]["effective_mode"],
        "bypassPermissions"
    );
    assert_eq!(new_permission["payload"]["outcome"]["by"], "policy");
}

/// 4. Prompt queueing: a send during a live turn queues, appends to the shared input queue,
///    and dispatches as a second turn once the first ends.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn prompt_queues_during_a_live_turn() {
    let ts = TestServer::start().await;
    start_new(&ts, "acp-queue", None, None).await;
    let mut rx = ts
        .state
        .acp
        .get("acp-queue")
        .expect("task registered")
        .subscribe();

    let first = ts
        .client
        .post(
            "/api/sessions/prompt/create",
            json!({ "text": "wait:700|say:first", "session": "acp-queue" }),
        )
        .await
        .unwrap();
    assert_eq!(first["queued"], false);
    assert_eq!(first["turn"], 0);

    // The first 202 arrives after loom marks the turn live, so this send
    // deterministically takes the unsupported-adapter queue path.
    let second = ts
        .client
        .post(
            "/api/sessions/prompt/create",
            json!({ "text": "say:second", "session": "acp-queue" }),
        )
        .await
        .unwrap();
    assert_eq!(second["queued"], true, "a send during a turn queues");
    assert_eq!(second["turn"], 0, "queued against the live turn");
    let third = ts
        .client
        .post(
            "/api/sessions/prompt/create",
            json!({ "text": "say:third", "session": "acp-queue" }),
        )
        .await
        .unwrap();
    assert_eq!(third["queued"], true);

    let queue_events = drain_events(&mut rx, Duration::from_secs(5), |event| {
        event.event == "queue" && editable_text(&event.data) == Some("say:second\n\nsay:third")
    })
    .await;
    assert!(queue_events.iter().any(|event| {
        event.event == "queue" && editable_text(&event.data) == Some("say:second")
    }));

    assert_eq!(
        loom::conversation_inbox::pending_inputs(&ts.state.db, "acp-queue")
            .await
            .unwrap()
            .first()
            .map(|input| input.text.as_str()),
        Some("say:second\n\nsay:third"),
        "multiple sends coalesce into one durable next-turn prompt"
    );

    // The queued prompt dispatches as turn 1 once turn 0 ends.
    let chat = poll_chat(&ts, "acp-queue", Duration::from_secs(10), |blocks| {
        count_kind(blocks, "turn_end") >= 2
    })
    .await;
    let blocks = chat["blocks"].as_array().unwrap();
    assert!(
        blocks.iter().any(|b| b["kind"] == "user_message"
            && b["turn"] == 1
            && b["payload"]["text"] == "say:second\n\nsay:third"),
        "the coalesced queue became one turn 1 user_message"
    );
    assert!(
        blocks
            .iter()
            .any(|b| b["kind"] == "agent_message" && b["payload"]["text"] == "second"),
        "the queued turn ran"
    );
}

#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn child_result_waits_for_parent_acp_turn() {
    let ts = TestServer::start().await;
    let parent_id = "acp-result-parent";
    start_new(&ts, parent_id, None, None).await;
    let parent = session_mod::get(&ts.state.db, parent_id)
        .await
        .unwrap()
        .unwrap();
    let parent_token = loom::auth::create_session_token(
        &ts.state.db,
        Some("rjpower"),
        parent_id,
        &parent.branch_id,
    )
    .await
    .unwrap();
    let first = ts
        .client
        .post(
            "/api/sessions/prompt/create",
            json!({ "text": "wait:3000|say:first turn finished", "session": parent_id }),
        )
        .await
        .unwrap();
    assert_eq!(first["queued"], false);

    let http = reqwest::Client::new();
    let child = http
        .post(format!("http://{}/api/sessions/launch", ts.addr))
        .bearer_auth(&parent_token)
        .json(&json!({ "cwd": ts.cwd(), "goal": "queued result child", "agent": "shell" }))
        .send()
        .await
        .unwrap();
    assert_eq!(child.status(), reqwest::StatusCode::OK);
    let child: Value = child.json().await.unwrap();
    let child_id = child["id"].as_str().unwrap();
    let child_token = loom::auth::create_session_token(
        &ts.state.db,
        Some("rjpower"),
        child_id,
        child["branch"]["id"].as_str().unwrap(),
    )
    .await
    .unwrap();
    let result = http
        .post(format!("http://{}/api/channels/messages/create", ts.addr))
        .bearer_auth(&child_token)
        .json(&json!({ "channel": child_id, "kind": "result", "body": "done", "idempotency_key": "result:1" }))
        .send()
        .await
        .unwrap();
    assert_eq!(result.status(), reqwest::StatusCode::OK);
    assert!(
        !loom::conversation_inbox::pending_inputs(&ts.state.db, parent_id)
            .await
            .unwrap()
            .iter()
            .any(|input| input.editable)
    );
    let pending = loom::conversation_inbox::pending_inputs(&ts.state.db, parent_id)
        .await
        .unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].source_session_id.as_deref(), Some(child_id));
    let retry = http.post(format!("http://{}/api/channels/messages/create", ts.addr))
        .bearer_auth(&child_token)
        .json(&json!({ "channel": child_id, "kind": "result", "body": "done", "idempotency_key": "result:1" }))
        .send().await.unwrap();
    assert_eq!(retry.status(), reqwest::StatusCode::OK);
    assert_eq!(
        loom::conversation_inbox::pending_inputs(&ts.state.db, parent_id)
            .await
            .unwrap()
            .len(),
        1
    );
    let chat = poll_chat(&ts, parent_id, Duration::from_secs(10), |blocks| {
        count_kind(blocks, "turn_end") >= 2
    })
    .await;
    assert!(chat["blocks"].as_array().unwrap().iter().any(|block| {
        block["kind"] == "agent_message" && block["payload"]["text"] == "first turn finished"
    }));
    let updates: Vec<_> = chat["blocks"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|block| block["payload"]["source_session_id"] == child_id)
        .collect();
    assert_eq!(updates.len(), 1);
    assert!(updates[0]["payload"]["text"]
        .as_str()
        .unwrap()
        .starts_with(&format!("Update from loom session {child_id}")));
}

#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn child_results_interrupt_ordinary_work_when_delivery_is_due() {
    for urgency in ["normal", "attention", "blocked"] {
        let ts = TestServer::start().await;
        let parent = format!("due-parent-{urgency}");
        let child = format!("due-child-{urgency}");
        start_new(&ts, &parent, None, None).await;
        make_session(&ts, &child).await;
        sqlx::query("UPDATE sessions SET parent_session_id = ? WHERE id = ?")
            .bind(&parent)
            .bind(&child)
            .execute(&ts.state.db)
            .await
            .unwrap();
        let child_session = session_mod::get(&ts.state.db, &child)
            .await
            .unwrap()
            .unwrap();
        let token = loom::auth::create_session_token(
            &ts.state.db,
            Some("rjpower"),
            &child,
            &child_session.branch_id,
        )
        .await
        .unwrap();
        ts.client
            .post(
                "/api/sessions/prompt/create",
                json!({ "session": parent, "text": "wait:30000|say:stale-work" }),
            )
            .await
            .unwrap();
        let mut events = ts.state.acp.get(&parent).unwrap().subscribe();
        let http = reqwest::Client::new();
        let send = || {
            http.post(format!("http://{}/api/channels/messages/create", ts.addr))
            .bearer_auth(&token).json(&json!({ "channel": child, "kind": "result", "urgency": urgency, "body": "review complete", "idempotency_key": "review:1" })).send()
        };
        let response = send().await.unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        let result: Value = response.json().await.unwrap();
        if urgency == "normal" {
            let queued = ts
                .client
                .post("/api/sessions/chat", json!({ "session": parent }))
                .await
                .unwrap();
            assert_eq!(queued["live_turn"], 0);
            assert_eq!(queued["pending_inputs"].as_array().unwrap().len(), 1);
            // Advance the durable deadline; the periodic tick must deliver
            // without relying on another publication or explicit wake.
            sqlx::query("UPDATE conversation_inbox SET interrupt_at = '2000-01-01T00:00:00.000Z' WHERE preferred_session_id = ?")
                .bind(&parent).execute(&ts.state.db).await.unwrap();
        }
        let chat = poll_chat(&ts, &parent, Duration::from_secs(5), |blocks| {
            count_kind(blocks, "turn_end") >= 2
        })
        .await;
        let blocks = chat["blocks"].as_array().unwrap();
        assert!(blocks.iter().any(|block| block["turn"] == 0
            && block["kind"] == "turn_end"
            && block["payload"]["stop_reason"] == "cancelled"
            && block["payload"]["cancelled_by"] == "update_policy"));
        assert!(
            !loom::chat::latest_turn_was_user_stopped(&ts.state.db, &parent)
                .await
                .unwrap()
        );
        let updates: Vec<_> = blocks
            .iter()
            .filter(|block| block["payload"]["source_session_id"] == child)
            .collect();
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0]["payload"]["source_message_id"], result["id"]);
        assert_eq!(send().await.unwrap().status(), reqwest::StatusCode::OK);
        let updates = drain_events(&mut events, Duration::from_secs(5), |event| {
            event.event == "queue"
                && event.data["pending_inputs"]
                    .as_array()
                    .is_some_and(Vec::is_empty)
        })
        .await;
        assert!(updates
            .iter()
            .any(|event| event.event == "queue" && event.data["pending_inputs"] == json!([])));
    }
}

#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn due_updates_interrupt_turns_started_by_earlier_updates() {
    for (urgency, recover) in [("normal", false), ("attention", false), ("normal", true)] {
        let ts = TestServer::start().await;
        let id = "successive-updates";
        start_new(&ts, id, None, None).await;
        ts.client
            .post(
                "/api/channels/messages/create",
                json!({ "channel": id, "body": "wait:30000|say:first-update-finished" }),
            )
            .await
            .unwrap();
        poll_chat(&ts, id, Duration::from_secs(5), |blocks| {
            count_kind(blocks, "user_message") == 1
        })
        .await;
        if recover {
            assert!(ts.state.acp.stop(id));
            acp::attach(&ts.state.acp_ctx(), id).await.unwrap();
        }
        sqlx::query("UPDATE conversation_inbox SET interrupt_at = '2000-01-01T00:00:00.000Z' WHERE preferred_session_id = ? AND state = 'delivering'")
            .bind(id).execute(&ts.state.db).await.unwrap();
        ts.client
            .post(
                "/api/channels/messages/create",
                json!({ "channel": id, "body": "say:latest-update-seen", "urgency": urgency }),
            )
            .await
            .unwrap();
        if urgency == "normal" {
            let snapshot = ts
                .client
                .post("/api/sessions/chat", json!({ "session": id }))
                .await
                .unwrap();
            assert_eq!(snapshot["live_turn"], 0);
            assert_eq!(snapshot["pending_inputs"].as_array().unwrap().len(), 1);
            sqlx::query("UPDATE conversation_inbox SET interrupt_at = '2000-01-01T00:00:00.000Z' WHERE preferred_session_id = ? AND state = 'queued'")
                .bind(id).execute(&ts.state.db).await.unwrap();
        }
        let chat = poll_chat(&ts, id, Duration::from_secs(5), |blocks| {
            count_kind(blocks, "turn_end") >= 2
        })
        .await;
        let blocks = chat["blocks"].as_array().unwrap();
        assert!(blocks.iter().any(|block| block["turn"] == 0
            && block["kind"] == "turn_end"
            && block["payload"]["cancelled_by"] == "update_policy"));
        assert_eq!(
            blocks
                .iter()
                .filter(|block| block["kind"] == "agent_message"
                    && block["payload"]["text"] == "latest-update-seen")
                .count(),
            1
        );
        assert!(!blocks.iter().any(|block| block["kind"] == "agent_message"
            && block["payload"]["text"] == "first-update-finished"));
        assert!(chat["pending_inputs"].as_array().unwrap().is_empty());
        // The turn can end a beat before the last delivery is marked consumed,
        // so wait for the inbox itself rather than sampling it once.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let states: Vec<String> = loop {
            let states: Vec<String> = sqlx::query_scalar(
                "SELECT state FROM conversation_inbox WHERE preferred_session_id = ? ORDER BY created_at, rowid",
            )
            .bind(id)
            .fetch_all(&ts.state.db)
            .await
            .unwrap();
            if (states.len() == 2 && states.iter().all(|state| state == "consumed"))
                || tokio::time::Instant::now() >= deadline
            {
                break states;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        assert_eq!(states, vec!["consumed", "consumed"]);
    }
}

#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn debug_update_waits_for_a_natural_boundary() {
    let ts = TestServer::start().await;
    let id = "debug-update";
    start_new(&ts, id, None, None).await;
    ts.client
        .post(
            "/api/sessions/prompt/create",
            json!({ "session": id, "text": "wait:2000|say:work-completed" }),
        )
        .await
        .unwrap();
    ts.client
        .post(
            "/api/channels/messages/create",
            json!({ "channel": id, "body": "debug detail", "urgency": "debug" }),
        )
        .await
        .unwrap();
    let deadlines: Vec<Option<String>> = sqlx::query_scalar(
        "SELECT interrupt_at FROM conversation_inbox WHERE preferred_session_id = ? AND editable = 0",
    )
    .bind(id)
    .fetch_all(&ts.state.db)
    .await
    .unwrap();
    assert_eq!(deadlines, vec![None]);
    let chat = poll_chat(&ts, id, Duration::from_secs(8), |blocks| {
        count_kind(blocks, "turn_end") >= 2
    })
    .await;
    assert!(chat["blocks"].as_array().unwrap().iter().any(|block| {
        block["kind"] == "agent_message" && block["payload"]["text"] == "work-completed"
    }));
    assert!(chat["blocks"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|block| block["kind"] == "turn_end")
        .all(|block| block["payload"]["stop_reason"] == "end_turn"));
}

/// A person's revision of the doc that the session's profile names reaches the
/// agent when its turn ends, as one message for edits made while it works. The
/// agent's own revisions and a person's revision of another artifact do not.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_person_doc_edit_waits_for_the_turn_and_names_the_newest_revision() {
    let ts = TestServer::start().await;
    let id = "doc-edit";
    start_new(&ts, id, None, None).await;
    let profile = ts
        .client
        .post(
            "/api/profiles/create",
            json!({ "name": "docs", "agent_kind": "codex", "protocol": "acp", "doc_artifact": "doc" }),
        )
        .await
        .unwrap();
    assert_eq!(profile["doc_artifact"], "doc");
    sqlx::query("UPDATE sessions SET profile = 'docs' WHERE id = ?")
        .bind(id)
        .execute(&ts.state.db)
        .await
        .unwrap();
    let session = session_mod::get(&ts.state.db, id).await.unwrap().unwrap();
    let token =
        loom::auth::create_session_token(&ts.state.db, Some("rjpower"), id, &session.branch_id)
            .await
            .unwrap();
    let http = reqwest::Client::new();
    let agent_write = http
        .post(format!("http://{}/api/artifacts/write", ts.addr))
        .bearer_auth(&token)
        .json(&json!({ "branch": session.branch_id, "name": "doc", "content": "## Objective\n" }))
        .send()
        .await
        .unwrap();
    assert_eq!(agent_write.status(), reqwest::StatusCode::OK);

    ts.client
        .post(
            "/api/sessions/prompt/create",
            json!({ "session": id, "text": "wait:2000|say:work-completed" }),
        )
        .await
        .unwrap();
    for (name, content) in [
        ("doc", "## Objective\n\nShip it.\n"),
        ("doc", "## Objective\n\nShip it soon.\n"),
        ("progress", "# Progress\n"),
    ] {
        ts.client
            .post(
                "/api/artifacts/write",
                json!({ "branch": session.branch_id, "name": name, "content": content }),
            )
            .await
            .unwrap();
    }
    let waiting = ts
        .client
        .post("/api/sessions/chat", json!({ "session": id }))
        .await
        .unwrap();
    let pending = waiting["pending_inputs"].as_array().unwrap();
    let edit = loom::conversation_inbox::doc_edit_text("doc", 3);
    assert_eq!(pending.len(), 1, "{pending:?}");
    assert_eq!(pending[0]["text"], edit.as_str());
    assert!(pending[0]["interrupt_at"].is_null());

    let chat = poll_chat(&ts, id, Duration::from_secs(8), |blocks| {
        count_kind(blocks, "turn_end") >= 2
    })
    .await;
    let blocks = chat["blocks"].as_array().unwrap();
    let edits: Vec<_> = blocks
        .iter()
        .filter(|block| block["kind"] == "user_message")
        .filter_map(|block| block["payload"]["text"].as_str())
        .filter(|text| text.starts_with("A person edited the doc"))
        .collect();
    assert_eq!(edits, vec![edit.as_str()]);
    assert!(blocks.iter().any(|block| {
        block["kind"] == "agent_message" && block["payload"]["text"] == "work-completed"
    }));
    assert!(blocks
        .iter()
        .filter(|block| block["kind"] == "turn_end")
        .all(|block| block["payload"]["stop_reason"] == "end_turn"));
}

#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn urgent_updates_wait_for_compaction_and_protected_turns() {
    for compacting in [true, false] {
        let ts = TestServer::start().await;
        let id = "fenced-update";
        start_new_with_env(
            &ts,
            id,
            None,
            None,
            vec![("FAKE_ACP_COMPACT_DELAY".to_string(), "2000".to_string())],
        )
        .await;
        if compacting {
            ts.client
                .post(
                    "/api/sessions/prompt/create",
                    json!({ "session": id, "text": "/compact keep task" }),
                )
                .await
                .unwrap();
        } else {
            insert_protected_review(&ts, id, "review:protected", "wait:2000|say:review-finished")
                .await;
            ts.state
                .acp
                .get(id)
                .unwrap()
                .notify_pending()
                .await
                .unwrap();
        }
        ts.client
            .post(
                "/api/channels/messages/create",
                json!({ "channel": id, "body": "urgent result", "urgency": "attention" }),
            )
            .await
            .unwrap();
        assert!(
            ts.state
                .acp
                .get(id)
                .unwrap()
                .notify_queue()
                .await
                .unwrap()
                .queued
        );
        let chat = poll_chat(&ts, id, Duration::from_secs(8), |blocks| {
            count_kind(blocks, "turn_end") >= 2
        })
        .await;
        assert!(chat["blocks"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|block| block["kind"] == "turn_end")
            .all(|block| block["payload"]["stop_reason"] == "end_turn"));
    }
}

#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn due_update_preserves_active_work_when_turn_budget_is_exhausted() {
    let ts = TestServer::start().await;
    let id = "capped-policy-update";
    start_new(&ts, id, None, None).await;
    ts.client
        .post(
            "/api/sessions/prompt/create",
            json!({ "session": id, "text": "wait:30000|say:keep-working" }),
        )
        .await
        .unwrap();
    sqlx::query("UPDATE sessions SET class = 'automation', policy_turn_budget = 1, turn_count = 1 WHERE id = ?")
        .bind(id).execute(&ts.state.db).await.unwrap();
    ts.client
        .post(
            "/api/channels/messages/create",
            json!({ "channel": id, "body": "due update", "urgency": "blocked" }),
        )
        .await
        .unwrap();
    let snapshot = ts
        .client
        .post("/api/sessions/chat", json!({ "session": id }))
        .await
        .unwrap();
    assert_eq!(snapshot["live_turn"], 0);
    assert_eq!(snapshot["pending_inputs"].as_array().unwrap().len(), 1);
    assert!(!snapshot["blocks"]
        .as_array()
        .unwrap()
        .iter()
        .any(|block| block["kind"] == "turn_end"));
    ts.client
        .post("/api/sessions/interrupt", json!({ "session": id }))
        .await
        .unwrap();
}

#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_update_dispatch_after_policy_cancellation_retries_after_adoption() {
    let ts = TestServer::start().await;
    let id = "retry-policy-update";
    start_new(&ts, id, None, None).await;
    ts.client
        .post(
            "/api/sessions/prompt/create",
            json!({ "session": id, "text": "wait:30000|say:stale-work" }),
        )
        .await
        .unwrap();
    // A budget change between cancellation and replacement refuses that new
    // turn. Recovery must still distinguish this interruption from human Stop.
    sqlx::query(
        "CREATE TRIGGER cap_after_policy_cancel AFTER INSERT ON chat_blocks
        WHEN NEW.session_id = 'retry-policy-update' AND NEW.kind = 'turn_end'
         AND json_extract(NEW.payload, '$.cancelled_by') = 'update_policy'
        BEGIN UPDATE sessions SET class = 'automation', policy_turn_budget = 1, turn_count = 1
        WHERE id = NEW.session_id; END",
    )
    .execute(&ts.state.db)
    .await
    .unwrap();
    ts.client
        .post(
            "/api/channels/messages/create",
            json!({ "channel": id, "body": "recover update", "urgency": "attention" }),
        )
        .await
        .unwrap();
    let stopped = ts
        .client
        .post("/api/sessions/chat", json!({ "session": id }))
        .await
        .unwrap();
    assert_eq!(stopped["live_turn"], Value::Null);
    assert_eq!(stopped["pending_inputs"].as_array().unwrap().len(), 1);
    assert!(!loom::chat::latest_turn_was_user_stopped(&ts.state.db, id)
        .await
        .unwrap());
    assert!(ts.state.acp.stop(id));
    sqlx::query("UPDATE sessions SET class = 'interactive' WHERE id = ?")
        .bind(id)
        .execute(&ts.state.db)
        .await
        .unwrap();
    acp::attach(&ts.state.acp_ctx(), id).await.unwrap();
    let chat = poll_chat(&ts, id, Duration::from_secs(5), |blocks| {
        count_kind(blocks, "turn_end") >= 2
    })
    .await;
    assert_eq!(
        chat["blocks"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|block| {
                block["kind"] == "user_message" && block["payload"]["text"] == "recover update"
            })
            .count(),
        1
    );
    assert!(chat["pending_inputs"].as_array().unwrap().is_empty());
}

#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_updates_use_authenticated_identity_and_preserve_stop() {
    let ts = TestServer::start().await;
    let id = "acp-session-update";
    start_new(&ts, id, None, None).await;
    let session = session_mod::get(&ts.state.db, id).await.unwrap().unwrap();
    let token =
        loom::auth::create_session_token(&ts.state.db, Some("rjpower"), id, &session.branch_id)
            .await
            .unwrap();
    ts.client
        .post(
            "/api/sessions/prompt/create",
            json!({ "session": id, "text": "wait:30000|say:unreached" }),
        )
        .await
        .unwrap();
    let http = reqwest::Client::new();
    let send = || {
        http.post(format!("http://{}/api/sessions/send", ts.addr)).bearer_auth(&token)
        .json(&json!({ "session": id, "text": "result ready", "by": "manual", "idempotency_key": "stable-update" })).send()
    };
    let (first, retry) = tokio::join!(send(), send());
    assert_eq!(first.unwrap().status(), reqwest::StatusCode::OK);
    assert_eq!(retry.unwrap().status(), reqwest::StatusCode::OK);
    let snapshot = ts
        .client
        .post("/api/sessions/chat", json!({ "session": id }))
        .await
        .unwrap();
    assert_eq!(snapshot["pending_inputs"].as_array().unwrap().len(), 1);
    assert_eq!(snapshot["pending_inputs"][0]["source_session_id"], id);
    assert_eq!(editable_text(&snapshot), None);
    assert!(snapshot["live_turn"].is_number());
    ts.client
        .post("/api/sessions/interrupt", json!({ "session": id }))
        .await
        .unwrap();
    sqlx::query("UPDATE conversation_inbox SET interrupt_at = '2000-01-01T00:00:00.000Z' WHERE preferred_session_id = ?")
        .bind(id).execute(&ts.state.db).await.unwrap();
    let response = send().await.unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let snapshot = ts
        .client
        .post("/api/sessions/chat", json!({ "session": id }))
        .await
        .unwrap();
    assert_eq!(snapshot["live_turn"], Value::Null);
    assert_eq!(snapshot["pending_inputs"].as_array().unwrap().len(), 1);
    ts.client
        .post(
            "/api/sessions/prompt/create",
            json!({ "session": id, "text": "say:resume" }),
        )
        .await
        .unwrap();
    let chat = poll_chat(&ts, id, Duration::from_secs(10), |blocks| {
        count_kind(blocks, "turn_end") >= 3
    })
    .await;
    let updates: Vec<_> = chat["blocks"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|block| block["payload"]["source_session_id"] == id)
        .collect();
    assert_eq!(updates.len(), 1);
    let delivered = send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(delivered["queued"], false);
    assert_eq!(delivered["turn"], updates[0]["turn"]);
}

#[serial]
#[tokio::test]
async fn result_wait_consumes_a_notice_but_human_reads_and_peeks_do_not() {
    let ts = TestServer::start().await;
    make_session(&ts, "wait-parent").await;
    make_session(&ts, "wait-child").await;
    sqlx::query("UPDATE sessions SET parent_session_id = 'wait-parent' WHERE id = 'wait-child'")
        .execute(&ts.state.db)
        .await
        .unwrap();
    let parent = session_mod::get(&ts.state.db, "wait-parent")
        .await
        .unwrap()
        .unwrap();
    let token = loom::auth::create_session_token(
        &ts.state.db,
        Some("rjpower"),
        &parent.id,
        &parent.branch_id,
    )
    .await
    .unwrap();
    let parent_subject =
        loom::channels::Subject::new(loom::channels::SubjectKind::Session, &parent.id);
    loom::channels::set_subscription(
        &ts.state.db,
        "wait-child",
        &parent_subject,
        loom::channels::SubscriptionMode::Observe,
    )
    .await
    .unwrap();
    let child = loom::channels::Subject::new(loom::channels::SubjectKind::Session, "wait-child");
    let result = loom::channels::append(
        &ts.state.db,
        "wait-child",
        loom::channels::NewMessage {
            kind: loom::channels::MessageKind::Result,
            urgency: loom::channels::Urgency::Normal,
            author: &child,
            body: "done",
            payload: &Value::Null,
            reply_to: None,
            idempotency_key: Some("result:1"),
        },
    )
    .await
    .unwrap();
    ts.client
        .post(
            "/api/channels/messages/list",
            json!({ "channel": "wait-child", "peek": false }),
        )
        .await
        .unwrap();
    let http = reqwest::Client::new();
    let peek = http
        .post(format!("http://{}/api/channels/messages/list", ts.addr))
        .bearer_auth(&token)
        .json(&json!({ "channel": "wait-child", "peek": true }))
        .send()
        .await
        .unwrap();
    assert_eq!(peek.status(), reqwest::StatusCode::OK);
    assert_eq!(
        loom::conversation_inbox::pending_inputs(&ts.state.db, &parent.id)
            .await
            .unwrap()
            .len(),
        1
    );
    let response = http
        .post(format!("http://{}/api/channels/wait", ts.addr))
        .bearer_auth(&token)
        .json(&json!({ "channel": "wait-child", "after": 0, "kind": "result", "timeout": 1 }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    assert_eq!(response.json::<Value>().await.unwrap()["id"], result.id);
    assert!(
        loom::conversation_inbox::pending_inputs(&ts.state.db, &parent.id)
            .await
            .unwrap()
            .is_empty()
    );
}

/// Retracting unseen feedback is serialized by the ACP task: either the browser
/// gets the exact durable text back for editing, or a turn boundary wins and the
/// request conflicts. It can never both dispatch and return the same prompt.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queued_prompt_can_be_retracted_for_editing() {
    let ts = TestServer::start().await;
    start_new(&ts, "acp-edit-queue", None, None).await;

    ts.client
        .post(
            "/api/sessions/prompt/create",
            json!({ "text": "wait:900|say:first", "session": "acp-edit-queue" }),
        )
        .await
        .unwrap();
    let queued = ts
        .client
        .post(
            "/api/sessions/prompt/create",
            json!({ "text": "say:revise me", "session": "acp-edit-queue" }),
        )
        .await
        .unwrap();
    assert_eq!(queued["queued"], true);

    let retracted = ts
        .client
        .post(
            "/api/sessions/prompt/retract",
            json!({ "session": "acp-edit-queue" }),
        )
        .await
        .unwrap();
    assert_eq!(retracted["text"], "say:revise me");

    let chat = ts
        .client
        .post("/api/sessions/chat", json!({ "session": "acp-edit-queue" }))
        .await
        .unwrap();
    assert!(editable_text(&chat).is_none());

    let settled = poll_chat(&ts, "acp-edit-queue", Duration::from_secs(10), |blocks| {
        count_kind(blocks, "turn_end") >= 1
    })
    .await;
    assert_eq!(
        count_kind(settled["blocks"].as_array().unwrap(), "user_message"),
        1,
        "retracted feedback must not also dispatch"
    );
}

/// A queued prompt must not be dispatched unless removing its durable copy
/// succeeds. Otherwise every turn boundary can dispatch the same still-pending
/// text again, growing the journal until the session is stopped.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queue_consume_failure_does_not_dispatch_or_replay() {
    let ts = TestServer::start().await;
    start_new(&ts, "acp-queue-failure", None, None).await;
    let mut rx = ts
        .state
        .acp
        .get("acp-queue-failure")
        .expect("task registered")
        .subscribe();

    ts.client
        .post(
            "/api/sessions/prompt/create",
            json!({ "text": "wait:300|say:first", "session": "acp-queue-failure" }),
        )
        .await
        .unwrap();
    let queued = ts
        .client
        .post(
            "/api/sessions/prompt/create",
            json!({ "text": "say:must-stay-queued", "session": "acp-queue-failure" }),
        )
        .await
        .unwrap();
    assert_eq!(queued["queued"], true);

    // Reproduce a failed queue-consumption write. Inject a failure on the
    // clearing update to verify the invariant: a failed consume must keep loom
    // from dispatching.
    sqlx::query(
        "CREATE TRIGGER reject_queue_consume
         BEFORE UPDATE OF state ON conversation_inbox
         WHEN OLD.preferred_session_id = 'acp-queue-failure'
              AND OLD.state = 'queued'
              AND NEW.state = 'delivering'
         BEGIN
             SELECT RAISE(FAIL, 'injected queue consume failure');
         END",
    )
    .execute(&ts.state.db)
    .await
    .unwrap();

    drain_events(&mut rx, Duration::from_secs(10), |event| {
        event.event == "turn" && event.data["state"] == "ended"
    })
    .await;
    let replay = tokio::time::timeout(Duration::from_millis(500), async {
        loop {
            let event = rx.recv().await.expect("ACP event stream remains open");
            if event.event == "block" && event.data["kind"] == "user_message" {
                return;
            }
        }
    })
    .await;
    assert!(
        replay.is_err(),
        "the queued prompt was unexpectedly replayed"
    );
    ts.state.acp.stop("acp-queue-failure");

    let chat = ts
        .client
        .post(
            "/api/sessions/chat",
            json!({ "session": "acp-queue-failure" }),
        )
        .await
        .unwrap();
    assert_eq!(editable_text(&chat), Some("say:must-stay-queued"));
    assert_eq!(
        count_kind(chat["blocks"].as_array().unwrap(), "user_message"),
        1,
        "a prompt whose durable copy could not be consumed must stay unseen"
    );
}

/// Steering preserves the active tool and joins feedback to the same turn.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queued_feedback_steers_without_cancelling_live_tools() {
    let ts = TestServer::start().await;
    start_new_with_env(
        &ts,
        "acp-steered-feedback",
        None,
        None,
        vec![("FAKE_ACP_STEERING".to_string(), "1".to_string())],
    )
    .await;

    let first = ts
        .client
        .post(
            "/api/sessions/prompt/create",
            json!({ "text": "toolwait:500:child work|say:first", "session": "acp-steered-feedback" }),
        )
        .await
        .unwrap();
    assert_eq!(first["queued"], false);

    let second = ts
        .client
        .post(
            "/api/sessions/prompt/create",
            json!({ "text": "say:second", "session": "acp-steered-feedback" }),
        )
        .await
        .unwrap();
    assert_eq!(second["queued"], true);
    assert_eq!(second["turn"], 0);

    let chat = poll_chat_state(
        &ts,
        "acp-steered-feedback",
        Duration::from_secs(10),
        |chat| {
            chat["live_turn"].is_null()
                && count_kind(chat["blocks"].as_array().unwrap(), "turn_end") == 1
        },
    )
    .await;
    assert!(chat["blocks"].as_array().unwrap().iter().any(|block| {
        block["turn"] == 0
            && block["kind"] == "user_message"
            && block["payload"]["text"] == "say:second"
            && block["payload"]["steered"] == true
    }));
    let blocks = chat["blocks"].as_array().unwrap();
    assert!(blocks.iter().any(|b| b["kind"] == "tool_call"
        && b["payload"]["title"] == "child work"
        && b["payload"]["status"] == "completed"));
    assert_eq!(count_kind(blocks, "user_message"), 2);
    assert!(chat["pending_inputs"].as_array().unwrap().is_empty());
    assert!(blocks
        .iter()
        .filter(|b| b["kind"] == "turn_end")
        .all(|b| b["payload"]["stop_reason"] == "end_turn"));
}

#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn declined_steering_keeps_the_cancellation_deadline() {
    for outcome in ["promptRequired", "error"] {
        let ts = TestServer::start().await;
        let id = "acp-steering-fallback";
        start_new_with_env(
            &ts,
            id,
            None,
            None,
            vec![
                ("FAKE_ACP_STEERING".into(), "1".into()),
                ("FAKE_ACP_STEERING_OUTCOME".into(), outcome.into()),
            ],
        )
        .await;
        ts.client
            .post(
                "/api/sessions/prompt/create",
                json!({ "session": id, "text": "wait:30000|say:stale" }),
            )
            .await
            .unwrap();
        ts.client
            .post(
                "/api/sessions/prompt/create",
                json!({ "session": id, "text": "say:feedback" }),
            )
            .await
            .unwrap();
        poll_chat_state(&ts, id, Duration::from_secs(5), |chat| {
            chat["pending_inputs"]
                .as_array()
                .is_some_and(|inputs| inputs.len() == 1 && inputs[0]["state"] == "queued")
        })
        .await;
        sqlx::query("UPDATE conversation_inbox SET interrupt_at = '2000-01-01T00:00:00.000Z' WHERE preferred_session_id = ? AND state = 'queued'")
            .bind(id).execute(&ts.state.db).await.unwrap();
        let chat = poll_chat(&ts, id, Duration::from_secs(10), |blocks| {
            count_kind(blocks, "turn_end") == 2
        })
        .await;
        let blocks = chat["blocks"].as_array().unwrap();
        assert!(
            blocks.iter().any(|b| b["turn"] == 0
                && b["kind"] == "turn_end"
                && b["payload"]["cancelled_by"] == "update_policy"),
            "{outcome}: {chat}"
        );
        assert_eq!(count_kind(blocks, "user_message"), 2);
        assert!(chat["pending_inputs"].as_array().unwrap().is_empty());
    }
}

#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unconfirmed_steering_is_not_automatically_replayed() {
    let ts = TestServer::start().await;
    let id = "acp-steering-uncertain";
    start_new_with_env(
        &ts,
        id,
        None,
        None,
        vec![
            ("FAKE_ACP_STEERING".into(), "1".into()),
            ("FAKE_ACP_STEERING_OUTCOME".into(), "failed".into()),
        ],
    )
    .await;
    ts.client
        .post(
            "/api/sessions/prompt/create",
            json!({ "session": id, "text": "toolwait:1500:child work|say:original" }),
        )
        .await
        .unwrap();
    ts.client
        .post(
            "/api/sessions/prompt/create",
            json!({ "session": id, "text": "say:feedback" }),
        )
        .await
        .unwrap();
    let uncertain = poll_chat(&ts, id, Duration::from_secs(5), |blocks| {
        blocks
            .iter()
            .any(|b| b["payload"]["delivery_uncertain"] == true)
    })
    .await;
    assert!(uncertain["pending_inputs"].as_array().unwrap().is_empty());
    sqlx::query("UPDATE conversation_inbox SET interrupt_at = '2000-01-01T00:00:00.000Z' WHERE preferred_session_id = ?")
        .bind(id).execute(&ts.state.db).await.unwrap();
    let chat = poll_chat_state(&ts, id, Duration::from_secs(5), |chat| {
        chat["live_turn"].is_null()
            && count_kind(chat["blocks"].as_array().unwrap(), "turn_end") == 1
    })
    .await;
    let blocks = chat["blocks"].as_array().unwrap();
    assert_eq!(count_kind(blocks, "user_message"), 2);
    assert!(blocks
        .iter()
        .any(|b| b["kind"] == "tool_call" && b["payload"]["status"] == "completed"));
    assert!(blocks
        .iter()
        .filter(|b| b["kind"] == "turn_end")
        .all(|b| b["payload"]["stop_reason"] == "end_turn"));
    assert!(!blocks.iter().any(|b| b["kind"] == "agent_message"
        && b["payload"]["text"]
            .as_str()
            .is_some_and(|text| text.contains("feedback"))));
}

#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn explicit_stop_and_send_settles_an_unacknowledged_steer() {
    let ts = TestServer::start().await;
    let id = "acp-stop-pending-steer";
    start_new_with_env(
        &ts,
        id,
        None,
        None,
        vec![
            ("FAKE_ACP_STEERING".into(), "1".into()),
            ("FAKE_ACP_STEERING_ACK_DELAY".into(), "3000".into()),
        ],
    )
    .await;
    ts.client
        .post(
            "/api/sessions/prompt/create",
            json!({ "session": id, "text": "wait:30000|say:original" }),
        )
        .await
        .unwrap();
    ts.client
        .post(
            "/api/sessions/prompt/create",
            json!({ "session": id, "text": "say:feedback" }),
        )
        .await
        .unwrap();
    poll_chat_state(&ts, id, Duration::from_secs(5), |chat| {
        chat["pending_inputs"][0]["state"] == "delivering"
    })
    .await;
    ts.client
        .post(
            "/api/sessions/prompt/create",
            json!({ "session": id, "text": "say:replacement", "send_now": true }),
        )
        .await
        .unwrap();
    let chat = poll_chat_state(&ts, id, Duration::from_secs(5), |chat| {
        chat["live_turn"].is_null()
            && count_kind(chat["blocks"].as_array().unwrap(), "turn_end") == 2
    })
    .await;
    let blocks = chat["blocks"].as_array().unwrap();
    assert!(blocks.iter().any(|b| b["kind"] == "user_message"
        && b["payload"]["text"] == "say:feedback"
        && b["payload"]["delivery_uncertain"] == true));
    assert!(blocks
        .iter()
        .any(|b| b["kind"] == "agent_message" && b["payload"]["text"] == "replacement"));
    assert!(chat["pending_inputs"].as_array().unwrap().is_empty());
}

#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_prompt_queue_preserves_work_and_survives_reattachment() {
    let ts = TestServer::start().await;
    let id = "acp-native-queue";
    start_new_with_env(
        &ts,
        id,
        None,
        None,
        vec![
            ("FAKE_ACP_STEERING".into(), "1".into()),
            ("FAKE_ACP_PROMPT_QUEUEING".into(), "1".into()),
        ],
    )
    .await;
    ts.client
        .post(
            "/api/sessions/prompt/create",
            json!({ "session": id, "text": "toolwait:1500:child work|say:original" }),
        )
        .await
        .unwrap();
    ts.client
        .post(
            "/api/sessions/prompt/create",
            json!({ "session": id, "text": "say:feedback", "files": ["README.md"] }),
        )
        .await
        .unwrap();
    poll_chat_state(&ts, id, Duration::from_secs(5), |chat| {
        chat["pending_inputs"][0]["state"] == "delivering"
            && chat["pending_inputs"][0]["input_method"] == "session/prompt"
    })
    .await;
    sqlx::query("UPDATE conversation_inbox SET interrupt_at = '2000-01-01T00:00:00.000Z' WHERE preferred_session_id = ?")
        .bind(id).execute(&ts.state.db).await.unwrap();
    assert!(ts.state.acp.stop(id));
    acp::attach(&ts.state.acp_ctx(), id).await.unwrap();
    let chat = poll_chat_state(&ts, id, Duration::from_secs(10), |chat| {
        chat["live_turn"].is_null()
            && count_kind(chat["blocks"].as_array().unwrap(), "turn_end") == 2
    })
    .await;
    let blocks = chat["blocks"].as_array().unwrap();
    assert_eq!(count_kind(blocks, "user_message"), 2, "{blocks:?}");
    assert!(blocks.iter().any(|b| b["kind"] == "tool_call"
        && b["payload"]["title"] == "child work"
        && b["payload"]["status"] == "completed"));
    assert!(blocks.iter().any(|b| b["kind"] == "user_message"
        && b["turn"] == 1
        && b["payload"]["resources"][0]["name"] == "README.md"));
    assert!(blocks
        .iter()
        .filter(|b| b["kind"] == "turn_end")
        .all(|b| b["payload"]["stop_reason"] == "end_turn"));
    assert!(chat["pending_inputs"].as_array().unwrap().is_empty());
}

/// The accepted input can land before its acknowledgement, including across
/// a host restart. Expiring the old deadline must not cancel and replay it.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delayed_steering_acknowledgement_survives_reattachment() {
    let ts = TestServer::start().await;
    let id = "acp-steering-recover";
    start_new_with_env(
        &ts,
        id,
        None,
        None,
        vec![
            ("FAKE_ACP_STEERING".into(), "1".into()),
            ("FAKE_ACP_STEERING_ACK_DELAY".into(), "1800".into()),
        ],
    )
    .await;
    ts.client
        .post(
            "/api/sessions/prompt/create",
            json!({ "session": id, "text": "toolwait:300:child work|say:original" }),
        )
        .await
        .unwrap();
    ts.client
        .post(
            "/api/sessions/prompt/create",
            json!({ "session": id, "text": "say:feedback" }),
        )
        .await
        .unwrap();
    poll_chat_state(&ts, id, Duration::from_secs(5), |chat| {
        chat["pending_inputs"][0]["state"] == "delivering"
            && chat["pending_inputs"][0]["input_method"] == "_session/steering"
    })
    .await;
    sqlx::query("UPDATE conversation_inbox SET interrupt_at = '2000-01-01T00:00:00.000Z' WHERE preferred_session_id = ?")
        .bind(id).execute(&ts.state.db).await.unwrap();
    assert!(ts.state.acp.stop(id));
    acp::attach(&ts.state.acp_ctx(), id).await.unwrap();
    let chat = poll_chat_state(&ts, id, Duration::from_secs(10), |chat| {
        chat["live_turn"].is_null()
            && count_kind(chat["blocks"].as_array().unwrap(), "turn_end") == 1
    })
    .await;
    let blocks = chat["blocks"].as_array().unwrap();
    assert_eq!(count_kind(blocks, "user_message"), 2, "{chat}");
    assert!(blocks
        .iter()
        .any(|b| b["kind"] == "user_message" && b["payload"]["steered"] == true && b["turn"] == 0));
    assert!(blocks
        .iter()
        .any(|b| b["kind"] == "tool_call" && b["payload"]["status"] == "completed"));
    assert!(blocks
        .iter()
        .filter(|b| b["kind"] == "turn_end")
        .all(|b| b["payload"]["stop_reason"] == "end_turn"));
    assert!(chat["pending_inputs"].as_array().unwrap().is_empty());
}

/// Opt-in smoke against a real adapter, using the same isolated server/relay
/// harness as the deterministic cases. No user's running session is touched.
#[ignore = "requires LOOM_STEERING_TEST_ADAPTER and provider credentials"]
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_agent_steering_preserves_active_work() {
    real_agent_steering_case("Run a shell command that creates .steering-started in the working directory, sleeps for 8 seconds, and prints ORIGINAL_DONE. Wait for the command to finish, then include ORIGINAL_DONE in your final reply.", &["Bash"]).await;
}

#[ignore = "requires LOOM_STEERING_TEST_ADAPTER and provider credentials"]
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_agent_steering_preserves_subagent_work() {
    real_agent_steering_case("Use the Agent tool to launch a Haiku subagent. Have it run a shell command that creates .steering-started in the working directory, sleeps for 8 seconds, and prints ORIGINAL_DONE, then report ORIGINAL_DONE. Wait for that subagent to finish and include ORIGINAL_DONE in your final reply. Do not run the command yourself.", &["Agent", "Task"]).await;
}

async fn real_agent_steering_case(task: &str, tool_names: &[&str]) {
    let ts = TestServer::start().await;
    let id = "acp-real-steering";
    make_session(&ts, id).await;
    let mut launch = transient_launch(&ts, vec![("CLAUDECODE".into(), String::new())]);
    launch.adapter_cmd = std::env::var("LOOM_STEERING_TEST_ADAPTER").unwrap();
    launch.initial_model =
        Some(std::env::var("LOOM_STEERING_TEST_MODEL").unwrap_or("haiku".into()));
    launch.mode = Some("bypassPermissions".into());
    launch.setup_timeout = Duration::from_secs(60);
    acp::start(&ts.state.acp_ctx(), id, launch).await.unwrap();
    let handle = ts.state.acp.get(id).unwrap();
    assert!(
        handle.metadata().prompt_queueing_supported,
        "the Claude adapter must advertise native prompt queueing"
    );
    let expected_turns = 2;
    handle
        .prompt(task.into(), Some("manual".into()), Vec::new())
        .await
        .unwrap();
    // ACP's pending tool notification precedes execution. The file proves
    // the actual command (inside the child for the subagent case) has started.
    tokio::time::timeout(Duration::from_secs(60), async {
        while !tokio::fs::try_exists(ts.repo_path().join(".steering-started"))
            .await
            .unwrap()
        {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("agent started the requested work");
    let snapshot = handle.subscribe_with_snapshot().await.unwrap().snapshot;
    let original_tool = snapshot.data["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| {
            tool["name"]
                .as_str()
                .is_some_and(|name| tool_names.contains(&name))
        })
        .unwrap_or_else(|| panic!("expected a live tool: {}", snapshot.data))["tool_call_id"]
        .clone();
    handle.prompt(
        "Also include STEERING_CONFIRMED in your final reply. Continue waiting for the existing command and complete the original task.".into(),
        Some("manual".into()), Vec::new(),
    ).await.unwrap();
    let chat = poll_chat_state(&ts, id, Duration::from_secs(120), |chat| {
        chat["live_turn"].is_null()
            && count_kind(chat["blocks"].as_array().unwrap(), "turn_end") == expected_turns
    })
    .await;
    let blocks = chat["blocks"].as_array().unwrap();
    assert_eq!(count_kind(blocks, "turn_end"), expected_turns, "{blocks:?}");
    assert!(
        blocks.iter().any(|b| b["kind"] == "user_message"
            && b["payload"]["text"]
                .as_str()
                .is_some_and(|text| text.contains("STEERING_CONFIRMED"))
            && b["turn"] == 1),
        "{blocks:?}"
    );
    assert!(
        blocks.iter().any(|b| b["kind"] == "tool_call"
            && b["payload"]["status"] == "completed"
            && b["payload"]["tool_call_id"] == original_tool),
        "{blocks:?}"
    );
    let replies: String = blocks
        .iter()
        .filter(|b| b["kind"] == "agent_message")
        .filter_map(|b| b["payload"]["text"].as_str())
        .collect();
    assert!(
        replies.contains("ORIGINAL_DONE") && replies.contains("STEERING_CONFIRMED"),
        "{chat}"
    );
    assert!(
        blocks
            .iter()
            .filter(|b| b["kind"] == "turn_end")
            .all(|b| b["payload"]["stop_reason"] == "end_turn"),
        "{chat}"
    );
    eprintln!(
        "Real-agent delivery: original tool preserved, no cancellation, both response markers."
    );
}

#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn force_queued_update_preserves_other_feedback_and_rejects_stale_keys() {
    for initial in ["prompt", "update", "stopped"] {
        let ts = TestServer::start().await;
        let id = "force-selected-update";
        start_new(&ts, id, None, None).await;
        let (route, input) = if initial == "update" {
            (
                "/api/channels/messages/create",
                json!({ "channel": id, "body": "wait:30000|say:unfinished" }),
            )
        } else {
            (
                "/api/sessions/prompt/create",
                json!({ "session": id, "text": "wait:30000|say:unfinished" }),
            )
        };
        ts.client.post(route, input).await.unwrap();
        if initial == "stopped" {
            ts.client
                .post("/api/sessions/interrupt", json!({ "session": id }))
                .await
                .unwrap();
        }
        // Queue human feedback directly when stopped so only the selected
        // update resumes the session, matching feedback left by an earlier Stop.
        loom::conversation_inbox::enqueue_prompt(
            &ts.state.db,
            id,
            "human feedback",
            Some("manual"),
            &[],
            true,
        )
        .await
        .unwrap();
        ts.client
            .post(
                "/api/channels/messages/create",
                json!({ "channel": id, "body": "older update", "urgency": "debug" }),
            )
            .await
            .unwrap();
        let selected = ts.client
            .post("/api/channels/messages/create", json!({ "channel": id, "body": "wait:30000|say:selected update", "urgency": "debug" }))
            .await
            .unwrap();
        let key = format!("channel:{}:{id}", selected["id"].as_str().unwrap());
        let sent = ts
            .client
            .post(
                "/api/sessions/prompt/create",
                json!({ "session": id, "text": "", "force_queued": true, "delivery_key": key }),
            )
            .await
            .unwrap();
        assert_eq!(sent["queued"], false);
        assert_eq!(sent["turn"], 1);
        let snapshot = ts
            .client
            .post("/api/sessions/chat", json!({ "session": id }))
            .await
            .unwrap();
        assert_eq!(snapshot["live_turn"], 1);
        assert_eq!(editable_text(&snapshot), Some("human feedback"));
        assert_eq!(snapshot["pending_inputs"].as_array().unwrap().len(), 2);
        let opening = snapshot["blocks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|block| block["turn"] == 1 && block["kind"] == "user_message")
            .unwrap();
        assert_eq!(opening["payload"]["delivery_key"], key);
        assert_eq!(opening["payload"]["source_channel_id"], id);
        assert_eq!(opening["payload"]["source_message_id"], selected["id"]);
        let retry = reqwest::Client::new()
            .post(format!("http://{}/api/sessions/prompt/create", ts.addr))
            .json(&json!({ "session": id, "text": "", "force_queued": true, "delivery_key": key }))
            .send()
            .await
            .unwrap();
        assert_eq!(retry.status(), reqwest::StatusCode::CONFLICT);
        let snapshot = ts
            .client
            .post("/api/sessions/chat", json!({ "session": id }))
            .await
            .unwrap();
        assert_eq!(snapshot["live_turn"], 1);
        ts.client
            .post("/api/sessions/interrupt", json!({ "session": id }))
            .await
            .unwrap();
    }
}

#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn force_queued_update_waits_for_compaction() {
    let ts = TestServer::start().await;
    let id = "force-update-compaction";
    start_new_with_env(
        &ts,
        id,
        None,
        None,
        vec![("FAKE_ACP_COMPACT_DELAY".to_string(), "1500".to_string())],
    )
    .await;
    ts.client
        .post(
            "/api/sessions/prompt/create",
            json!({ "session": id, "text": "/compact keep task" }),
        )
        .await
        .unwrap();
    let update = ts
        .client
        .post(
            "/api/channels/messages/create",
            json!({ "channel": id, "body": "say:after compaction" }),
        )
        .await
        .unwrap();
    let key = format!("channel:{}:{id}", update["id"].as_str().unwrap());
    let sent = ts
        .client
        .post(
            "/api/sessions/prompt/create",
            json!({ "session": id, "text": "", "force_queued": true, "delivery_key": key }),
        )
        .await
        .unwrap();
    assert_eq!(sent["queued"], true);
    assert_eq!(sent["turn"], 0);
    let chat = poll_chat(&ts, id, Duration::from_secs(5), |blocks| {
        count_kind(blocks, "turn_end") >= 2
    })
    .await;
    let blocks = chat["blocks"].as_array().unwrap();
    assert!(blocks
        .iter()
        .filter(|block| block["kind"] == "turn_end")
        .all(|block| block["payload"]["stop_reason"] == "end_turn"));
    assert!(blocks
        .iter()
        .any(|block| block["kind"] == "agent_message"
            && block["payload"]["text"] == "after compaction"));
}

/// Sending the durable queue now cancels the current turn and starts one normal
/// prompt with the combined feedback.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn prompt_stops_and_sends_the_durable_queue() {
    let ts = TestServer::start().await;
    start_new(&ts, "acp-stop-and-send", None, None).await;

    ts.client
        .post(
            "/api/sessions/prompt/create",
            json!({ "text": "wait:1200|say:first", "session": "acp-stop-and-send" }),
        )
        .await
        .unwrap();
    let queued = ts
        .client
        .post(
            "/api/sessions/prompt/create",
            json!({ "text": "say:feedback", "session": "acp-stop-and-send" }),
        )
        .await
        .unwrap();
    assert_eq!(queued["queued"], true, "response: {queued}");

    let sent = ts
        .client
        .post(
            "/api/sessions/prompt/create",
            json!({ "text": "", "force_queued": true, "session": "acp-stop-and-send" }),
        )
        .await
        .unwrap();
    assert_eq!(sent["queued"], false);

    assert!(
        !loom::conversation_inbox::pending_inputs(&ts.state.db, "acp-stop-and-send")
            .await
            .unwrap()
            .iter()
            .any(|input| input.editable)
    );

    let chat = poll_chat(
        &ts,
        "acp-stop-and-send",
        Duration::from_secs(10),
        |blocks| {
            blocks.iter().any(|block| {
                block["kind"] == "agent_message" && block["payload"]["text"] == "feedback"
            })
        },
    )
    .await;
    assert!(chat["blocks"].as_array().unwrap().iter().any(|block| {
        block["kind"] == "turn_end" && block["payload"]["stop_reason"] == "cancelled"
    }));
}

/// The launch goal turn is ordinary work for an explicit send. Stop & send,
/// and sending a queued input now, must cancel it and start the message —
/// not leave the message stranded in the queue behind a turn that may run
/// for hours (Slack follow-ups take the Stop & send path).
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn explicit_sends_interrupt_the_launch_goal_turn() {
    for force_queued in [false, true] {
        let ts = TestServer::start().await;
        let id = if force_queued {
            "acp-goal-force"
        } else {
            "acp-goal-send-now"
        };
        start_new(&ts, id, None, Some("wait:30000|say:goal-finished")).await;

        let sent = if force_queued {
            let queued = ts
                .client
                .post(
                    "/api/sessions/prompt/create",
                    json!({ "text": "say:follow-up", "session": id }),
                )
                .await
                .unwrap();
            assert_eq!(queued["queued"], true, "response: {queued}");
            let key = loom::conversation_inbox::pending_inputs(&ts.state.db, id)
                .await
                .unwrap()[0]
                .delivery_key
                .clone();
            ts.client
                .post(
                    "/api/sessions/prompt/create",
                    json!({ "text": "", "force_queued": true, "delivery_key": key, "session": id }),
                )
                .await
                .unwrap()
        } else {
            ts.client
                .post(
                    "/api/sessions/prompt/create",
                    json!({ "text": "say:follow-up", "send_now": true, "session": id }),
                )
                .await
                .unwrap()
        };
        assert_eq!(sent["queued"], false, "response: {sent}");
        assert_eq!(sent["turn"], 1, "the message opens the next turn");

        let chat = poll_chat(&ts, id, Duration::from_secs(10), |blocks| {
            blocks.iter().any(|block| {
                block["kind"] == "agent_message" && block["payload"]["text"] == "follow-up"
            })
        })
        .await;
        assert!(
            chat["pending_inputs"].as_array().unwrap().is_empty(),
            "{chat}"
        );
        let blocks = chat["blocks"].as_array().unwrap();
        assert!(blocks.iter().any(|block| {
            block["turn"] == 0
                && block["kind"] == "turn_end"
                && block["payload"]["stop_reason"] == "cancelled"
        }));
        assert!(
            blocks.iter().any(|block| {
                block["turn"] == 1
                    && block["kind"] == "user_message"
                    && block["payload"]["text"] == "say:follow-up"
            }),
            "a person's explicit send carries no interruption note: {chat}"
        );
    }
}

/// A queued prompt waits for the turn boundary only as long as a normal
/// session update: once due, the inbox tick interrupts the turn, tells the
/// agent to continue its task, and leaves automatic delivery running.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn overdue_queued_prompt_interrupts_ordinary_work() {
    let ts = TestServer::start().await;
    let id = "acp-overdue-prompt";
    start_new(&ts, id, None, None).await;

    ts.client
        .post(
            "/api/sessions/prompt/create",
            json!({ "text": "wait:30000|say:stale-work", "session": id }),
        )
        .await
        .unwrap();
    let queued = ts
        .client
        .post(
            "/api/sessions/prompt/create",
            json!({ "text": "say:queued-feedback", "session": id }),
        )
        .await
        .unwrap();
    assert_eq!(queued["queued"], true, "response: {queued}");
    let pending = loom::conversation_inbox::pending_inputs(&ts.state.db, id)
        .await
        .unwrap();
    assert!(
        pending[0].interrupt_at.is_some(),
        "a queued prompt carries an interrupt deadline: {pending:?}"
    );

    // Advance the durable deadline; the periodic tick must deliver it.
    sqlx::query(
        "UPDATE conversation_inbox SET interrupt_at = '2000-01-01T00:00:00.000Z'
         WHERE preferred_session_id = ?",
    )
    .bind(id)
    .execute(&ts.state.db)
    .await
    .unwrap();
    let chat = poll_chat(&ts, id, Duration::from_secs(10), |blocks| {
        count_kind(blocks, "turn_end") >= 2
    })
    .await;
    let blocks = chat["blocks"].as_array().unwrap();
    assert!(blocks.iter().any(|block| block["turn"] == 0
        && block["kind"] == "turn_end"
        && block["payload"]["stop_reason"] == "cancelled"
        && block["payload"]["cancelled_by"] == "update_policy"));
    let delivered = blocks
        .iter()
        .find(|block| block["turn"] == 1 && block["kind"] == "user_message")
        .unwrap_or_else(|| panic!("the queued prompt's turn: {chat}"));
    assert_eq!(delivered["payload"]["by"], "manual");
    let text = delivered["payload"]["text"].as_str().unwrap();
    assert!(text.starts_with("say:queued-feedback"), "{text}");
    assert!(text.contains("continue your task"), "{text}");
    assert!(!loom::chat::latest_turn_was_user_stopped(&ts.state.db, id)
        .await
        .unwrap());
}

/// `sessions.prompt.defer` cancels a queued prompt's auto-send: the deadline
/// clears, the running turn finishes on its own, and the input is delivered
/// at that turn boundary without the interruption note a policy
/// cancellation would add.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deferred_queued_prompt_waits_for_the_turn_boundary() {
    let ts = TestServer::start().await;
    let id = "acp-deferred-prompt";
    start_new(&ts, id, None, None).await;

    ts.client
        .post(
            "/api/sessions/prompt/create",
            json!({ "text": "wait:2500|say:stale-work", "session": id }),
        )
        .await
        .unwrap();
    ts.client
        .post(
            "/api/sessions/prompt/create",
            json!({ "text": "say:queued-feedback", "session": id }),
        )
        .await
        .unwrap();
    let pending = loom::conversation_inbox::pending_inputs(&ts.state.db, id)
        .await
        .unwrap();
    assert!(
        pending[0].interrupt_at.is_some(),
        "a queued prompt carries an interrupt deadline: {pending:?}"
    );
    let key = pending[0].delivery_key.clone();

    let deferred = ts
        .client
        .post(
            "/api/sessions/prompt/defer",
            json!({ "delivery_key": key, "session": id }),
        )
        .await
        .unwrap();
    assert_eq!(deferred["delivery_key"], key, "response: {deferred}");
    let pending = loom::conversation_inbox::pending_inputs(&ts.state.db, id)
        .await
        .unwrap();
    assert_eq!(pending[0].interrupt_at, None, "{pending:?}");
    assert!(
        !loom::conversation_inbox::has_due_input(&ts.state.db, id, None)
            .await
            .unwrap()
    );
    assert!(ts
        .client
        .post(
            "/api/sessions/prompt/defer",
            json!({ "delivery_key": format!("{key}:gone"), "session": id }),
        )
        .await
        .is_err());

    let chat = poll_chat(&ts, id, Duration::from_secs(10), |blocks| {
        let finished_naturally = blocks.iter().any(|block| {
            block["turn"] == 0
                && block["kind"] == "turn_end"
                && block["payload"]["stop_reason"] != "cancelled"
        });
        let delivered = blocks
            .iter()
            .any(|block| block["turn"] == 1 && block["kind"] == "user_message");
        finished_naturally && delivered
    })
    .await;
    let blocks = chat["blocks"].as_array().unwrap();
    let delivered = blocks
        .iter()
        .find(|block| block["turn"] == 1 && block["kind"] == "user_message")
        .unwrap_or_else(|| panic!("the queued prompt's turn: {chat}"));
    let text = delivered["payload"]["text"].as_str().unwrap();
    assert_eq!(
        text, "say:queued-feedback",
        "delivered at the boundary without an interruption note"
    );
}

/// User-console feedback is immediate. Without steering support, that is one
/// atomic stop-and-replace operation rather than a queue write followed by a
/// second promotion request.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn prompt_send_now_restarts_an_unsteerable_live_turn() {
    let ts = TestServer::start().await;
    start_new(&ts, "acp-prompt-now", None, None).await;

    ts.client
        .post(
            "/api/sessions/prompt/create",
            json!({ "text": "wait:1200|say:stale", "session": "acp-prompt-now" }),
        )
        .await
        .unwrap();
    let sent = ts
        .client
        .post(
            "/api/sessions/prompt/create",
            json!({ "text": "say:replacement", "send_now": true, "session": "acp-prompt-now" }),
        )
        .await
        .unwrap();
    assert_eq!(sent["queued"], false, "response: {sent}");
    assert_eq!(sent["turn"], 1, "the replacement opens the next turn");

    let chat = poll_chat(&ts, "acp-prompt-now", Duration::from_secs(10), |blocks| {
        blocks.iter().any(|block| {
            block["kind"] == "agent_message" && block["payload"]["text"] == "replacement"
        })
    })
    .await;
    assert!(editable_text(&chat).is_none());
    let blocks = chat["blocks"].as_array().unwrap();
    assert!(blocks.iter().any(|block| {
        block["turn"] == 0
            && block["kind"] == "turn_end"
            && block["payload"]["stop_reason"] == "cancelled"
    }));
    assert!(blocks.iter().any(|block| {
        block["turn"] == 1
            && block["kind"] == "user_message"
            && block["payload"]["text"] == "say:replacement"
    }));
}

/// A replacement prompt must wait for the adapter to acknowledge the cancelled
/// prompt. Dispatched too early, an adapter with a single active prompt rejects
/// it and the replacement turn dies before the model runs.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn send_now_waits_for_the_cancelled_prompt_before_dispatching() {
    let ts = TestServer::start().await;
    start_new_with_env(
        &ts,
        "acp-prompt-race",
        None,
        None,
        vec![("FAKE_ACP_SINGLE_PROMPT".to_string(), "1".to_string())],
    )
    .await;

    ts.client
        .post(
            "/api/sessions/prompt/create",
            json!({ "text": "wait:3000|say:stale", "session": "acp-prompt-race" }),
        )
        .await
        .unwrap();
    let sent = ts
        .client
        .post(
            "/api/sessions/prompt/create",
            json!({ "text": "say:replacement", "send_now": true, "session": "acp-prompt-race" }),
        )
        .await
        .unwrap();
    assert_eq!(sent["queued"], false, "response: {sent}");

    let chat = poll_chat(&ts, "acp-prompt-race", Duration::from_secs(10), |blocks| {
        blocks.iter().any(|block| {
            block["kind"] == "agent_message" && block["payload"]["text"] == "replacement"
        })
    })
    .await;
    let blocks = chat["blocks"].as_array().unwrap();
    assert!(blocks.iter().any(|block| {
        block["turn"] == 0
            && block["kind"] == "turn_end"
            && block["payload"]["stop_reason"] == "cancelled"
    }));
    assert!(
        !blocks.iter().any(|block| {
            block["turn"] == 1
                && block["kind"] == "turn_end"
                && block["payload"]["stop_reason"] == "error"
        }),
        "the replacement raced the cancelled prompt: {chat}"
    );
}

/// Compaction mutates provider-owned conversation state and must finish at its
/// normal prompt-response boundary. Immediate user input becomes durable
/// next-turn feedback, including after Loom re-attaches to the live adapter.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn prompt_send_now_waits_for_live_compaction() {
    let ts = TestServer::start().await;
    let id = "acp-compact-queue";
    start_new_with_env(
        &ts,
        id,
        None,
        None,
        vec![("FAKE_ACP_COMPACT_DELAY".to_string(), "1500".to_string())],
    )
    .await;

    ts.client
        .post(
            "/api/sessions/prompt/create",
            json!({ "session": id, "text": "/compact preserve task context" }),
        )
        .await
        .unwrap();
    let inflight = session_mod::get(&ts.state.db, id)
        .await
        .unwrap()
        .unwrap()
        .acp_inflight
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&inflight).unwrap()["compaction"],
        true
    );

    // Model a Loom-side restart while the provider keeps compacting. The
    // durable in-flight marker must preserve the no-interrupt rule.
    assert!(ts.state.acp.stop(id), "the compaction task was running");
    acp::attach(&ts.state.acp_ctx(), id)
        .await
        .expect("re-attach succeeds");

    let sent = ts
        .client
        .post(
            "/api/sessions/prompt/create",
            json!({ "session": id, "text": "say:after compaction", "send_now": true }),
        )
        .await
        .unwrap();
    assert_eq!(sent["queued"], true, "response: {sent}");
    assert_eq!(sent["turn"], 0);
    // Promoting the visible queue is still follow-up delivery, not an explicit
    // request to abort the provider's compaction.
    let forced = ts
        .client
        .post(
            "/api/sessions/prompt/create",
            json!({ "session": id, "text": "", "force_queued": true }),
        )
        .await
        .unwrap();
    assert_eq!(forced["queued"], true, "response: {forced}");
    assert_eq!(forced["turn"], 0);

    let chat = poll_chat_state(&ts, id, Duration::from_secs(10), |chat| {
        let blocks = chat["blocks"].as_array().unwrap();
        chat["live_turn"].is_null()
            && blocks.iter().any(|block| {
                block["turn"] == 1
                    && block["kind"] == "agent_message"
                    && block["payload"]["text"] == "after compaction"
            })
    })
    .await;
    assert!(editable_text(&chat).is_none());
    let blocks = chat["blocks"].as_array().unwrap();
    assert!(blocks.iter().any(|block| {
        block["turn"] == 0
            && block["kind"] == "turn_end"
            && block["payload"]["stop_reason"] == "end_turn"
    }));
    assert!(!blocks.iter().any(|block| {
        block["turn"] == 0
            && block["kind"] == "turn_end"
            && block["payload"]["stop_reason"] == "cancelled"
    }));
}

/// Cross-session `sessions.send` is control-plane input, not ordinary composer
/// feedback. It cancels a live turn and starts the message immediately instead
/// of leaving it in the durable next-turn queue.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_send_restarts_a_live_turn() {
    let ts = TestServer::start().await;
    start_new(&ts, "acp-send-restart", None, None).await;

    ts.client
        .post(
            "/api/sessions/prompt/create",
            json!({ "text": "wait:1200|say:stale", "session": "acp-send-restart" }),
        )
        .await
        .unwrap();
    let sent = ts
        .client
        .post(
            "/api/sessions/send",
            json!({ "text": "say:take this now", "session": "acp-send-restart" }),
        )
        .await
        .unwrap();
    assert_eq!(sent["queued"], false, "response: {sent}");
    assert_eq!(sent["turn"], 1, "the replacement opens the next turn");

    let chat = poll_chat(&ts, "acp-send-restart", Duration::from_secs(10), |blocks| {
        blocks.iter().any(|block| {
            block["kind"] == "agent_message" && block["payload"]["text"] == "take this now"
        })
    })
    .await;
    assert!(editable_text(&chat).is_none());
    let blocks = chat["blocks"].as_array().unwrap();
    assert!(blocks.iter().any(|block| {
        block["turn"] == 0
            && block["kind"] == "turn_end"
            && block["payload"]["stop_reason"] == "cancelled"
    }));
    assert!(blocks.iter().any(|block| {
        block["turn"] == 1
            && block["kind"] == "user_message"
            && block["payload"]["text"] == "say:take this now"
    }));
}

/// User-console feedback remains preemptive when the adapter advertises its
/// private steering extension. An `injected` response only proves the adapter
/// queued the message; the model can still enter a long tool call before it
/// observes that input, so immediate delivery must stop and replace the turn.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn prompt_send_now_restarts_a_steerable_live_turn() {
    let ts = TestServer::start().await;
    start_new_with_env(
        &ts,
        "acp-prompt-steer",
        None,
        None,
        vec![("FAKE_ACP_STEERING".to_string(), "1".to_string())],
    )
    .await;

    ts.client
        .post(
            "/api/sessions/prompt/create",
            json!({ "text": "wait:1200|say:first", "session": "acp-prompt-steer" }),
        )
        .await
        .unwrap();
    let sent = ts
        .client
        .post(
            "/api/sessions/prompt/create",
            json!({ "text": "say:injected", "send_now": true, "session": "acp-prompt-steer" }),
        )
        .await
        .unwrap();
    assert_eq!(sent["queued"], false, "response: {sent}");
    assert_eq!(sent["turn"], 1, "the replacement opens the next turn");

    let chat = poll_chat(&ts, "acp-prompt-steer", Duration::from_secs(10), |blocks| {
        blocks
            .iter()
            .any(|block| block["kind"] == "agent_message" && block["payload"]["text"] == "injected")
    })
    .await;
    let blocks = chat["blocks"].as_array().unwrap();
    assert!(blocks.iter().any(|block| {
        block["turn"] == 0
            && block["kind"] == "turn_end"
            && block["payload"]["stop_reason"] == "cancelled"
    }));
    assert!(blocks.iter().any(|block| {
        block["turn"] == 1
            && block["kind"] == "user_message"
            && block["payload"]["text"] == "say:injected"
            && block["payload"].get("steered").is_none()
    }));
}

/// User-console feedback stops and replaces a tool-blocked turn without probing
/// the adapter's private steering extension first.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn prompt_send_now_restarts_a_tool_blocked_live_turn() {
    let ts = TestServer::start().await;
    start_new_with_env(
        &ts,
        "acp-prompt-tool",
        None,
        None,
        vec![("FAKE_ACP_STEERING".to_string(), "1".to_string())],
    )
    .await;
    let mut events = ts
        .state
        .acp
        .get("acp-prompt-tool")
        .expect("task registered")
        .subscribe();

    ts.client
        .post(
            "/api/sessions/prompt/create",
            json!({ "text": "toolwait:3000:PR monitor|say:stale", "session": "acp-prompt-tool" }),
        )
        .await
        .unwrap();
    drain_events(&mut events, Duration::from_secs(5), |event| {
        event.event == "tool"
            && event.data["title"] == "PR monitor"
            && event.data["status"] == "in_progress"
    })
    .await;

    let sent = ts
        .client
        .post(
            "/api/sessions/prompt/create",
            json!({ "text": "say:replacement", "send_now": true, "session": "acp-prompt-tool" }),
        )
        .await
        .unwrap();
    assert_eq!(sent["queued"], false, "response: {sent}");
    assert_eq!(sent["turn"], 1, "the replacement opens the next turn");

    let chat = poll_chat(&ts, "acp-prompt-tool", Duration::from_secs(10), |blocks| {
        blocks.iter().any(|block| {
            block["kind"] == "agent_message" && block["payload"]["text"] == "replacement"
        })
    })
    .await;
    let blocks = chat["blocks"].as_array().unwrap();
    assert!(blocks.iter().any(|block| {
        block["turn"] == 0
            && block["kind"] == "turn_end"
            && block["payload"]["stop_reason"] == "cancelled"
    }));
    assert!(blocks.iter().any(|block| {
        block["turn"] == 1
            && block["kind"] == "user_message"
            && block["payload"]["text"] == "say:replacement"
            && block["payload"].get("steered").is_none()
    }));
}

/// External `sessions.send` input always stops and starts a normal ACP turn, even when
/// the adapter advertises private steering.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_send_restarts_a_steerable_live_turn() {
    let ts = TestServer::start().await;
    start_new_with_env(
        &ts,
        "acp-send-steerable",
        None,
        None,
        vec![("FAKE_ACP_STEERING".to_string(), "1".to_string())],
    )
    .await;

    ts.client
        .post(
            "/api/sessions/prompt/create",
            json!({ "text": "wait:1200|say:stale", "session": "acp-send-steerable" }),
        )
        .await
        .unwrap();
    let sent = ts
        .client
        .post(
            "/api/sessions/send",
            json!({ "text": "say:external", "session": "acp-send-steerable" }),
        )
        .await
        .unwrap();
    assert_eq!(sent["queued"], false, "response: {sent}");
    assert_eq!(sent["turn"], 1, "external input opens the next turn");

    let chat = poll_chat(
        &ts,
        "acp-send-steerable",
        Duration::from_secs(10),
        |blocks| {
            blocks.iter().any(|block| {
                block["kind"] == "agent_message" && block["payload"]["text"] == "external"
            })
        },
    )
    .await;
    let blocks = chat["blocks"].as_array().unwrap();
    assert!(blocks.iter().any(|block| {
        block["turn"] == 0
            && block["kind"] == "turn_end"
            && block["payload"]["stop_reason"] == "cancelled"
    }));
    assert!(blocks.iter().any(|block| {
        block["turn"] == 1
            && block["kind"] == "user_message"
            && block["payload"]["text"] == "say:external"
            && block["payload"].get("steered").is_none()
    }));
}

/// Composer-selected files are resolved inside the worktree and forwarded as
/// ACP resource_link blocks, not left as adapter-specific `@file` prose.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn prompt_forwards_validated_file_resources() {
    let ts = TestServer::start().await;
    start_new(&ts, "acp-resources", None, None).await;
    let session = session_mod::get(&ts.state.db, "acp-resources")
        .await
        .unwrap()
        .unwrap();
    tokio::fs::write(Path::new(&session.work_dir).join("context.txt"), "context")
        .await
        .unwrap();

    let sent = ts
        .client
        .post(
            "/api/sessions/prompt/create",
            json!({ "text": "resources", "files": ["context.txt"], "session": "acp-resources" }),
        )
        .await
        .unwrap();
    assert_eq!(sent["queued"], false);
    let chat = poll_chat(&ts, "acp-resources", Duration::from_secs(10), |blocks| {
        blocks
            .iter()
            .any(|b| b["kind"] == "agent_message" && b["payload"]["text"] == "context.txt")
    })
    .await;
    assert!(chat["blocks"].as_array().unwrap().iter().any(|b| {
        b["kind"] == "user_message" && b["payload"]["resources"][0]["name"] == "context.txt"
    }));
}

/// An adapter that streams a burst of prose and dies without answering the
/// prompt: every chunk must reach the journal before the task ends the turn
/// on the agent's exit. The bridge's end-of-stream sentinel is what orders
/// that drain — a task that exited on the transport's EOF alone would lose
/// whatever still sat between the pump and the journal.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_adapter_exit_mid_burst_journals_every_trailing_frame() {
    let ts = TestServer::start().await;
    let id = "acp-burst-exit";
    start_new(&ts, id, None, None).await;

    ts.client
        .post(
            "/api/sessions/prompt/create",
            json!({ "text": "burstexit:8|say:never", "session": id }),
        )
        .await
        .unwrap();

    // The task ends the turn on the agent's exit; the turn-end block proves
    // the task observed the exit at all.
    poll_chat(&ts, id, Duration::from_secs(10), |blocks| {
        blocks.iter().any(|block| block["kind"] == "turn_end")
    })
    .await;

    let chat = ts
        .client
        .post("/api/sessions/chat", json!({ "session": id }))
        .await
        .unwrap();
    let blocks = chat["blocks"].as_array().unwrap();
    let burst = blocks
        .iter()
        .find(|block| block["kind"] == "agent_message")
        .expect("the burst's prose reached the journal");
    assert_eq!(
        burst["payload"]["text"].as_str().unwrap(),
        "burst-0 burst-1 burst-2 burst-3 burst-4 burst-5 burst-6 burst-7 ",
        "every trailing frame was journaled before the task ended"
    );
    assert!(
        blocks
            .iter()
            .any(|block| block["kind"] == "turn_end" && block["payload"]["stop_reason"] == "error"),
        "the agent's exit settled the live turn as an error"
    );
}

/// 4b. An adapter request loom does not implement must be answered
///     method-not-found — and, because the bridge pushed a seq for its
///     frame, the answer path must consume that seq too: the content
///     streamed after the request journals normally, and the ack cursor
///     reaches the relay's last spooled frame instead of lagging one
///     frame behind for the rest of the session.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unsupported_agent_request_is_answered_without_desyncing_the_ack_pairing() {
    let ts = TestServer::start().await;
    let id = "acp-unsupported-request";
    start_new(&ts, id, None, None).await;

    ts.client
        .post(
            "/api/sessions/prompt/create",
            json!({ "text": "unsupported|say:after-the-request", "session": id }),
        )
        .await
        .unwrap();

    let chat = poll_chat(&ts, id, Duration::from_secs(10), |blocks| {
        blocks.iter().any(|b| b["kind"] == "turn_end")
    })
    .await;
    let blocks = chat["blocks"].as_array().unwrap();
    let message = blocks
        .iter()
        .find(|b| b["kind"] == "agent_message")
        .expect("the prose around the request reached the journal");
    let text = message["payload"]["text"].as_str().unwrap();
    assert!(
        text.contains("unsupported answered"),
        "the client answered the unsupported request: {text}"
    );
    assert!(
        text.contains("after-the-request"),
        "the content after the request streamed intact: {text}"
    );

    // The ack cursor must reach the relay's high-water mark: a stranded seq
    // (a frame answered inline without consuming its queue entry) offsets
    // every later pairing and leaves the cursor one frame behind forever.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let (acked, spooled) = loop {
        let session = session_mod::get(&ts.state.db, id).await.unwrap().unwrap();
        let acked = session.acp_ack_seq.max(0) as u64;
        let mut relay = tapestry::Client::connect(&format!("weaver-{id}"))
            .await
            .unwrap();
        let spooled = relay.ping().await.unwrap().spooled;
        if acked == spooled || tokio::time::Instant::now() >= deadline {
            break (acked, spooled);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert_eq!(
        acked, spooled,
        "the ack cursor reaches the relay's last spooled frame"
    );
}

/// 5. Crash recovery: stop the loom-side task mid-turn, re-attach, and the
///    replayed frames re-ingest with no duplicate blocks and an advanced cursor.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn crash_recovery_replays_without_duplicates() {
    let ts = TestServer::start().await;
    start_new(&ts, "acp-crash", None, None).await;

    ts.client
        .post(
            "/api/sessions/prompt/create",
            json!({ "text": "say:recovered|wait:1500", "session": "acp-crash" }),
        )
        .await
        .unwrap();

    // Let the message chunks stream (buffered, not flushed) while the turn waits.
    tokio::time::sleep(Duration::from_millis(350)).await;
    let before = session_mod::get(&ts.state.db, "acp-crash")
        .await
        .unwrap()
        .unwrap();

    // Let the relay finish the turn while Loom is disconnected, so the
    // replacement receives only replayed frames until the next prompt.
    let mut relay = tapestry::Client::connect(&before.term_session)
        .await
        .unwrap();
    let spool_before = relay.ping().await.unwrap().spooled;
    assert!(ts.state.acp.stop("acp-crash"), "a task was running");
    tokio::time::timeout(Duration::from_secs(5), async {
        while relay.ping().await.unwrap().spooled <= spool_before {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("relay spools the turn response while Loom is disconnected");

    // Re-attach: replay from the persisted cursor.
    acp::attach(&ts.state.acp_ctx(), "acp-crash")
        .await
        .expect("re-attach succeeds");

    let chat = poll_chat(&ts, "acp-crash", Duration::from_secs(10), |blocks| {
        blocks.iter().any(|b| b["kind"] == "turn_end")
    })
    .await;
    let blocks = chat["blocks"].as_array().unwrap();

    // No duplicates: the UNIQUE(session,turn,seq) key held, and recovery did not
    // re-journal committed blocks at fresh seqs.
    assert_eq!(count_kind(blocks, "user_message"), 1, "one user_message");
    assert_eq!(
        count_kind(blocks, "agent_message"),
        1,
        "one agent_message (no dup)"
    );
    assert_eq!(count_kind(blocks, "turn_end"), 1, "one turn_end (no dup)");
    assert!(
        blocks
            .iter()
            .any(|b| b["kind"] == "agent_message" && b["payload"]["text"] == "recovered"),
        "the buffered message rebuilt intact"
    );

    // The ack persists just *after* the block it completes commits (block-boundary
    // acking: never ack a frame until its journal write lands), so the cursor
    // advance trails the visible `turn_end` block — poll for it to settle.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let after = loop {
        let s = session_mod::get(&ts.state.db, "acp-crash")
            .await
            .unwrap()
            .unwrap();
        if s.acp_ack_seq > before.acp_ack_seq || tokio::time::Instant::now() >= deadline {
            break s;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert!(
        after.acp_ack_seq > before.acp_ack_seq,
        "the ack cursor advanced across recovery ({} -> {})",
        before.acp_ack_seq,
        after.acp_ack_seq
    );
    assert_eq!(
        after.last_activity_at, before.last_activity_at,
        "replayed output preserves the idle clock"
    );

    ts.client
        .post(
            "/api/sessions/prompt/create",
            json!({ "text": "say:fresh", "session": "acp-crash" }),
        )
        .await
        .unwrap();
    poll_chat(&ts, "acp-crash", Duration::from_secs(10), |blocks| {
        count_kind(blocks, "turn_end") == 2
    })
    .await;
    let fresh = session_mod::get(&ts.state.db, "acp-crash")
        .await
        .unwrap()
        .unwrap();
    assert!(fresh.last_activity_at > after.last_activity_at);
}

/// Losing only Loom's relay subscription must not leave a session claiming it
/// is live while every prompt route has already lost its ACP task.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn relay_disconnect_detaches_the_session_with_recovery_feedback() {
    let ts = TestServer::start().await;
    let id = "acp-relay-disconnect";
    start_new(&ts, id, None, None).await;
    let session = session_mod::get(&ts.state.db, id).await.unwrap().unwrap();
    ts.client
        .post(
            "/api/sessions/prompt/create",
            json!({
                "text": "say:before-disconnect|usage:1:10|wait:1000|say:after-disconnect",
                "session": id
            }),
        )
        .await
        .unwrap();
    poll_chat(&ts, id, Duration::from_secs(10), |blocks| {
        blocks.iter().any(|block| block["kind"] == "usage")
    })
    .await;

    // Tapestry permits one live relay subscriber. A replacement subscriber
    // evicts Loom's driver while leaving the relay and ACP child alive — the
    // production failure this test reproduces.
    let _replacement = backend::subscribe_relay(&session.term_session, 0)
        .await
        .expect("replacement relay subscriber connects");

    let view = poll_view(&ts, id, Duration::from_secs(10), |view| {
        view["status"] == "orphaned" && branch_tag_value(view, "runtime") == "attention"
    })
    .await;
    assert!(!ts.state.acp.is_live(id), "the disconnected task is gone");
    assert!(
        backend::has_session(&session.term_session).await,
        "the relay child remains available for adoption"
    );
    let runtime = view["branch"]["tags"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tag| tag["key"] == "runtime")
        .unwrap();
    assert_eq!(runtime["set_by"], "loom");
    assert!(runtime["note"]
        .as_str()
        .unwrap()
        .contains("select Adopt to reconnect"));

    // `peek` and the maximal `limit` keep this read equivalent to the unbounded,
    // marker-preserving listing this assertion was written against.
    let messages = ts
        .client
        .post(
            "/api/channels/messages/list",
            json!({
                "channel": id,
                "kinds": [],
                "limit": weaver_api::CHANNEL_MESSAGE_LIMIT_MAX,
                "peek": true,
                "branch": ""
            }),
        )
        .await
        .unwrap();
    assert!(messages.as_array().unwrap().iter().any(|message| {
        message["kind"] == "status"
            && message["urgency"] == "attention"
            && message["author_kind"] == "system"
            && message["body"]
                .as_str()
                .is_some_and(|body| body.contains("select Adopt to reconnect"))
    }));

    loom::server::repair_acp_sessions(&ts.state).await;
    let adopted = poll_view(&ts, id, Duration::from_secs(10), |view| {
        view["status"] == "running" && branch_tag_value(view, "runtime").is_empty()
    })
    .await;
    assert_eq!(adopted["status"], "running");
    assert!(
        ts.state.acp.is_live(id),
        "the repair loop restored the ACP driver"
    );
    poll_chat(&ts, id, Duration::from_secs(10), |blocks| {
        blocks.iter().any(|block| {
            block["kind"] == "agent_message"
                && block["payload"]["text"] == "before-disconnectafter-disconnect"
        }) && blocks.iter().any(|block| block["kind"] == "turn_end")
    })
    .await;
}

#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_evicted_driver_does_not_detach_its_successors_session() {
    let ts = TestServer::start().await;
    let id = "acp-driver-handover";
    start_new(&ts, id, None, None).await;

    // A second loom generation: same database and relays, its own registry.
    let successor = acp::AcpCtx {
        ctx: ts.state.ctx.clone(),
        acp: acp::AcpRegistry::new(),
    };
    acp::attach(&successor, id)
        .await
        .expect("the successor generation attaches its own driver");
    assert!(
        successor.acp.is_live(id),
        "the successor drives the session"
    );

    // The evicted driver unwinds: it drops its registry slot (so the process it
    // belongs to can repair the session again) and leaves the row alone.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while ts.state.acp.is_live(id) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the evicted driver never released its registry slot"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    tokio::time::sleep(Duration::from_millis(250)).await;

    let session = session_mod::get(&ts.state.db, id).await.unwrap().unwrap();
    assert_eq!(
        session.status, "running",
        "the evicted driver detached a session its successor was driving"
    );
    let view = ts
        .client
        .post("/api/sessions/get", json!({ "session": id }))
        .await
        .unwrap();
    assert!(
        branch_tag_value(&view, "runtime").is_empty(),
        "no runtime failure is reported for a session that never lost its driver"
    );

    // The successor really is driving it: a prompt through its handle runs a turn.
    successor
        .acp
        .get(id)
        .expect("the successor handle is registered")
        .prompt("say:handed-over".to_string(), None, vec![])
        .await
        .expect("the successor drives the conversation");
    poll_chat(&ts, id, Duration::from_secs(10), |blocks| {
        blocks.iter().any(|block| {
            block["kind"] == "agent_message" && block["payload"]["text"] == "handed-over"
        })
    })
    .await;
}

#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn adopt_reconciles_an_orphaned_row_that_still_has_a_live_driver() {
    let ts = TestServer::start().await;
    let id = "acp-orphaned-but-live";
    start_new(&ts, id, None, None).await;
    assert!(
        session_mod::mark_orphaned(&ts.state.db, id).await.unwrap(),
        "stage the contradiction: an orphaned row under a live driver"
    );

    ts.client
        .post("/api/sessions/adopt", json!({ "session": id }))
        .await
        .expect("adopt reconciles the row instead of refusing it");
    let view = poll_view(&ts, id, Duration::from_secs(10), |view| {
        view["status"] == "running"
    })
    .await;
    assert_eq!(view["status"], "running");
    assert!(
        ts.state.acp.is_live(id),
        "the original driver was kept — nothing was respawned"
    );

    // Still the same live conversation, not a restarted one.
    ts.client
        .post(
            "/api/sessions/prompt/create",
            json!({ "session": id, "text": "say:still-here" }),
        )
        .await
        .expect("the reconciled session takes prompts");
    poll_chat(&ts, id, Duration::from_secs(10), |blocks| {
        blocks.iter().any(|block| {
            block["kind"] == "agent_message" && block["payload"]["text"] == "still-here"
        })
    })
    .await;
}

/// A relay can survive while its Loom-side task exits (for example after a
/// journal write loses a prolonged SQLite lock race). The repair pass must
/// re-register the driver, replay the unacked frames, and leave the session
/// driveable instead of preserving a `running` zombie.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn repair_restores_a_live_relay_after_journal_failure() {
    let ts = TestServer::start().await;
    start_new(&ts, "acp-repair", None, None).await;

    // Fail one durable block write while leaving the session row and relay
    // intact. The ACP task should yield immediately so the frame stays in
    // Tapestry's spool for a clean replay.
    sqlx::query(
        "CREATE TRIGGER fail_acp_usage
         BEFORE INSERT ON chat_blocks
         WHEN NEW.session_id = 'acp-repair' AND NEW.kind = 'usage'
         BEGIN
           SELECT RAISE(FAIL, 'forced journal failure');
         END",
    )
    .execute(&ts.state.db)
    .await
    .unwrap();
    ts.client
        .post(
            "/api/sessions/prompt/create",
            json!({ "text": "usage:1:10|say:survived", "session": "acp-repair" }),
        )
        .await
        .unwrap();

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while ts.state.acp.is_live("acp-repair") {
        assert!(
            tokio::time::Instant::now() < deadline,
            "journal failure did not retire the damaged ACP task"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        backend::has_session("weaver-acp-repair").await,
        "the relay and provider survive the Loom-side failure"
    );

    sqlx::query("DROP TRIGGER fail_acp_usage")
        .execute(&ts.state.db)
        .await
        .unwrap();
    loom::server::repair_acp_sessions(&ts.state).await;
    assert!(
        ts.state.acp.is_live("acp-repair"),
        "repair registers a replacement ACP task"
    );

    let chat = poll_chat_state(&ts, "acp-repair", Duration::from_secs(10), |chat| {
        let blocks = chat["blocks"].as_array().unwrap();
        chat["live_turn"].is_null()
            && blocks.iter().any(|block| {
                block["kind"] == "agent_message" && block["payload"]["text"] == "survived"
            })
            && blocks.iter().any(|block| block["kind"] == "turn_end")
    })
    .await;
    assert_eq!(chat["live_turn"], Value::Null);

    ts.client
        .post(
            "/api/sessions/prompt/create",
            json!({ "text": "say:still-driveable", "session": "acp-repair" }),
        )
        .await
        .expect("the repaired ACP task accepts another prompt");
    poll_chat(&ts, "acp-repair", Duration::from_secs(10), |blocks| {
        blocks.iter().any(|block| {
            block["kind"] == "agent_message" && block["payload"]["text"] == "still-driveable"
        })
    })
    .await;
}

/// 5b. Adapter user echoes never re-journal: a `user_message_chunk` streamed
///    mid-turn (claude re-streams retained user turns after `/compact`) must not
///    duplicate the history — the prompt loom journaled at dispatch is the only
///    `user_message` block.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn user_echo_chunks_do_not_duplicate_history() {
    let ts = TestServer::start().await;
    start_new(&ts, "acp-echo", None, None).await;

    // The adapter echoes two user turns (as after a /compact replay), then replies.
    let script = "echo:what is the PR status|echo:/compact|say:done";
    ts.client
        .post(
            "/api/sessions/prompt/create",
            json!({ "text": script, "session": "acp-echo" }),
        )
        .await
        .unwrap();

    let chat = poll_chat(&ts, "acp-echo", Duration::from_secs(10), |blocks| {
        blocks.iter().any(|b| b["kind"] == "turn_end")
    })
    .await;
    let blocks = chat["blocks"].as_array().unwrap();

    assert_eq!(
        count_kind(blocks, "user_message"),
        1,
        "only the dispatched prompt is a user_message: {blocks:?}"
    );
    assert!(
        blocks
            .iter()
            .any(|b| b["kind"] == "user_message" && b["payload"]["text"] == script),
        "and it is the prompt loom journaled at dispatch"
    );
    assert!(
        blocks
            .iter()
            .any(|b| b["kind"] == "agent_message" && b["payload"]["text"] == "done"),
        "the agent reply still journals"
    );
}

/// 6. Interrupt: cancelling a waiting turn ends it with stop reason `cancelled`.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interrupt_cancels_the_turn() {
    let ts = TestServer::start().await;
    start_new(&ts, "acp-int", None, None).await;
    let mut rx = ts.state.acp.get("acp-int").unwrap().subscribe();

    ts.client
        .post(
            "/api/sessions/prompt/create",
            json!({ "text": "wait:3000|say:unreached", "session": "acp-int" }),
        )
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(250)).await;

    let res = ts
        .client
        .post("/api/sessions/interrupt", json!({ "session": "acp-int" }))
        .await
        .unwrap();
    assert_eq!(res["interrupted"], true);

    let events = drain_events(&mut rx, Duration::from_secs(10), |e| {
        e.event == "turn" && e.data["state"] == "ended"
    })
    .await;
    assert!(
        events.iter().any(|e| e.event == "turn"
            && e.data["state"] == "ended"
            && e.data["stop_reason"] == "cancelled"),
        "the interrupted turn ended cancelled"
    );

    let chat = ts
        .client
        .post("/api/sessions/chat", json!({ "session": "acp-int" }))
        .await
        .unwrap();
    let blocks = chat["blocks"].as_array().unwrap();
    let turn_end = blocks
        .iter()
        .find(|b| b["kind"] == "turn_end")
        .expect("a turn_end block");
    assert_eq!(turn_end["payload"]["stop_reason"], "cancelled");
    assert_eq!(
        chat["live_turn"],
        Value::Null,
        "cancel clears live turn state"
    );
}

/// Some adapters emit a presentation-only "Conversation interrupted" chunk
/// after acknowledging cancellation. If the user immediately starts another
/// turn, that late chunk must not become durable agent prose at the new
/// conversation tail.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interrupt_notice_does_not_leak_below_the_restarted_turn() {
    let ts = TestServer::start().await;
    start_new_with_env(
        &ts,
        "acp-int-restart",
        None,
        None,
        vec![("FAKE_ACP_CANCEL_NOTICE".to_string(), "1".to_string())],
    )
    .await;

    ts.client
        .post(
            "/api/sessions/prompt/create",
            json!({ "text": "wait:3000|say:unreached", "session": "acp-int-restart" }),
        )
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    ts.client
        .post(
            "/api/sessions/interrupt",
            json!({ "session": "acp-int-restart" }),
        )
        .await
        .unwrap();
    ts.client
        .post(
            "/api/sessions/prompt/create",
            json!({
                "text": "wait:100|tool:other:continued work|say:continued",
                "session": "acp-int-restart"
            }),
        )
        .await
        .unwrap();

    let chat = poll_chat(&ts, "acp-int-restart", Duration::from_secs(10), |blocks| {
        blocks.iter().any(|block| {
            block["kind"] == "agent_message" && block["payload"]["text"] == "continued"
        })
    })
    .await;
    let blocks = chat["blocks"].as_array().unwrap();
    assert!(
        !blocks.iter().any(|block| {
            block["kind"] == "agent_message"
                && block["payload"]["text"]
                    .as_str()
                    .is_some_and(|text| text.contains("Conversation interrupted"))
        }),
        "the adapter's late cancel notice must not be journaled under the restarted turn: {blocks:?}"
    );
}

/// Stop is a user-owned boundary: unseen feedback stays queued instead of
/// immediately making the session work again, and can be sent explicitly from
/// the idle state.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn next_prompt_preserves_feedback_queued_before_an_interrupt() {
    let ts = TestServer::start().await;
    start_new(&ts, "acp-stop-queue", None, None).await;

    ts.client
        .post(
            "/api/sessions/prompt/create",
            json!({ "text": "wait:3000|say:unreached", "session": "acp-stop-queue" }),
        )
        .await
        .unwrap();
    let queued = ts
        .client
        .post(
            "/api/sessions/prompt/create",
            json!({ "text": "say:after stop", "session": "acp-stop-queue" }),
        )
        .await
        .unwrap();
    assert_eq!(queued["queued"], true);

    ts.client
        .post(
            "/api/sessions/interrupt",
            json!({ "session": "acp-stop-queue" }),
        )
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(400)).await;

    let stopped = ts
        .client
        .post("/api/sessions/chat", json!({ "session": "acp-stop-queue" }))
        .await
        .unwrap();
    assert_eq!(stopped["live_turn"], Value::Null);
    assert_eq!(editable_text(&stopped), Some("say:after stop"));
    assert_eq!(
        count_kind(stopped["blocks"].as_array().unwrap(), "user_message"),
        1,
        "queued feedback must remain unseen after Stop"
    );

    let sent = ts
        .client
        .post(
            "/api/sessions/prompt/create",
            json!({ "text": "say:continue", "session": "acp-stop-queue" }),
        )
        .await
        .unwrap();
    assert_eq!(sent["queued"], false);

    let chat = poll_chat(&ts, "acp-stop-queue", Duration::from_secs(10), |blocks| {
        blocks.iter().any(|block| {
            block["kind"] == "agent_message" && block["payload"]["text"] == "after stop"
        })
    })
    .await;
    assert_eq!(editable_text(&chat), None);
    assert!(chat["blocks"].as_array().unwrap().iter().any(|block| {
        block["kind"] == "user_message"
            && block["turn"] == 1
            && block["payload"]["text"] == "say:after stop\n\nsay:continue"
    }));
}

async fn insert_protected_review(
    ts: &TestServer,
    session_id: &str,
    delivery_key: &str,
    payload: &str,
) {
    let session = ts
        .client
        .invoke::<sessions::get::Op>(&sessions::get::Input {
            session: session_id.to_string(),
        })
        .await
        .unwrap();
    let inserted = sqlx::query(
        "INSERT INTO reviews
            (repo_root, branch_id, session_id, subject_kind, subject_id,
             subject_key, subject_label, subject_version, status, created_by,
             delivery_state, delivery_key)
         VALUES (?, ?, ?, 'artifact', ?, 'design', 'design', '1',
                 'submitted', 'alice', 'delivered', ?)",
    )
    .bind(&session.branch.repo_root)
    .bind(&session.branch.id)
    .bind(session_id)
    .bind(delivery_key)
    .bind(delivery_key)
    .execute(&ts.state.db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO conversation_inbox
            (delivery_key, review_id, branch_id, preferred_session_id, payload)
         VALUES (?, ?, ?, ?, ?)",
    )
    .bind(delivery_key)
    .bind(inserted.last_insert_rowid())
    .bind(&session.branch.id)
    .bind(session_id)
    .bind(payload)
    .execute(&ts.state.db)
    .await
    .unwrap();
}

/// A protected review has crossed its durable delivery boundary before its
/// turn becomes visible. Stopping that turn acknowledges the delivery instead
/// of putting the same immutable message back into the retry lane.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interrupting_a_review_turn_does_not_redeliver_it() {
    let ts = TestServer::start().await;
    let id = "acp-stop-review";
    let delivery_key = "review:stop-once";
    let payload = "wait:3000|say:must-not-complete";
    start_new(&ts, id, None, None).await;
    insert_protected_review(&ts, id, delivery_key, payload).await;

    ts.state
        .acp
        .get(id)
        .unwrap()
        .notify_pending()
        .await
        .unwrap();
    poll_chat(&ts, id, Duration::from_secs(5), |blocks| {
        blocks
            .iter()
            .any(|block| block["kind"] == "user_message" && block["payload"]["text"] == payload)
    })
    .await;
    ts.client
        .post("/api/sessions/interrupt", json!({ "session": id }))
        .await
        .unwrap();

    // Exercise both the direct wake and the same sweep that found the live
    // incident. Neither may turn the consumed item back into work.
    loom::review_delivery::drain(&ts.state).await.unwrap();
    let chat = ts
        .client
        .post("/api/sessions/chat", json!({ "session": id }))
        .await
        .unwrap();
    assert_eq!(chat["live_turn"], Value::Null);
    assert_eq!(
        chat["blocks"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|block| {
                block["kind"] == "user_message" && block["payload"]["text"] == payload
            })
            .count(),
        1
    );
    let state: String =
        sqlx::query_scalar("SELECT state FROM conversation_inbox WHERE delivery_key = ?")
            .bind(delivery_key)
            .fetch_one(&ts.state.db)
            .await
            .unwrap();
    assert_eq!(state, "consumed");
}

/// Submitting a review is user input, so it replaces an ordinary long-running
/// turn immediately. The protected inbox still gives that replacement exactly
/// one visible delivery across later background wakes.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_notification_replaces_an_ordinary_live_turn_once() {
    let ts = TestServer::start().await;
    let id = "acp-live-review";
    let delivery_key = "review:replace-live";
    let payload = "say:review-received";
    start_new(&ts, id, None, None).await;
    ts.client
        .post(
            "/api/sessions/prompt/create",
            json!({ "text": "wait:30000|say:stale-work", "session": id }),
        )
        .await
        .unwrap();
    insert_protected_review(&ts, id, delivery_key, payload).await;

    let sent = ts
        .state
        .acp
        .get(id)
        .unwrap()
        .notify_pending()
        .await
        .unwrap();
    assert!(!sent.queued);
    assert_eq!(sent.turn, Some(1));

    let chat = poll_chat(&ts, id, Duration::from_secs(5), |blocks| {
        blocks.iter().any(|block| {
            block["kind"] == "agent_message" && block["payload"]["text"] == "review-received"
        })
    })
    .await;
    let blocks = chat["blocks"].as_array().unwrap();
    assert!(blocks.iter().any(|block| {
        block["turn"] == 0
            && block["kind"] == "turn_end"
            && block["payload"]["stop_reason"] == "cancelled"
    }));
    assert_eq!(
        blocks
            .iter()
            .filter(|block| {
                block["kind"] == "user_message" && block["payload"]["delivery_key"] == delivery_key
            })
            .count(),
        1
    );

    loom::review_delivery::drain(&ts.state).await.unwrap();
    let after_retry = ts
        .client
        .post("/api/sessions/chat", json!({ "session": id }))
        .await
        .unwrap();
    assert_eq!(
        after_retry["blocks"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|block| {
                block["kind"] == "user_message" && block["payload"]["delivery_key"] == delivery_key
            })
            .count(),
        1
    );

    ts.client
        .post(
            "/api/sessions/prompt/create",
            json!({ "text": "wait:30000|say:must-survive", "session": id }),
        )
        .await
        .unwrap();
    ts.state
        .acp
        .get(id)
        .unwrap()
        .notify_pending()
        .await
        .unwrap_err();
    let ordinary = ts
        .client
        .post("/api/sessions/chat", json!({ "session": id }))
        .await
        .unwrap();
    assert_eq!(ordinary["live_turn"], 2);
    assert!(!ordinary["blocks"].as_array().unwrap().iter().any(|block| {
        block["turn"] == 2
            && block["kind"] == "turn_end"
            && block["payload"]["stop_reason"] == "cancelled"
    }));
    ts.client
        .post("/api/sessions/interrupt", json!({ "session": id }))
        .await
        .unwrap();
}

/// Stop also fences protected feedback that was queued behind some other turn.
/// Background notifications leave it queued until a new explicit user send
/// clears the stop boundary.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interrupt_pauses_automatic_review_dispatch_until_an_explicit_send() {
    let ts = TestServer::start().await;
    let id = "acp-stop-review-queue";
    let delivery_key = "review:queued-at-stop";
    let payload = "wait:3000|say:review-finished";
    start_new(&ts, id, None, None).await;
    ts.client
        .post(
            "/api/sessions/prompt/create",
            json!({ "text": "wait:3000|say:original-finished", "session": id }),
        )
        .await
        .unwrap();
    ts.client
        .post("/api/sessions/interrupt", json!({ "session": id }))
        .await
        .unwrap();
    insert_protected_review(&ts, id, delivery_key, payload).await;
    let queued = ts
        .state
        .acp
        .get(id)
        .unwrap()
        .notify_pending()
        .await
        .unwrap();
    assert!(queued.queued);

    assert!(ts.state.acp.stop(id), "the stopped task was registered");
    tokio::time::sleep(Duration::from_millis(150)).await;
    acp::attach(&ts.state.acp_ctx(), id)
        .await
        .expect("the stopped runtime can be re-adopted");
    loom::review_delivery::drain(&ts.state).await.unwrap();
    let stopped = ts
        .client
        .post("/api/sessions/chat", json!({ "session": id }))
        .await
        .unwrap();
    assert_eq!(stopped["live_turn"], Value::Null);
    assert_eq!(
        stopped["blocks"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|block| block["kind"] == "user_message")
            .count(),
        1,
        "a background review wake must not continue after Stop"
    );

    ts.client
        .post(
            "/api/sessions/prompt/create",
            json!({ "text": "say:resume", "session": id }),
        )
        .await
        .unwrap();
    let resumed = poll_chat(&ts, id, Duration::from_secs(5), |blocks| {
        blocks
            .iter()
            .any(|block| block["kind"] == "user_message" && block["payload"]["text"] == payload)
    })
    .await;
    assert!(resumed["blocks"].as_array().unwrap().iter().any(|block| {
        block["kind"] == "user_message" && block["payload"]["text"] == "say:resume"
    }));
}

/// The chat/prompt operations reject a terminal-backend session with 409.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn chat_routes_reject_terminal_sessions() {
    let ts = TestServer::start().await;
    let ws = ts
        .client
        .post(
            "/api/sessions/launch",
            json!({ "goal": "terminal", "cwd": ts.cwd(), "agent": "shell" }),
        )
        .await
        .unwrap();
    let id = ws["id"].as_str().unwrap().to_string();

    assert!(
        ts.client
            .post("/api/sessions/chat", json!({ "session": id }))
            .await
            .is_err(),
        "a terminal session has no chat journal"
    );
    assert!(
        ts.client
            .post(
                "/api/sessions/prompt/create",
                json!({ "text": "hi", "session": id })
            )
            .await
            .is_err(),
        "a terminal session has no prompt journal to drive"
    );

    ts.client
        .post("/api/sessions/delete", json!({ "session": id }))
        .await
        .unwrap();
}

// ---------------------------------------------------------------------------
// REST create → turn-driven lifecycle → adopt / archive / preview
//
// Phase-4's protocol axis and turn-driven lifecycle over the *public* API: a
// custom agent whose ACP adapter is the scripted fake, created through
// `POST /api/sessions/launch`, then driven and torn down exactly as the dashboard does.
// ---------------------------------------------------------------------------

/// Seed a custom agent whose ACP `launch` command is the scripted fake adapter,
/// so `POST /api/sessions/launch` resolves `protocol='acp'` and brings it up over a relay.
async fn seed_acp_agent(ts: &TestServer, name: &str) {
    seed_acp_agent_with_launch(ts, name, agent_cmd()).await;
}

async fn seed_acp_agent_with_launch(ts: &TestServer, name: &str, launch: String) {
    loom::custom_agents::set(
        &ts.state.db,
        &loom::custom_agents::CustomAgent {
            name: name.to_string(),
            label: "Fake ACP".to_string(),
            setup: String::new(),
            launch,
            resume: String::new(),
            reports_status: false,
            protocol: "acp".to_string(),
            created_at: String::new(),
            updated_at: String::new(),
        },
    )
    .await
    .unwrap();
}

/// REST-create a session with `goal` against `agent`, returning the `SessionView`.
async fn rest_create(ts: &TestServer, agent: &str, goal: &str) -> Value {
    ts.client
        .post(
            "/api/sessions/launch",
            json!({ "goal": goal, "cwd": ts.cwd(), "agent": agent }),
        )
        .await
        .expect("acp session creates")
}

/// A workspace permission default applies when REST create omits `mode`; the
/// adapter-reported session state proves it reached the ACP handshake rather
/// than merely round-tripping through the settings endpoint.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rest_create_uses_the_configured_permission_default() {
    let ts = TestServer::start().await;
    seed_acp_agent(&ts, "fake-mode-default").await;
    let mut default = loom::profile::get(&ts.state.db, loom::profile::DEFAULT_PROFILE)
        .await
        .unwrap()
        .unwrap()
        .as_input()
        .unwrap();
    default.mode = "bypassPermissions".to_string();
    loom::profile::upsert(&ts.state.db, &default).await.unwrap();

    let created = rest_create(&ts, "fake-mode-default", "say:configured").await;
    let id = created["id"].as_str().unwrap();
    poll_view(&ts, id, Duration::from_secs(10), |view| {
        view["current_mode"] == "bypassPermissions"
    })
    .await;
    ts.client
        .post("/api/sessions/archive", json!({ "session": id }))
        .await
        .unwrap();
}

/// Provider-owned selectors are vetted before a durable session or worktree is
/// created, so an account/model combination that lacks the profile's mode is a
/// normal validation error instead of a recoverable broken runtime.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rest_create_vets_builtin_profile_before_provisioning() {
    let ts = TestServer::start().await;
    let before = backend::list_sessions().await.unwrap();
    weaver_core::config::apply(
        &ts.state.db,
        &[(
            "acp.claude_cmd".to_string(),
            Some(format!(
                "FAKE_ACP_MODELS=claude-opus-5-5,fake-fast,fake-deep {}",
                agent_cmd()
            )),
        )],
    )
    .await
    .unwrap();
    loom::profile::env_set(
        &ts.state.db,
        loom::profile::DEFAULT_PROFILE,
        "FAKE_ACP_MODES",
        "default,plan",
    )
    .await
    .unwrap();

    let worktree = ts.repo_path().join(".worktrees").join("invalid-profile");
    let response = reqwest::Client::new()
        .post(format!("http://{}/api/sessions/launch", ts.addr))
        .json(&json!({
            "goal": "must not start",
            "cwd": ts.cwd(),
            "agent": "claude",
            "protocol": "acp",
            "name": "invalid-profile"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);
    let body: Value = response.json().await.unwrap();
    assert!(
        body["error"]
            .as_str()
            .unwrap_or_default()
            .contains("launch mode 'auto' is not available"),
        "{body}"
    );
    assert!(
        !worktree.exists(),
        "validation happens before worktree creation"
    );
    assert_eq!(backend::list_sessions().await.unwrap(), before);
}

/// Poll `sessions.get` until `pred` accepts the view, returning it.
async fn poll_view(
    ts: &TestServer,
    id: &str,
    timeout: Duration,
    pred: impl Fn(&Value) -> bool,
) -> Value {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let view = ts
            .client
            .post("/api/sessions/get", json!({ "session": id }))
            .await
            .unwrap();
        if pred(&view) {
            return view;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!("session view never satisfied the predicate; last: {view}");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// A. REST create stamps `protocol='acp'`, seeds the goal as turn 0, and the
///    turn-driven lifecycle runs: turn end stamps the quiet `idle` mark, and a
///    `sessions.send` dispatches turn 1 (clearing `idle`) while recording the nudge audit.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rest_create_drives_the_turn_lifecycle() {
    let ts = TestServer::start().await;
    seed_acp_agent(&ts, "fakeacp").await;

    let created = rest_create(&ts, "fakeacp", "say:hello").await;
    let id = created["id"].as_str().unwrap().to_string();
    assert_eq!(created["protocol"], "acp", "the session row is stamped acp");

    // The goal dispatched turn 0: the journal holds the goal as the first
    // `user_message`, the agent's reply, and a `turn_end` once it settles.
    let chat = poll_chat(&ts, &id, Duration::from_secs(15), |blocks| {
        blocks.iter().any(|b| b["kind"] == "turn_end")
    })
    .await;
    let blocks = chat["blocks"].as_array().unwrap();
    let user0 = blocks
        .iter()
        .find(|b| b["kind"] == "user_message" && b["turn"] == 0)
        .expect("a turn-0 user_message");
    assert!(
        user0["payload"]["text"]
            .as_str()
            .unwrap_or("")
            .contains("say:hello"),
        "the goal seeded turn 0's user_message: {user0}"
    );
    assert_eq!(
        count_kind(blocks, "agent_message"),
        1,
        "the goal turn replied"
    );

    // Turn end ⇒ the quiet `idle` mark (the ACP task's `idle` lifecycle edge),
    // and the live session reads `running`.
    let view = poll_view(&ts, &id, Duration::from_secs(10), |v| {
        branch_tag_value(v, "idle") == "idle"
    })
    .await;
    assert_eq!(view["status"], "running", "the live session reads running");

    // A send during idle dispatches at once as turn 1 and clears `idle` (the
    // `working` edge). The `wait` keeps the turn live long enough to observe it.
    let sent = ts
        .client
        .post(
            "/api/sessions/send",
            json!({ "text": "wait:1500|say:again", "session": id }),
        )
        .await
        .unwrap();
    assert_eq!(
        sent["queued"], false,
        "an idle session dispatches the send at once"
    );
    assert_eq!(sent["turn"], 1, "the send opened turn 1");

    // The `working` edge cleared the `idle` mark...
    poll_view(&ts, &id, Duration::from_secs(5), |v| {
        branch_tag_value(v, "idle").is_empty()
    })
    .await;
    // ...and the send became turn 1's user_message.
    poll_chat(&ts, &id, Duration::from_secs(15), |blocks| {
        blocks.iter().any(|b| {
            b["kind"] == "user_message"
                && b["turn"] == 1
                && b["payload"]["text"]
                    .as_str()
                    .unwrap_or("")
                    .contains("say:again")
        })
    })
    .await;

    // The send is also a `nudge` audit event — parity with the terminal path.
    let nudges = weaver_core::events::since(&ts.state.db, 0)
        .await
        .unwrap()
        .into_iter()
        .filter(|e| e.kind == "nudge")
        .count();
    assert_eq!(nudges, 1, "the send recorded exactly one nudge audit event");
}

/// A provider can remain connected while rejecting every prompt. Recovery must
/// replace that poisoned adapter, load the same provider session, and continue
/// the durable journal without rebuilding the worktree.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recover_restarts_a_poisoned_live_acp_runtime() {
    let ts = TestServer::start().await;
    seed_acp_agent(&ts, "fake-recover").await;

    let created = rest_create(&ts, "fake-recover", "say:ready").await;
    let id = created["id"].as_str().unwrap().to_string();
    let work_dir = created["work_dir"].as_str().unwrap().to_string();
    poll_chat(&ts, &id, Duration::from_secs(15), |blocks| {
        blocks.iter().any(|block| block["kind"] == "turn_end")
    })
    .await;
    let before = ts
        .client
        .post("/api/sessions/get", json!({ "session": id }))
        .await
        .unwrap();
    let acp_session_id = before["acp_session_id"].as_str().unwrap().to_string();

    for (prompt, error_count) in [("poison", 1), ("say:never reached", 2)] {
        ts.client
            .post(
                "/api/sessions/prompt/create",
                json!({ "text": prompt, "session": id }),
            )
            .await
            .expect("the live task accepts the prompt");
        poll_chat(&ts, &id, Duration::from_secs(10), |blocks| {
            blocks
                .iter()
                .filter(|block| {
                    block["kind"] == "turn_end" && block["payload"]["stop_reason"] == "error"
                })
                .count()
                >= error_count
        })
        .await;
    }
    assert!(
        ts.state.acp.is_live(&id),
        "prompt errors leave the poisoned ACP task registered"
    );

    let recovered = ts
        .client
        .post("/api/sessions/recover", json!({ "session": id }))
        .await
        .expect("runtime recovery succeeds");
    assert_eq!(recovered["status"], "running");
    assert_eq!(recovered["work_dir"], work_dir);
    assert_eq!(
        recovered["acp_session_id"], acp_session_id,
        "recovery reloads the same provider conversation"
    );
    assert!(Path::new(&work_dir).exists(), "the worktree is untouched");
    assert!(
        ts.state.acp.is_live(&id),
        "the replacement ACP task is registered"
    );

    ts.client
        .post(
            "/api/sessions/prompt/create",
            json!({ "text": "say:healthy again", "session": id }),
        )
        .await
        .expect("the replacement accepts a prompt");
    // Wait for the turn to close, not for its message: turn_end is journaled
    // after agent_message, so counting on the message's snapshot races it.
    let chat = poll_chat(&ts, &id, Duration::from_secs(15), |blocks| {
        count_kind(blocks, "turn_end") >= 4
    })
    .await;
    let blocks = chat["blocks"].as_array().unwrap();
    assert_eq!(
        count_kind(blocks, "turn_end"),
        4,
        "recovery continues the existing journal"
    );
    assert!(
        blocks.iter().any(|block| {
            block["kind"] == "agent_message" && block["payload"]["text"] == "healthy again"
        }),
        "the replacement task answered the prompt"
    );
}

/// A replacement adapter cannot acknowledge requests owned by the retired
/// process. Recovery must settle them without replaying their input.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recover_settles_unacknowledged_agent_input() {
    let ts = TestServer::start().await;
    for native_queue in [false, true] {
        let agent = format!("fake-recover-input-{native_queue}");
        seed_acp_agent_with_launch(
            &ts,
            &agent,
            format!(
                "FAKE_ACP_STEERING=1 FAKE_ACP_STEERING_ACK_DELAY=30000 FAKE_ACP_PROMPT_QUEUEING={} {}",
                u8::from(native_queue),
                agent_cmd()
            ),
        )
        .await;
        let created = rest_create(&ts, &agent, "wait:30000|say:original").await;
        let id = created["id"].as_str().unwrap();
        ts.client
            .post(
                "/api/sessions/prompt/create",
                json!({ "session": id, "text": "say:pending feedback", "files": ["README.md"] }),
            )
            .await
            .unwrap();
        poll_chat_state(&ts, id, Duration::from_secs(5), |chat| {
            chat["pending_inputs"][0]["state"] == "delivering"
        })
        .await;

        ts.client
            .post("/api/sessions/recover", json!({ "session": id }))
            .await
            .expect("runtime recovery replaces the adapter");
        let chat = poll_chat_state(&ts, id, Duration::from_secs(5), |chat| {
            chat["pending_inputs"].as_array().unwrap().is_empty()
        })
        .await;
        let blocks = chat["blocks"].as_array().unwrap();
        let feedback: Vec<_> = blocks
            .iter()
            .filter(|b| {
                b["kind"] == "user_message"
                    && b["payload"]["text"]
                        .as_str()
                        .unwrap_or("")
                        .starts_with("say:pending feedback")
            })
            .collect();
        assert_eq!(feedback.len(), 1, "input is journaled once: {chat}");
        assert_eq!(feedback[0]["payload"]["delivery_uncertain"], true);
        assert_eq!(feedback[0]["payload"]["resources"][0]["name"], "README.md");

        ts.client
            .post(
                "/api/sessions/prompt/create",
                json!({ "session": id, "text": "say:after recovery" }),
            )
            .await
            .unwrap();
        let chat = poll_chat_state(&ts, id, Duration::from_secs(10), |chat| {
            chat["live_turn"].is_null()
                && chat["blocks"].as_array().unwrap().iter().any(|b| {
                    b["kind"] == "agent_message" && b["payload"]["text"] == "after recovery"
                })
        })
        .await;
        assert!(
            chat["blocks"].as_array().unwrap().iter().all(|b| {
                b["kind"] != "agent_message"
                    || !b["payload"]["text"]
                        .as_str()
                        .unwrap_or("")
                        .contains("pending feedback")
            }),
            "uncertain input is not replayed: {chat}"
        );
    }
}

/// REST keeps failure semantics for non-browser callers, while returning the
/// durable failed session id so the UI can navigate to its recovery controls.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rest_create_failure_exposes_the_recoverable_error_session() {
    let ts = TestServer::start().await;
    loom::custom_agents::set(
        &ts.state.db,
        &loom::custom_agents::CustomAgent {
            name: "broken-create".to_string(),
            label: "Broken create".to_string(),
            setup: String::new(),
            launch: "exit 7".to_string(),
            resume: String::new(),
            reports_status: false,
            protocol: "acp".to_string(),
            created_at: String::new(),
            updated_at: String::new(),
        },
    )
    .await
    .unwrap();

    let response = reqwest::Client::new()
        .post(format!("http://{}/api/sessions/launch", ts.addr))
        .json(&json!({
            "goal": "cannot start",
            "cwd": ts.cwd(),
            "agent": "broken-create",
            "name": "broken-create"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::BAD_GATEWAY);
    let body: Value = response.json().await.unwrap();
    let id = body["session_id"].as_str().expect("failed session id");
    assert!(body["error"]
        .as_str()
        .unwrap_or("")
        .contains("acp launch failed"));
    let view = ts
        .client
        .post("/api/sessions/get", json!({ "session": id }))
        .await
        .unwrap();
    assert_eq!(view["status"], "error");
    assert_eq!(branch_tag_value(&view, "attention"), "blocked");
    assert!(!ts.state.acp.is_live(id));
    assert!(!backend::has_session(view["term_session"].as_str().unwrap()).await);
}

/// A provider handoff keeps loom's identity and canonical journal, records one
/// compact boundary instead of the synthetic bootstrap prompt, and continues at
/// the next turn under the replacement adapter.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn handoff_replaces_provider_and_continues_the_journal() {
    use base64::Engine as _;

    let ts = TestServer::start().await;
    seed_acp_agent(&ts, "fake-a").await;
    let summary = "Incoming Luna digest: prior work is ready.";
    let encoded = base64::engine::general_purpose::STANDARD.encode(summary);
    seed_acp_agent_with_launch(
        &ts,
        "fake-b",
        format!(
            "FAKE_ACP_MODELS=luna FAKE_ACP_SUMMARY_OUTPUT_B64={encoded} FAKE_ACP_SUMMARY_DELAY=750 {}",
            agent_cmd()
        ),
    )
    .await;

    let created = rest_create(&ts, "fake-a", "say:before").await;
    let id = created["id"].as_str().unwrap().to_string();
    let branch_id = created["branch"]["id"].clone();
    let work_dir = created["work_dir"].clone();
    poll_chat(&ts, &id, Duration::from_secs(15), |blocks| {
        blocks.iter().any(|b| b["kind"] == "turn_end")
    })
    .await;

    let url = format!("http://{}/api/sessions/handoff", ts.addr);
    let handoff_id = id.clone();
    let handoff = tokio::spawn(async move {
        reqwest::Client::new()
            .post(url)
            .json(&json!({ "agent": "fake-b", "session": handoff_id }))
            .send()
            .await
            .unwrap()
    });
    let paused = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let current = session_mod::get(&ts.state.db, &id).await.unwrap().unwrap();
            if current.lifecycle_step.as_deref() == Some("Transferring context to fake-b") {
                break current;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("handoff publishes progress while the request is running");
    assert_eq!(
        paused.status, "running",
        "the stable lifecycle state is retained"
    );
    assert_eq!(paused.lifecycle_transition.as_deref(), Some("handoff"));

    let paused_send = ts
        .client
        .post(
            "/api/sessions/prompt/create",
            json!({ "text": "say:too soon", "session": id }),
        )
        .await
        .expect_err("handoff pauses new prompts");
    assert!(
        paused_send.to_string().contains("paused for handoff"),
        "{paused_send}"
    );

    let response = tokio::time::timeout(Duration::from_secs(15), handoff)
        .await
        .expect("handoff completes")
        .unwrap();
    assert!(response.status().is_success(), "{response:?}");
    let handed: Value = response.json().await.unwrap();
    assert_eq!(handed["id"], id, "loom session id stays stable");
    assert_eq!(handed["branch"]["id"], branch_id);
    assert_eq!(handed["work_dir"], work_dir);
    assert_eq!(handed["agent_kind"], "fake-b");
    assert!(handed["acp_session_id"].as_str().is_some());
    assert!(handed["transition"].is_null());

    let chat = poll_chat(&ts, &id, Duration::from_secs(15), |blocks| {
        blocks.iter().filter(|b| b["kind"] == "turn_end").count() >= 2
    })
    .await;
    let blocks = chat["blocks"].as_array().unwrap();
    let handoffs: Vec<&Value> = blocks.iter().filter(|b| b["kind"] == "handoff").collect();
    assert_eq!(handoffs.len(), 1, "one durable provider boundary");
    assert_eq!(handoffs[0]["turn"], 1);
    assert_eq!(handoffs[0]["seq"], 0);
    assert_eq!(handoffs[0]["payload"]["from"], "fake-a");
    assert_eq!(handoffs[0]["payload"]["to"], "fake-b");
    assert_eq!(handoffs[0]["payload"]["prompt_version"], 3);
    assert_eq!(handoffs[0]["payload"]["summary_status"], "generated");
    assert_eq!(handoffs[0]["payload"]["summary_model"], "luna");
    assert_eq!(handoffs[0]["payload"]["summary"], summary);
    assert!(handoffs[0]["payload"]["through_turn"].is_number());
    assert!(handoffs[0]["payload"]["through_seq"].is_number());
    assert_eq!(
        count_kind(blocks, "user_message"),
        1,
        "the synthetic handoff bootstrap is not shown as a human message"
    );
    assert!(blocks
        .iter()
        .any(|b| { b["kind"] == "agent_message" && b["payload"]["text"] == "before" }));

    ts.client
        .post(
            "/api/sessions/prompt/create",
            json!({ "text": "say:after", "session": id }),
        )
        .await
        .expect("replacement accepts later work");
    let chat = poll_chat(&ts, &id, Duration::from_secs(15), |blocks| {
        blocks
            .iter()
            .any(|b| b["kind"] == "agent_message" && b["payload"]["text"] == "after")
    })
    .await;
    assert!(chat["blocks"].as_array().unwrap().iter().any(|b| {
        b["kind"] == "user_message" && b["turn"] == 2 && b["payload"]["text"] == "say:after"
    }));
}

/// The no-profile handoff still used by the CLI must select the same Claude
/// default as a new launch, while passing an explicit model through unchanged.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn legacy_handoff_to_claude_uses_explicit_default_or_override() {
    let ts = TestServer::start().await;
    seed_acp_agent(&ts, "handoff-source").await;
    weaver_core::config::apply(
        &ts.state.db,
        &[(
            "acp.claude_cmd".to_string(),
            Some(format!(
                "FAKE_ACP_MODELS=claude-opus-5-5,claude-sonnet-4-5 {}",
                agent_cmd()
            )),
        )],
    )
    .await
    .unwrap();

    for (goal, requested_model, expected_model) in [
        ("say:default handoff", None, "claude-opus-5-5"),
        (
            "say:explicit handoff",
            Some("claude-sonnet-4-5"),
            "claude-sonnet-4-5",
        ),
    ] {
        let created = rest_create(&ts, "handoff-source", goal).await;
        let id = created["id"].as_str().unwrap();
        poll_chat(&ts, id, Duration::from_secs(15), |blocks| {
            blocks.iter().any(|block| block["kind"] == "turn_end")
        })
        .await;

        let mut request = json!({ "agent": "claude", "session": id });
        if let Some(model) = requested_model {
            request["model"] = json!(model);
        }
        let handed = ts
            .client
            .post("/api/sessions/handoff", request)
            .await
            .expect("legacy handoff to Claude succeeds");
        assert_eq!(handed["model"], expected_model);
        let stored = session_mod::get(&ts.state.db, id).await.unwrap().unwrap();
        let snapshot = loom::launch::deserialize_snapshot(&stored.launch_snapshot).unwrap();
        assert_eq!(snapshot.view.model, expected_model);
        assert_eq!(
            snapshot.view.provenance.model,
            if requested_model.is_some() {
                "launch_override"
            } else {
                "agent_default"
            }
        );
        assert_eq!(
            snapshot.view.selection.overrides.model.as_deref(),
            requested_model
        );

        let chat = poll_chat(&ts, id, Duration::from_secs(15), |blocks| {
            blocks
                .iter()
                .filter(|block| block["kind"] == "turn_end")
                .count()
                >= 2
        })
        .await;
        assert!(
            chat["metadata"]["config_options"]
                .as_array()
                .unwrap()
                .iter()
                .any(|option| option["id"] == "model" && option["currentValue"] == expected_model),
            "the adapter received {expected_model}: {chat}"
        );
    }
}

#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn canonical_handoff_selects_a_strict_profile_and_rejects_class_mismatch() {
    let ts = TestServer::start_with_app().await;
    loom::repo::register(
        &ts.state.db,
        "marin-community/marin",
        "https://github.com/marin-community/marin.git",
        &ts.repo_path().canonicalize().unwrap().to_string_lossy(),
    )
    .await
    .unwrap();
    seed_acp_agent(&ts, "canonical-a").await;
    seed_acp_agent(&ts, "canonical-b").await;
    for (name, agent, class) in [
        ("strict-source", "canonical-a", "interactive"),
        ("strict-target", "canonical-b", "interactive"),
        ("automation-target", "canonical-b", "automation"),
    ] {
        ts.client
            .post(
                "/api/profiles/create",
                json!({
                    "name": name,
                    "description": name,
                    "agent_kind": agent,
                    "protocol": "acp",
                    "mode": "default",
                    "class": class,
                    "strict": true,
                    "env_clear": class == "automation",
                    "max_concurrent": 2,
                    "prelude": "weaver",
                    "github_repositories": if class == "interactive" {
                        json!(["Open-Athena/marinmirror", "marin-community/marin"])
                    } else {
                        json!([])
                    },
                    "mcp_access": { "mode": "none", "groups": [] }
                }),
            )
            .await
            .unwrap();
    }
    let created = ts
        .client
        .post(
            "/api/sessions/launch",
            json!({
                "cwd": ts.cwd(),
                "goal": "say:before canonical handoff",
                "profile": "strict-source"
            }),
        )
        .await
        .unwrap();
    let id = created["id"].as_str().unwrap();
    poll_chat(&ts, id, Duration::from_secs(15), |blocks| {
        blocks.iter().any(|block| block["kind"] == "turn_end")
    })
    .await;

    let mismatch = ts
        .client
        .post(
            "/api/sessions/handoff/resolve",
            json!({
                "selection": { "profile": "automation-target", "overrides": {} },
                "session": id
            }),
        )
        .await
        .unwrap();
    assert_eq!(mismatch["class"], "automation");
    assert_eq!(mismatch["valid"], false);
    assert!(mismatch["errors"]
        .as_array()
        .unwrap()
        .iter()
        .any(|error| error.as_str().unwrap_or("").contains("cannot change class")));

    let preview = ts
        .client
        .post(
            "/api/sessions/handoff/resolve",
            json!({
                "selection": { "profile": "strict-target", "overrides": {} },
                "session": id
            }),
        )
        .await
        .unwrap();
    assert_eq!(preview["valid"], true);
    let unstamped = reqwest::Client::new()
        .post(format!("http://{}/api/sessions/handoff", ts.addr))
        .json(&json!({
            "selection": { "profile": "strict-target", "overrides": {} },
            "session": id
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(unstamped.status(), reqwest::StatusCode::BAD_REQUEST);
    let handed = ts
        .client
        .post(
            "/api/sessions/handoff",
            json!({
                "selection": { "profile": "strict-target", "overrides": {} },
                "expected_profile_revision": preview["profile_revision"],
                "expected_resolver_revision": preview["resolver_revision"],
                "session": id
            }),
        )
        .await
        .unwrap();
    assert_eq!(handed["profile"], "strict-target");
    assert_eq!(handed["agent_kind"], "canonical-b");
    assert_eq!(
        handed["profile_revision"], preview["profile_revision"],
        "the reviewed strict target revision is stamped"
    );
    let github_repositories: String =
        sqlx::query_scalar("SELECT policy_github_repositories FROM sessions WHERE id = ?")
            .bind(id)
            .fetch_one(&ts.state.db)
            .await
            .unwrap();
    assert_eq!(github_repositories, r#"["marin-community/marin"]"#);
}

#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn same_source_handoffs_to_different_profiles_have_one_winner() {
    let ts = TestServer::start().await;
    seed_acp_agent(&ts, "fenced-source").await;
    seed_acp_agent(&ts, "fenced-target-a").await;
    seed_acp_agent(&ts, "fenced-target-b").await;
    for (profile, agent) in [
        ("fenced-profile-a", "fenced-target-a"),
        ("fenced-profile-b", "fenced-target-b"),
    ] {
        ts.client
            .post(
                "/api/profiles/create",
                json!({
                    "name": profile,
                    "agent_kind": agent,
                    "protocol": "acp",
                    "mode": "default",
                    "class": "interactive",
                    "mcp_access": { "mode": "none", "groups": [] }
                }),
            )
            .await
            .unwrap();
    }
    let source = rest_create(&ts, "fenced-source", "say:fence source").await;
    let id = source["id"].as_str().unwrap().to_string();
    poll_chat(&ts, &id, Duration::from_secs(15), |blocks| {
        blocks.iter().any(|block| block["kind"] == "turn_end")
    })
    .await;
    let mut previews = Vec::new();
    for profile in ["fenced-profile-a", "fenced-profile-b"] {
        previews.push(
            ts.client
                .post(
                    "/api/sessions/handoff/resolve",
                    json!({ "selection": { "profile": profile, "overrides": {} }, "session": id }),
                )
                .await
                .unwrap(),
        );
    }

    let permit = ts.state.launch_gate.acquire_session(&id).await;
    let mut tasks = Vec::new();
    for (profile, preview) in ["fenced-profile-a", "fenced-profile-b"]
        .into_iter()
        .zip(previews)
    {
        let url = format!("http://{}/api/sessions/handoff", ts.addr);
        let handoff_id = id.clone();
        tasks.push(tokio::spawn(async move {
            reqwest::Client::new()
                .post(url)
                .json(&json!({
                    "selection": { "profile": profile, "overrides": {} },
                    "expected_profile_revision": preview["profile_revision"],
                    "expected_resolver_revision": preview["resolver_revision"],
                    "session": handoff_id
                }))
                .send()
                .await
                .unwrap()
        }));
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(tasks.iter().all(|task| !task.is_finished()));
    drop(permit);

    let mut responses = Vec::new();
    for task in tasks {
        responses.push(
            tokio::time::timeout(Duration::from_secs(30), task)
                .await
                .unwrap()
                .unwrap(),
        );
    }
    assert_eq!(
        responses
            .iter()
            .filter(|response| response.status().is_success())
            .count(),
        1
    );
    assert_eq!(
        responses
            .iter()
            .filter(|response| response.status() == reqwest::StatusCode::CONFLICT)
            .count(),
        1
    );
    let row = loom::session::get(&ts.state.db, &id)
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        row.profile.as_str(),
        "fenced-profile-a" | "fenced-profile-b"
    ));
    let chat = ts
        .client
        .post("/api/sessions/chat", json!({ "session": id }))
        .await
        .unwrap();
    assert_eq!(
        chat["blocks"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|block| block["kind"] == "handoff")
            .count(),
        1
    );
}

#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn archive_and_delete_win_against_a_waiting_handoff_without_resurrection() {
    let ts = TestServer::start().await;
    seed_acp_agent(&ts, "lifecycle-source").await;
    seed_acp_agent(&ts, "lifecycle-target").await;

    for action in ["archive", "delete"] {
        let source = rest_create(
            &ts,
            "lifecycle-source",
            &format!("say:{action} lifecycle race"),
        )
        .await;
        let id = source["id"].as_str().unwrap().to_string();
        poll_chat(&ts, &id, Duration::from_secs(15), |blocks| {
            blocks.iter().any(|block| block["kind"] == "turn_end")
        })
        .await;
        let permit = ts.state.launch_gate.acquire_session(&id).await;
        let url = format!("http://{}/api/sessions/handoff", ts.addr);
        let handoff_id = id.clone();
        let handoff = tokio::spawn(async move {
            reqwest::Client::new()
                .post(url)
                .json(&json!({ "agent": "lifecycle-target", "session": handoff_id }))
                .send()
                .await
                .unwrap()
        });
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!handoff.is_finished());

        if action == "archive" {
            ts.client
                .post("/api/sessions/archive", json!({ "session": id }))
                .await
                .unwrap();
        } else {
            ts.client
                .post("/api/sessions/delete", json!({ "session": id }))
                .await
                .unwrap();
        }
        drop(permit);
        let response = tokio::time::timeout(Duration::from_secs(10), handoff)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::CONFLICT);
        if action == "archive" {
            let row = loom::session::get(&ts.state.db, &id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(row.status, "archived");
        } else {
            assert!(loom::session::get(&ts.state.db, &id)
                .await
                .unwrap()
                .is_none());
        }
    }
}

/// A missing task is a supported recovery state: close its abandoned turn,
/// preserve unseen queued feedback, reset old-provider usage, and replace it.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn handoff_recovers_without_a_live_task_and_preserves_the_queue() {
    let ts = TestServer::start().await;
    seed_acp_agent(&ts, "fake-dead").await;
    use base64::Engine as _;
    let encoded = base64::engine::general_purpose::STANDARD.encode("Recovered constraint:");
    seed_acp_agent_with_launch(&ts, "fake-replacement", format!(
        "FAKE_ACP_MODELS=luna FAKE_ACP_SUMMARY_OUTPUT_B64={encoded} FAKE_ACP_SUMMARY_HISTORY_QUERY='abandoned request' {}", agent_cmd()
    )).await;

    let created = rest_create(&ts, "fake-dead", "usage:90:100|say:ready").await;
    let id = created["id"].as_str().unwrap().to_string();
    poll_chat(&ts, &id, Duration::from_secs(10), |blocks| {
        blocks.iter().any(|block| block["kind"] == "turn_end")
    })
    .await;
    // `turn_end` is journaled before the task finishes its lifecycle work and
    // checks the durable queue. Wait for the later idle edge so this simulated
    // crash cannot race the old task into consuming the queue we add below.
    poll_view(&ts, &id, Duration::from_secs(10), |view| {
        branch_tag_value(view, "idle") == "idle"
    })
    .await;

    ts.state.acp.stop(&id);
    backend::kill_session_and_wait(created["term_session"].as_str().unwrap())
        .await
        .unwrap();
    loom::chat::insert(
        &ts.state.db,
        &id,
        1,
        0,
        loom::chat::kind::USER_MESSAGE,
        &json!({ "text": "abandoned request", "by": "manual" }),
    )
    .await
    .unwrap();
    // Push the old human requirement outside both automatic context windows.
    // Recovery must query durable history after the source process is gone.
    for seq in 1..=12 {
        loom::chat::insert(
            &ts.state.db,
            &id,
            1,
            seq,
            loom::chat::kind::AGENT_MESSAGE,
            &json!({"text": "later discussion ".repeat(400)}),
        )
        .await
        .unwrap();
    }
    session_mod::set_inflight(
        &ts.state.db,
        &id,
        Some(r#"{"prompt_id":99,"turn":1,"mode":"default"}"#),
    )
    .await
    .unwrap();
    loom::conversation_inbox::enqueue_prompt(
        &ts.state.db,
        &id,
        "say:queued survives",
        Some("manual"),
        &[],
        true,
    )
    .await
    .unwrap();
    session_mod::set_status(&ts.state.db, &id, "error")
        .await
        .unwrap();

    let handed = ts
        .client
        .post(
            "/api/sessions/handoff",
            json!({ "agent": "fake-replacement", "session": id }),
        )
        .await
        .expect("disconnected handoff succeeds");
    assert_eq!(handed["agent_kind"], "fake-replacement");
    assert_eq!(handed["status"], "running");
    assert_eq!(handed["usage"], Value::Null, "old provider usage reset");

    let chat = poll_chat(&ts, &id, Duration::from_secs(15), |blocks| {
        blocks.iter().any(|block| {
            block["kind"] == "agent_message" && block["payload"]["text"] == "queued survives"
        })
    })
    .await;
    let tokens: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM api_tokens WHERE kind = 'scoped_engine' AND name = ?",
    )
    .bind(format!("handoff {id}"))
    .fetch_one(&ts.state.db)
    .await
    .unwrap();
    assert_eq!(tokens, 0, "handoff reader credential is revoked");
    let blocks = chat["blocks"].as_array().unwrap();
    let boundary = blocks
        .iter()
        .find(|block| block["kind"] == "handoff")
        .unwrap();
    assert_eq!(boundary["payload"]["summary_status"], "generated");
    assert_eq!(
        boundary["payload"]["summary"],
        "Recovered constraint: abandoned request"
    );
    assert!(blocks.iter().any(|block| {
        block["turn"] == 1
            && block["kind"] == "turn_end"
            && block["payload"]["stop_reason"] == "error"
    }));
    assert!(blocks.iter().any(|block| {
        block["kind"] == "user_message"
            && block["payload"]["text"].as_str() == Some("say:queued survives")
    }));
}

/// Handoff is ordered with prompts on the task command channel: a turn that
/// starts first wins and the provider remains untouched.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn handoff_rejects_an_inflight_turn_without_stopping_it() {
    let ts = TestServer::start().await;
    seed_acp_agent(&ts, "fake-a").await;
    seed_acp_agent(&ts, "fake-b").await;
    let created = rest_create(&ts, "fake-a", "say:ready").await;
    let id = created["id"].as_str().unwrap().to_string();
    poll_chat(&ts, &id, Duration::from_secs(15), |blocks| {
        blocks.iter().any(|b| b["kind"] == "turn_end")
    })
    .await;

    ts.client
        .post(
            "/api/sessions/send",
            json!({ "text": "wait:500|say:finished", "session": id }),
        )
        .await
        .unwrap();
    let err = ts
        .client
        .post(
            "/api/sessions/handoff",
            json!({ "agent": "fake-b", "session": id }),
        )
        .await
        .expect_err("live turn blocks handoff");
    assert!(
        err.to_string().contains("cannot hand off while a turn"),
        "{err}"
    );
    let view = ts
        .client
        .post("/api/sessions/get", json!({ "session": id }))
        .await
        .unwrap();
    assert_eq!(view["agent_kind"], "fake-a", "old provider stays live");
    poll_chat(&ts, &id, Duration::from_secs(10), |blocks| {
        blocks
            .iter()
            .any(|b| b["kind"] == "agent_message" && b["payload"]["text"] == "finished")
    })
    .await;
}

/// Once the old provider is quiesced, a replacement handshake failure leaves a
/// coherent visible error and no leaked relay/task.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn handoff_failure_cleans_up_the_replacement() {
    let ts = TestServer::start().await;
    seed_acp_agent(&ts, "fake-a").await;
    loom::custom_agents::set(
        &ts.state.db,
        &loom::custom_agents::CustomAgent {
            name: "broken-acp".to_string(),
            label: "Broken ACP".to_string(),
            setup: String::new(),
            launch: "exit 7".to_string(),
            resume: String::new(),
            reports_status: false,
            protocol: "acp".to_string(),
            created_at: String::new(),
            updated_at: String::new(),
        },
    )
    .await
    .unwrap();
    let created = rest_create(&ts, "fake-a", "say:ready").await;
    let id = created["id"].as_str().unwrap().to_string();
    let relay = created["term_session"].as_str().unwrap().to_string();
    poll_chat(&ts, &id, Duration::from_secs(15), |blocks| {
        blocks.iter().any(|b| b["kind"] == "turn_end")
    })
    .await;

    let err = ts
        .client
        .post(
            "/api/sessions/handoff",
            json!({ "agent": "broken-acp", "session": id }),
        )
        .await
        .expect_err("broken replacement fails");
    assert!(err.to_string().contains("agent handoff failed"), "{err}");
    let view = ts
        .client
        .post("/api/sessions/get", json!({ "session": id }))
        .await
        .unwrap();
    assert_eq!(view["status"], "error");
    assert!(view["transition"].is_null());
    assert_eq!(view["agent_kind"], "broken-acp");
    assert_eq!(view["acp_session_id"], Value::Null);
    assert!(!ts.state.acp.is_live(&id), "replacement task is gone");
    assert!(
        !backend::has_session(&relay).await,
        "replacement relay is gone"
    );
}

/// A permission replayed during `session/load` is drivable before adoption
/// completes, breaking the load → permission → load dependency cycle.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn adopt_can_answer_a_permission_replayed_during_load() {
    let _permission_id = EnvVarSet::set("FAKE_ACP_PERMISSION_ID", "4242");
    let _load_permission = EnvVarSet::set("FAKE_ACP_LOAD_PERMISSION", "resume-edit");
    let ts = TestServer::start().await;
    seed_acp_agent(&ts, "fakeacp-permission").await;

    // Leave a durable open permission in the original conversation. A fresh
    // adapter process will replay the same request while loading this session.
    let created = rest_create(
        &ts,
        "fakeacp-permission",
        "permission:resume-edit|say:after-permission",
    )
    .await;
    let id = created["id"].as_str().unwrap().to_string();
    let relay = created["term_session"].as_str().unwrap().to_string();
    let chat = poll_chat(&ts, &id, Duration::from_secs(10), |blocks| {
        blocks.iter().any(|block| {
            block["kind"] == "permission_request"
                && block["payload"]["request_id"] == "4242"
                && block["payload"]["outcome"].is_null()
        })
    })
    .await;
    assert_eq!(chat["live_turn"], 0);

    assert!(ts.state.acp.stop(&id), "the original task was live");
    backend::kill_session_and_wait(&relay).await.unwrap();
    // Stage the detached state so this test exercises adoption and replay.
    assert!(session_mod::mark_orphaned(&ts.state.db, &id).await.unwrap());

    // Adoption remains in `session/load` until this response arrives. Drive it
    // through the public route concurrently, exactly as the dashboard does.
    let adopt_client = weaver_api::Client::new(ts.client.base());
    let adopt_id = id.clone();
    let adopt = tokio::spawn(async move {
        adopt_client
            .post("/api/sessions/adopt", json!({ "session": adopt_id }))
            .await
    });

    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !ts.state.acp.is_live(&id) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "adopting task was not registered during session/load"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    loop {
        match ts
            .client
            .post(
                "/api/sessions/permissions/answer",
                json!({ "request_id": "4242", "option_id": "allow-once", "session": &id }),
            )
            .await
        {
            Ok(answer) => {
                assert_eq!(answer["resolved"], true);
                break;
            }
            Err(error)
                if error.to_string().contains("404") && tokio::time::Instant::now() < deadline =>
            {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            Err(error) => panic!("setup-time permission was not drivable: {error}"),
        }
    }

    adopt
        .await
        .expect("adopt task joins")
        .expect("adopt completes after the permission answer");
    assert!(ts.state.acp.is_live(&id));
    let chat = ts
        .client
        .post("/api/sessions/chat", json!({ "session": id }))
        .await
        .unwrap();
    let permission = chat["blocks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|block| block["kind"] == "permission_request")
        .unwrap();
    assert_eq!(permission["payload"]["outcome"]["option_id"], "allow-once");
    assert_eq!(permission["payload"]["outcome"]["by"], "manual");
}

/// B. Adopt after a full crash without an open permission: the ordinary load
///    replay remains deduplicated and the journal continues on the next turn.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn adopt_reopens_via_load_without_duplicates() {
    let ts = TestServer::start().await;
    seed_acp_agent(&ts, "fakeacp").await;

    let created = rest_create(&ts, "fakeacp", "say:recovered").await;
    let id = created["id"].as_str().unwrap().to_string();
    let term_session = created["term_session"].as_str().unwrap().to_string();

    // Let the goal turn settle (journal: user_message + agent_message + turn_end).
    poll_chat(&ts, &id, Duration::from_secs(15), |blocks| {
        blocks.iter().any(|b| b["kind"] == "turn_end")
    })
    .await;
    let view = ts
        .client
        .post("/api/sessions/get", json!({ "session": id }))
        .await
        .unwrap();
    assert!(
        view["acp_session_id"]
            .as_str()
            .unwrap_or("")
            .starts_with("fake-session-"),
        "the adapter session id is stored for a later load"
    );

    // Full crash: drop the loom-side task *and* kill the relay supervisor, so the
    // adapter is gone (the `session/load` respawn path, not a re-attach).
    assert!(ts.state.acp.stop(&id), "a task was running");
    backend::kill_session(&term_session).await.ok();

    // Stage the detached state before exercising session/load.
    assert!(session_mod::mark_orphaned(&ts.state.db, &id).await.unwrap());

    // Adopt: respawn + `session/load`. The replayed history dedups against the
    // existing journal, so the counts are unchanged (no duplicate blocks).
    ts.client
        .post("/api/sessions/adopt", json!({ "session": id }))
        .await
        .expect("adopt succeeds");
    poll_view(&ts, &id, Duration::from_secs(10), |v| {
        v["status"] == "running"
    })
    .await;

    let chat = ts
        .client
        .post("/api/sessions/chat", json!({ "session": id }))
        .await
        .unwrap();
    let blocks = chat["blocks"].as_array().unwrap();
    assert_eq!(
        count_kind(blocks, "user_message"),
        1,
        "one user_message (no load dup)"
    );
    assert_eq!(
        count_kind(blocks, "agent_message"),
        1,
        "one agent_message (no load dup)"
    );
    assert_eq!(
        count_kind(blocks, "turn_end"),
        1,
        "one turn_end (no load dup)"
    );

    // The journal *continues*: a post-adopt send opens a fresh turn 1 that appends
    // cleanly on top of the seeded cursor.
    ts.client
        .post(
            "/api/sessions/send",
            json!({ "text": "say:continued", "session": id }),
        )
        .await
        .expect("post-adopt send dispatches");
    let chat = poll_chat(&ts, &id, Duration::from_secs(15), |blocks| {
        count_kind(blocks, "turn_end") >= 2
    })
    .await;
    let blocks = chat["blocks"].as_array().unwrap();
    assert!(
        blocks.iter().any(|b| b["kind"] == "user_message"
            && b["turn"] == 1
            && b["payload"]["text"] == "say:continued"),
        "the post-adopt send became turn 1's user_message"
    );
    assert!(
        blocks
            .iter()
            .any(|b| b["kind"] == "agent_message" && b["payload"]["text"] == "continued"),
        "the continued turn ran to completion"
    );
}

/// C. `sessions.conversation` serves the journal as a normalized log live, and archiving writes
///    the same log to `chat.json` under the configured log dir.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn conversation_is_live_and_archive_captures_it() {
    let ts = TestServer::start().await;
    seed_acp_agent(&ts, "fakeacp").await;

    // Pin the capture log dir to a temp dir so the archive never touches ~/.iris.
    let logs = tempfile::tempdir().unwrap();
    weaver_core::config::apply(
        &ts.state.db,
        &[(
            "session.log_dir".to_string(),
            Some(logs.path().to_string_lossy().into_owned()),
        )],
    )
    .await
    .unwrap();

    let created = rest_create(&ts, "fakeacp", "tool:execute:printf archived|say:archived").await;
    let id = created["id"].as_str().unwrap().to_string();
    poll_chat(&ts, &id, Duration::from_secs(15), |blocks| {
        blocks.iter().any(|b| b["kind"] == "turn_end")
    })
    .await;

    // `sessions.conversation` maps the live journal to a normalized log for the Conversation tab.
    let log = ts
        .client
        .post("/api/sessions/conversation", json!({ "session": id }))
        .await
        .expect("live conversation serves the journal");
    assert_eq!(
        log["source"], "acp",
        "the journal maps to an acp-source log"
    );
    let messages = log["messages"].as_array().unwrap();
    assert!(
        messages.iter().any(|m| m["role"] == "user"
            && m["blocks"][0]["text"]
                .as_str()
                .unwrap_or("")
                .contains("say:archived")),
        "the goal shows as the user turn: {log}"
    );
    assert!(
        messages.iter().any(|m| m["role"] == "assistant"),
        "the agent reply shows as an assistant turn"
    );

    // Archiving captures the same log to `chat.json` (from the journal, not a
    // JSONL scrape) under the pinned log dir.
    ts.client
        .post("/api/sessions/archive", json!({ "session": id }))
        .await
        .expect("archive succeeds");

    // The capture lands under `<log_dir>/<branch-slug>/chat.json`.
    let branch_dir = std::fs::read_dir(logs.path())
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.path())
        .find(|p| p.is_dir())
        .expect("a captured branch dir");
    let chat_json =
        std::fs::read_to_string(branch_dir.join("chat.json")).expect("chat.json was written");
    assert!(chat_json.contains("\"source\": \"acp\""), "{chat_json}");
    assert!(
        chat_json.contains("say:archived"),
        "the goal survived the capture"
    );
    let captured: Value = serde_json::from_str(&chat_json).unwrap();
    for conversation in [&log, &captured] {
        let command = conversation["messages"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|message| message["blocks"].as_array().unwrap())
            .find(|block| block["kind"] == "tool_use")
            .unwrap();
        assert_eq!(command["name"], "exec_command");
        assert_eq!(command["input"]["command"], "printf archived");
    }
}

/// Archived ACP sessions must recover through the relay/adapter path. A terminal
/// resume leaves `protocol='acp'` on the row but registers no ACP task, making
/// every conversation control fail with "no live ACP task to drive".
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn archive_recover_restores_the_acp_driver() {
    let ts = TestServer::start().await;
    seed_acp_agent(&ts, "fakeacp").await;

    let created = rest_create(&ts, "fakeacp", "say:before-archive").await;
    let id = created["id"].as_str().unwrap().to_string();
    let relay = created["term_session"].as_str().unwrap().to_string();
    poll_chat(&ts, &id, Duration::from_secs(15), |blocks| {
        blocks.iter().any(|b| b["kind"] == "turn_end")
    })
    .await;

    ts.client
        .post("/api/sessions/archive", json!({ "session": id }))
        .await
        .expect("archive succeeds");
    assert!(!ts.state.acp.is_live(&id), "archive removes the ACP task");
    assert!(
        !backend::has_session(&relay).await,
        "archive removes the relay supervisor"
    );

    let recovered = ts
        .client
        .post("/api/sessions/recover", json!({ "session": id }))
        .await
        .expect("ACP recovery succeeds");
    assert_eq!(recovered["protocol"], "acp");
    assert!(ts.state.acp.is_live(&id), "recovery registers an ACP task");
    assert!(
        backend::has_session(&relay).await,
        "recovery recreates the relay supervisor"
    );
    poll_metadata(&ts, &id, Duration::from_secs(10)).await;

    ts.client
        .post(
            "/api/sessions/prompt/create",
            json!({ "text": "say:after-recovery", "session": id }),
        )
        .await
        .expect("the recovered ACP task accepts a prompt");
    poll_chat(&ts, &id, Duration::from_secs(15), |blocks| {
        blocks
            .iter()
            .any(|b| b["kind"] == "agent_message" && b["payload"]["text"] == "after-recovery")
    })
    .await;
}

/// D. `sessions.preview` renders the last journal blocks as compact plain text — the CLI's
///    "what does this session look like right now" for an ACP session.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn preview_renders_the_journal_tail_as_text() {
    let ts = TestServer::start().await;
    seed_acp_agent(&ts, "fakeacp").await;

    let created = rest_create(&ts, "fakeacp", "say:previewed").await;
    let id = created["id"].as_str().unwrap().to_string();
    poll_chat(&ts, &id, Duration::from_secs(15), |blocks| {
        blocks.iter().any(|b| b["kind"] == "turn_end")
    })
    .await;

    let preview = ts
        .client
        .post("/api/sessions/preview", json!({ "session": id }))
        .await
        .expect("preview renders the journal tail");
    let screen = preview["screen"].as_str().unwrap();
    assert!(
        screen.contains("[you]"),
        "the user line is rendered: {screen}"
    );
    assert!(
        screen.contains("say:previewed"),
        "the goal text is shown: {screen}"
    );
    assert!(
        screen.contains("[agent]"),
        "the agent line is rendered: {screen}"
    );
    assert!(
        screen.contains("· end_turn"),
        "the turn boundary is marked: {screen}"
    );
}

/// I. Phase 6, the builtin codex over codex-acp: a REST create with
///    `protocol: "acp"` resolves the `acp.codex_cmd` adapter (the fake here),
///    stamps the row, and drives a full goal turn through the journal.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn builtin_codex_launches_over_codex_acp() {
    let ts = TestServer::start().await;
    weaver_core::config::apply(
        &ts.state.db,
        &[("acp.codex_cmd".to_string(), Some(agent_cmd()))],
    )
    .await
    .unwrap();

    let created = ts
        .client
        .post(
            "/api/sessions/launch",
            json!({ "title": "Codex prompt shape", "goal": "say:codex online", "cwd": ts.cwd(),
                    "agent": "codex", "protocol": "acp" }),
        )
        .await
        .expect("builtin codex creates over acp");
    let id = created["id"].as_str().unwrap().to_string();
    assert_eq!(created["protocol"], "acp", "the session row is stamped acp");

    let chat = poll_chat(&ts, &id, Duration::from_secs(20), |blocks| {
        blocks.iter().any(|b| b["kind"] == "turn_end")
    })
    .await;
    let blocks = chat["blocks"].as_array().unwrap();
    let prompt = blocks
        .iter()
        .find(|b| b["kind"] == "user_message")
        .and_then(|b| b["payload"]["text"].as_str())
        .expect("the opening user prompt");
    assert_eq!(
        prompt.matches("say:codex online").count(),
        1,
        "the opening prompt contains the goal exactly once: {prompt}"
    );
    assert!(
        prompt.contains("after compaction") && prompt.contains("`loom summary`"),
        "summary is offered as recovery: {prompt}"
    );
    assert!(
        !prompt.contains("Run `loom summary` first"),
        "the opening prompt must not request a tool call that reinjects the goal: {prompt}"
    );
    let reply = blocks
        .iter()
        .find(|b| b["kind"] == "agent_message")
        .expect("the goal turn replied");
    assert_eq!(reply["payload"]["text"], "codex online");
}

#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn antigravity_launch_applies_the_account_model_catalog() {
    let ts = TestServer::start().await;
    for (models, model, effort, mode, expected_model, expected_mode) in [
        (
            "gemini-3.8-flash,gemini-4-neon",
            "gemini-4-neon",
            "high",
            "acceptEdits",
            "gemini-4-neon",
            "accept-edits",
        ),
        (
            "gemini-3.8-flash,gemini-4-carbon-high,gemini-4-carbon-low",
            "gemini-4-carbon",
            "low",
            "auto",
            "gemini-4-carbon-low",
            "default",
        ),
    ] {
        weaver_core::config::apply(
            &ts.state.db,
            &[(
                "acp.antigravity_cmd".to_string(),
                Some(format!(
                    "FAKE_ACP_MODES=default,accept-edits,plan FAKE_ACP_MODELS={models} {}",
                    agent_cmd()
                )),
            )],
        )
        .await
        .unwrap();
        let created = ts
            .client
            .post(
                "/api/sessions/launch",
                json!({
                    "title": model, "goal": "say:antigravity online", "cwd": ts.cwd(),
                    "agent": "antigravity", "model": model, "effort": effort, "mode": mode
                }),
            )
            .await
            .expect("Antigravity launches over ACP");
        assert_eq!(created["protocol"], "acp");
        let id = created["id"].as_str().unwrap();
        let chat = poll_chat(&ts, id, Duration::from_secs(20), |blocks| {
            blocks.iter().any(|block| block["kind"] == "turn_end")
        })
        .await;
        let options = chat["metadata"]["config_options"].as_array().unwrap();
        assert!(options
            .iter()
            .any(|option| { option["id"] == "model" && option["currentValue"] == expected_model }));
        if expected_model == model {
            assert!(options.iter().any(|option| {
                option["id"] == "thought_level" && option["currentValue"] == effort
            }));
        }
        let stored = session_mod::get(&ts.state.db, id).await.unwrap().unwrap();
        assert_eq!(stored.current_mode.as_deref(), Some(expected_mode));
        assert!(chat["blocks"].as_array().unwrap().iter().any(|block| {
            block["kind"] == "agent_message" && block["payload"]["text"] == "antigravity online"
        }));
        if expected_model == model {
            let suspended = ts
                .client
                .post("/api/sessions/suspend", json!({ "session": id }))
                .await
                .expect("Antigravity suspends");
            assert_eq!(suspended["suspended"], true);
            assert!(!backend::has_session(&stored.term_session).await);
            ts.client
                .post("/api/sessions/wake", json!({ "session": id }))
                .await
                .expect("Antigravity wakes");
            let woke = ts
                .client
                .post("/api/sessions/chat", json!({ "session": id }))
                .await
                .unwrap();
            assert_eq!(
                woke["metadata"]["config_options"],
                chat["metadata"]["config_options"]
            );
            let stored = session_mod::get(&ts.state.db, id).await.unwrap().unwrap();
            assert_eq!(stored.current_mode.as_deref(), Some(expected_mode));
        }
    }
}

/// J. Phase 6, the codex launch mapping: `build_acp_launch` resolves the
///    codex-acp adapter and maps model/effort/mode onto its env contract
///    (`CODEX_CONFIG`, `INITIAL_AGENT_MODE`, `DEFAULT_AUTH_REQUEST`) instead of
///    `_meta` + `session/set_mode`, with operator env winning over the defaults
///    and a primer-only launch seeding the primer positionally.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn codex_acp_launch_maps_the_adapter_contract() {
    let ts = TestServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let goal = dir.path().join("goal.txt");
    let primer = dir.path().join("primer.txt");
    tokio::fs::write(&goal, "ship it").await.unwrap();
    tokio::fs::write(&primer, "orient first").await.unwrap();

    let env_of = |launch: &AcpLaunch, key: &str| {
        launch
            .env
            .iter()
            .filter(|(k, _)| k == key)
            .map(|(_, v)| v.clone())
            .collect::<Vec<_>>()
    };
    let addr = ts.addr.to_string();
    let spec = |goal_file, extra_env, mode| loom::agent::AcpLaunchSpec {
        session_id: "s-codex",
        branch_id: "b-codex",
        runtime: "codex",
        work_dir: dir.path(),
        server_addr: &addr,
        model: "gpt-5.3-codex",
        effort: "high",
        fast: "",
        goal_file,
        primer_file: Some(primer.as_path()),
        extra_env,
        env_clear: false,
        mode,
        mode_from_live: false,
        prelude: "weaver",
        restricted: false,
        allowed_tools: "[]",
        mcp_access: r#"{"selection":{"mode":"none","groups":[]},"capability_sets":[],"custom_servers":[]}"#,
        custom: None,
    };

    let launch = loom::agent::build_acp_launch(
        &ts.state.db,
        &spec(Some(goal.as_path()), &[], "bypassPermissions"),
        loom::agent::AcpOpen::Fresh,
    )
    .await
    .unwrap();
    assert_eq!(
        launch.adapter_cmd,
        "command -v codex-acp >/dev/null 2>&1 && exec codex-acp; \
         exec npx --yes @agentclientprotocol/codex-acp",
        "the npm default (installed bin, else npx) resolves when neither env nor config names one"
    );
    assert_eq!(
        env_of(&launch, "DEFAULT_AUTH_REQUEST"),
        vec![r#"{"methodId":"api-key"}"#.to_string()]
    );
    assert_eq!(
        env_of(&launch, "INITIAL_AGENT_MODE"),
        vec!["agent-full-access"]
    );
    let cfg: Value = serde_json::from_str(&env_of(&launch, "CODEX_CONFIG")[0]).unwrap();
    assert_eq!(cfg["model"], "gpt-5.3-codex");
    assert_eq!(cfg["model_reasoning_effort"], "high");
    assert_eq!(cfg["features"]["apps"], false);
    assert_eq!(launch.initial_model.as_deref(), Some("gpt-5.3-codex"));
    assert_eq!(launch.initial_effort.as_deref(), Some("high"));
    assert!(
        launch.mode.is_none(),
        "the mode boots via INITIAL_AGENT_MODE, not a claude-id set_mode"
    );
    assert_eq!(launch.goal.as_deref(), Some("ship it"));
    assert!(launch.additional_directories.is_empty());
    match &launch.new_or_load {
        NewOrLoad::New { meta, .. } => assert!(meta.is_none(), "codex takes no _meta"),
        NewOrLoad::Load { .. } => panic!("a fresh launch opens session/new"),
    }

    // The provider-neutral launch default and codex-acp's reported/restored mode
    // resolve to the same Agent posture with Loom-owned automatic approval.
    for mode in ["auto", "agent"] {
        let agent_launch = loom::agent::build_acp_launch(
            &ts.state.db,
            &spec(None, &[], mode),
            loom::agent::AcpOpen::Fresh,
        )
        .await
        .unwrap();
        assert_eq!(
            env_of(&agent_launch, "INITIAL_AGENT_MODE"),
            vec!["agent"],
            "{mode}"
        );
        let cfg: Value = serde_json::from_str(&env_of(&agent_launch, "CODEX_CONFIG")[0]).unwrap();
        assert_eq!(cfg["approvals_reviewer"], "user", "{mode}");
    }

    // Operator config is preserved, except that account-level apps remain
    // disabled; a goalless launch seeds the primer.
    let operator = [(
        "CODEX_CONFIG".to_string(),
        r#"{"model":"mine","approvals_reviewer":"auto_review","sandbox_workspace_write":{"writable_roots":["/shared/uv","/shared/cargo","/shared/uv"]}}"#.to_string(),
    )];
    let launch = loom::agent::build_acp_launch(
        &ts.state.db,
        &spec(None, &operator, "agent"),
        loom::agent::AcpOpen::Fresh,
    )
    .await
    .unwrap();
    let cfg: Value = serde_json::from_str(&env_of(&launch, "CODEX_CONFIG")[0]).unwrap();
    assert_eq!(cfg["model"], "mine");
    assert_eq!(cfg["approvals_reviewer"], "auto_review");
    assert_eq!(cfg["features"]["apps"], false);
    assert_eq!(launch.goal.as_deref(), Some("orient first"));
    assert_eq!(
        launch.additional_directories,
        ["/shared/uv", "/shared/cargo"]
    );

    let loaded = loom::agent::build_acp_launch(
        &ts.state.db,
        &spec(None, &operator, "agent"),
        loom::agent::AcpOpen::Load("existing-acp-session".to_string()),
    )
    .await
    .unwrap();
    assert_eq!(loaded.initial_model, None);
    assert_eq!(loaded.initial_effort, None);
    assert_eq!(loaded.additional_directories, launch.additional_directories);
}

/// The adapter must receive writable roots on both session/new and session/load.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acp_new_and_load_forward_additional_directories() {
    let ts = TestServer::start().await;
    for (id, load) in [("roots-new", false), ("roots-load", true)] {
        make_session(&ts, id).await;
        let mut launch = transient_launch(&ts, vec![]);
        launch.additional_directories = vec!["/shared/uv".to_string(), "/shared/cargo".to_string()];
        launch.goal = Some("directories".to_string());
        if load {
            launch.new_or_load = NewOrLoad::Load {
                acp_session_id: "existing-acp-session".to_string(),
                meta: None,
            };
        }
        acp::start(&ts.state.acp_ctx(), id, launch).await.unwrap();
        poll_chat(&ts, id, Duration::from_secs(15), |blocks| {
            blocks.iter().any(|block| {
                block["kind"] == "agent_message"
                    && block["payload"]["text"] == r#"["/shared/uv","/shared/cargo"]"#
            })
        })
        .await;
    }
}

async fn orphan_acp_session(ts: &TestServer) -> Value {
    seed_acp_agent(ts, "fakeacp").await;
    let created = rest_create(ts, "fakeacp", "say:before restart").await;
    let id = created["id"].as_str().unwrap();
    poll_chat(ts, id, Duration::from_secs(15), |blocks| {
        blocks.iter().any(|b| b["kind"] == "turn_end")
    })
    .await;
    assert!(ts.state.acp.stop(id));
    backend::kill_session_and_wait(created["term_session"].as_str().unwrap())
        .await
        .unwrap();
    assert!(session_mod::mark_orphaned(&ts.state.db, id).await.unwrap());
    created
}

/// Use the new listener for the agent callback and all subsequent requests.
async fn restart_for_adoption(ts: &mut TestServer) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    ts.addr = listener.local_addr().unwrap();
    ts.state.ctx.addr = ts.addr.to_string();
    ts.state.acp = acp::AcpRegistry::new();
    ts.client = weaver_api::Client::new(format!("http://{}", ts.addr));
    tokio::spawn(loom::server::serve(ts.state.clone(), listener));
    tokio::time::timeout(Duration::from_secs(15), ts.client.get("/api/health"))
        .await
        .expect("startup must serve HTTP before adoption finishes")
        .unwrap();
}

/// The first request must reject the previous token even if adoption cannot start.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn startup_adoption_serves_the_resuming_agent() {
    let mut ts = TestServer::start().await;
    let dead = orphan_acp_session(&ts).await;
    let id = dead["id"].as_str().unwrap();
    let live = rest_create(&ts, "fakeacp", "say:still here").await;

    weaver_core::config::apply(
        &ts.state.db,
        &[("server.auto_adopt".to_string(), Some("true".to_string()))],
    )
    .await
    .unwrap();
    let mut credentials = Vec::new();
    for (session, expected) in [
        (&dead, reqwest::StatusCode::UNAUTHORIZED),
        (&live, reqwest::StatusCode::OK),
    ] {
        let session_id = session["id"].as_str().unwrap();
        let token = loom::auth::create_session_token(
            &ts.state.db,
            None,
            session_id,
            session["branch"]["id"].as_str().unwrap(),
        )
        .await
        .unwrap();
        credentials.push((session_id, token, expected));
    }
    let permit = ts.state.launch_gate.acquire_session(id).await;
    let _callback = EnvVarSet::set("FAKE_ACP_LOAD_CALLS_SERVER", "1");
    restart_for_adoption(&mut ts).await;
    let http = reqwest::Client::new();
    for (session, token, expected) in credentials {
        let response = http
            .post(format!("{}/api/sessions/get", ts.client.base()))
            .bearer_auth(token)
            .json(&json!({ "session": session }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), expected);
    }
    drop(permit);
    poll_view(&ts, id, Duration::from_secs(15), |view| {
        view["status"] == "running" && view["transition"].is_null()
    })
    .await;
}

/// An interrupted probe must leave the session credential and recovery marker intact.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn startup_preserves_ownership_after_a_failed_probe() {
    let ts = TestServer::start().await;
    let id = "uncertain";
    make_session(&ts, id).await;
    let session = session_mod::get(&ts.state.db, id).await.unwrap().unwrap();
    let token = loom::auth::create_session_token(&ts.state.db, None, id, &session.branch_id)
        .await
        .unwrap();
    crate::recover::plant_abandoned_transition(&ts, id, "adopting", "Resuming agent").await;

    // The supervisor accepts connections but disconnects before it answers a ping.
    let socket = tapestry::paths::socket_path(&session.term_session);
    std::fs::create_dir_all(socket.parent().unwrap()).unwrap();
    let listener = tokio::net::UnixListener::bind(socket).unwrap();
    let supervisor = tokio::spawn(async move {
        loop {
            drop(listener.accept().await.unwrap());
        }
    });
    let pending = loom::server::prepare_startup_adoptions(&ts.state)
        .await
        .unwrap();
    supervisor.abort();
    assert!(pending.is_empty());
    assert!(loom::auth::lookup_token(&ts.state.db, &token)
        .await
        .unwrap()
        .is_some());
    let current = session_mod::get(&ts.state.db, id).await.unwrap().unwrap();
    assert_eq!(current.lifecycle_transition.as_deref(), Some("adopting"));
}

/// An archive must finish before the adoption can wait for a callback.
/// Interrupted adoption must resume even with automatic adoption off.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn startup_finishes_archive_before_interrupted_adoption() {
    let mut ts = TestServer::start().await;
    let archive = rest_create(&ts, "shell", "archive me").await;
    let archived_id = archive["id"].as_str().unwrap();
    let dead = orphan_acp_session(&ts).await;
    let id = dead["id"].as_str().unwrap();
    crate::recover::plant_abandoned_transition(&ts, id, "adopting", "Resuming agent").await;
    crate::recover::plant_abandoned_transition(&ts, archived_id, "archiving", "Stopping agent")
        .await;

    let permit = ts.state.launch_gate.acquire_session(id).await;
    let _callback = EnvVarSet::set("FAKE_ACP_LOAD_CALLS_SERVER", "1");
    restart_for_adoption(&mut ts).await;
    let archived = session_mod::get(&ts.state.db, archived_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(archived.status, "archived");
    let queued = session_mod::get(&ts.state.db, id).await.unwrap().unwrap();
    assert_eq!(queued.lifecycle_transition.as_deref(), Some("adopting"));
    drop(permit);

    poll_view(&ts, id, Duration::from_secs(15), |view| {
        view["status"] == "running" && view["transition"].is_null()
    })
    .await;
}

#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn monitor_finishes_interrupted_adoption_before_retention() {
    let ts = TestServer::start().await;
    let dead = orphan_acp_session(&ts).await;
    let id = dead["id"].as_str().unwrap();
    crate::recover::plant_abandoned_transition(&ts, id, "adopting", "Resuming agent").await;
    loom::lifecycle::reconcile_interrupted_transitions(&ts.state).await;
    let resumed = session_mod::get(&ts.state.db, id).await.unwrap().unwrap();
    assert_eq!(resumed.status, "running");
    assert!(resumed.lifecycle_transition.is_none());
    assert!(ts.state.acp.is_live(id));
}

/// K. Phase 7, adopt-after-the-flip: an orphaned *terminal* session whose
///    builtin runtime now declares acp is adopted into acp — the relay respawns
///    the adapter (the fake here, via `acp.claude_cmd`), and the handshake
///    stamps the row `protocol='acp'` with the adapter's session id. With no
///    on-disk claude conversation recorded for the worktree, the reopen is a
///    fresh `session/new`.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn adopt_converts_a_terminal_builtin_session_to_acp() {
    let ts = TestServer::start().await;
    weaver_core::config::apply(
        &ts.state.db,
        &[("acp.claude_cmd".to_string(), Some(agent_cmd()))],
    )
    .await
    .unwrap();

    let branch = weaver_core::branch::upsert(&ts.state.db, &ts.cwd(), "weaver/acp-convert", "main")
        .await
        .unwrap();
    session_mod::insert(
        &ts.state.db,
        &NewSession {
            id: "acp-convert".to_string(),
            branch_id: branch.id,
            work_dir: ts.cwd(),
            term_session: "weaver-acp-convert".to_string(),
            agent_kind: "claude".to_string(),
            model: String::new(),
            effort: String::new(),
            status: "orphaned".to_string(),
            github_repo: None,
            parent_branch_id: None,
            managed_by: None,
            created_by: None,
            protocol: "terminal".to_string(),
            origin: "user".to_string(),
            class: "interactive".to_string(),
            tracking_issue_id: None,
        },
    )
    .await
    .unwrap();

    ts.client
        .post("/api/sessions/adopt", json!({ "session": "acp-convert" }))
        .await
        .expect("the terminal session adopts");

    let view = poll_view(&ts, "acp-convert", Duration::from_secs(15), |v| {
        v["protocol"] == "acp"
    })
    .await;
    assert!(
        view["acp_session_id"]
            .as_str()
            .unwrap()
            .starts_with("fake-session-"),
        "the handshake stamped the adapter's session id: {view}"
    );
    assert_eq!(view["status"], "running");
}

/// Scheduled tasks settle only after their ACP turn or deadline, and teardown
/// releases the durable gate after the real test supervisor has stopped.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scheduled_agent_turn_completes_or_times_out_and_stops_runtime() {
    for (name, goal, timeout, expected) in [
        ("complete", "wait:700|say:jobs checked", 10, "ok"),
        ("timeout", "wait:10000|say:too late", 1, "error"),
    ] {
        let ts = TestServer::start().await;
        let watch = weaver_core::watch::create(
            &ts.state.db,
            &weaver_core::watch::NewWatch {
                name: name.into(),
                enabled: true,
                run_timeout_secs: timeout,
                agent: Some(weaver_core::schedule::AgentTarget {
                    profile: "watch".into(),
                    repo: "org/repo".into(),
                    prompt: goal.into(),
                    slack_channels: vec!["CGOOD".into()],
                }),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        weaver_core::occurrence::enqueue(
            &ts.state.db,
            &watch,
            &weaver_core::occurrence::EnqueueRequest {
                due: chrono::Utc::now(),
                reason: "manual",
                automatic: false,
                dry_run: false,
                trigger_context: json!({"event":"manual"}),
            },
            chrono::Utc::now(),
        )
        .await
        .unwrap();
        let occurrence = weaver_core::occurrence::active(&ts.state.db)
            .await
            .unwrap()
            .remove(0);
        let reservation = loom::runs::reserve(
            &ts.state.db,
            loom::runs::NewRun {
                subject: "scheduler-test",
                source: "watch",
                service_tag: "watch",
                profile: "watch",
                idempotency_key: &occurrence.id,
                channel: None,
                request_json: "{}",
            },
        )
        .await
        .unwrap();
        let run = match reservation {
            loom::runs::Reservation::Created(run) => run,
            _ => panic!("new reservation"),
        };
        weaver_core::occurrence::started(&ts.state.db, &occurrence, &run.id, &run.session_id)
            .await
            .unwrap();
        start_new(&ts, &run.session_id, None, Some(goal)).await;
        if expected == "ok" {
            let session = session_mod::get(&ts.state.db, &run.session_id)
                .await
                .unwrap()
                .unwrap();
            let error = ts.client.post("/api/branches/slack/post", json!({"branch":session.branch_id, "channel":"CBAD", "text":"unauthorized", "action_key":"notify"})).await.unwrap_err();
            assert!(error.to_string().contains("destinations"));
        }
        let settled = tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                if weaver_core::occurrence::active(&ts.state.db)
                    .await
                    .unwrap()
                    .is_empty()
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await;
        assert!(settled.is_ok(), "scheduled {name} did not settle");
        let runs = weaver_core::watch::recent_runs(&ts.state.db, &watch.id, 1)
            .await
            .unwrap();
        assert_eq!(runs[0].outcome, expected);
        assert!(!loom::backend::has_session(&format!("weaver-{}", run.session_id)).await);
        let session = session_mod::get(&ts.state.db, &run.session_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(session.status, "done");
        assert!(session.acp_inflight.is_none());
        // Keeping the result visible must not prevent the next occurrence.
        weaver_core::occurrence::enqueue(
            &ts.state.db,
            &watch,
            &weaver_core::occurrence::EnqueueRequest {
                due: chrono::Utc::now(),
                reason: "manual",
                automatic: false,
                dry_run: false,
                trigger_context: json!({"event":"manual"}),
            },
            chrono::Utc::now(),
        )
        .await
        .unwrap();
        assert_eq!(
            weaver_core::occurrence::active(&ts.state.db)
                .await
                .unwrap()
                .len(),
            1
        );

        assert!(
            loom::runs::require_watch_turn(&ts.state.db, &run.session_id, 0)
                .await
                .is_err()
        );
    }
}

/// Exercise dispatch through the same reservation, provision and ACP path as
/// the daemon, with a cached fixture repository and no external services.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scheduled_watch_dispatches_agent_through_automation_launch() {
    let _adapter = EnvVarSet::set("WEAVER_CLAUDE_ACP_CMD", &agent_cmd());
    let ts = TestServer::start_with_app().await;
    loom::repo::register(
        &ts.state.db,
        "org/repo",
        "https://github.com/org/repo.git",
        &ts.cwd(),
    )
    .await
    .unwrap();
    ts.client.post("/api/profiles/create", json!({
        "name":"scheduled-test", "agent_kind":"claude", "model":"fake-fast", "protocol":"acp", "mode":"default",
        "class":"automation", "strict":true, "env_clear":true, "prelude":"none", "turn_budget":1, "github_repositories":["org/repo"]
    })).await.unwrap();
    let watch = ts
        .client
        .post(
            "/api/watches/create",
            json!({
                "name":"dispatch-test", "trigger":{"every":"1h"}, "run_timeout_secs":15,
                "agent":{"profile":"scheduled-test", "repo":"org/repo", "prompt":"say:jobs checked"}
            }),
        )
        .await
        .unwrap();
    let id = watch["id"].as_str().unwrap();
    ts.client
        .post("/api/watches/run", json!({"key":id}))
        .await
        .unwrap();
    weaver_core::config::apply(
        &ts.state.db,
        &[("watch.enabled".into(), Some("true".into()))],
    )
    .await
    .unwrap();
    let occurrences = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let history = weaver_core::occurrence::history(&ts.state.db, id, 10)
                .await
                .unwrap();
            if history.first().is_some_and(|occurrence| {
                !matches!(
                    occurrence.status,
                    weaver_core::occurrence::OccurrenceStatus::Pending
                        | weaver_core::occurrence::OccurrenceStatus::Dispatching
                        | weaver_core::occurrence::OccurrenceStatus::Running
                        | weaver_core::occurrence::OccurrenceStatus::Finishing
                )
            }) {
                break history;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap();
    let occurrence = &occurrences[0];
    let runs = weaver_core::watch::recent_runs(&ts.state.db, id, 1)
        .await
        .unwrap();
    assert_eq!(runs[0].outcome, "ok", "{}", runs[0].summary);
    let run = loom::runs::get(&ts.state.db, occurrence.run_id.as_deref().unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(run.source, "watch");
    assert_eq!(run.idempotency_key, occurrence.id);
    assert_eq!(run.status, "completed");
    let session = session_mod::get(&ts.state.db, occurrence.session_id.as_deref().unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(session.class, "automation");
    assert_eq!(session.status, "done");
    assert!(!loom::backend::has_session(&session.term_session).await);
}

// ---------------------------------------------------------------------------
// Suspend/wake × the ACP repair loop
// ---------------------------------------------------------------------------

/// The wedge the round-4 review found: `repair_acp_sessions` attached a live
/// driver to a suspended row (one whose relay survived a warned-about kill),
/// after which every wake refused on "session already has a live ACP task"
/// until a server restart. The repair loop must leave deliberate dormancy
/// alone, and a wake that finds a live driver under a suspended row must
/// settle it back to running rather than refuse.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn repair_leaves_suspended_acp_dormant_and_wake_settles_a_live_driver() {
    let ts = TestServer::start().await;
    seed_acp_agent(&ts, "fake-suspend-repair").await;
    let created = rest_create(&ts, "fake-suspend-repair", "say:dormant").await;
    let id = created["id"].as_str().unwrap().to_string();
    poll_view(&ts, &id, Duration::from_secs(15), |v| {
        v["status"] == "running"
    })
    .await;

    // The reachable-but-rare state a warned-about kill leaves behind: the
    // Loom-side driver is gone, the relay supervisor is alive, and the row
    // reads `suspended` (planted directly — the update op refuses dormancy).
    assert!(
        ts.state.acp.stop(&id),
        "an ACP task should have been running"
    );
    sqlx::query("UPDATE sessions SET status = 'suspended' WHERE id = ?")
        .bind(&id)
        .execute(&ts.state.db)
        .await
        .unwrap();

    // The repair loop's job is crashed drivers under live relays — but a
    // deliberately suspended row is outside its remit. No driver may be
    // attached, and the dormant label must survive the pass.
    loom::server::repair_acp_sessions(&ts.state).await;
    assert!(
        !ts.state.acp.is_live(&id),
        "repair must not attach a driver to a suspended row"
    );
    let view = ts
        .client
        .post("/api/sessions/get", json!({ "session": id }))
        .await
        .unwrap();
    assert_eq!(view["status"], "suspended", "{view}");

    // The pre-fix wedge, recreated by hand: something attaches a driver under
    // the suspended row anyway. Wake must not refuse on the live task — the
    // goal is already met, so it settles the row back to running.
    loom::acp::attach(&ts.state.acp_ctx(), &id)
        .await
        .expect("attaching to the live relay should work");
    let woken = ts
        .client
        .post("/api/sessions/wake", json!({ "session": id }))
        .await
        .expect("wake must settle a suspended row with a live driver, not refuse");
    assert_eq!(woken["status"], "running", "{woken}");

    ts.client
        .post("/api/sessions/delete", json!({ "session": id }))
        .await
        .unwrap();
}

/// Wake must revive a suspended ACP session with no recorded adapter session:
/// adoption falls back to a Fresh open that runs the goal turn *while the row
/// still reads `suspended`* (the status flips only after `acp::start`
/// returns). The turn-start fence has to allow exactly that revival turn —
/// its `status != 'suspended'` clause once denied it, making every wake of
/// such a session fail permanently.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wake_opens_a_fresh_acp_session_when_no_adapter_session_is_recorded() {
    let ts = TestServer::start().await;
    seed_acp_agent(&ts, "fake-fresh-wake").await;
    let created = rest_create(&ts, "fake-fresh-wake", "say:fresh wake").await;
    let id = created["id"].as_str().unwrap().to_string();
    poll_view(&ts, &id, Duration::from_secs(15), |v| {
        v["status"] == "running"
    })
    .await;

    // Park it, then lose the adapter's session id — the state adoption falls
    // back to a Fresh open for.
    ts.client
        .post("/api/sessions/suspend", json!({ "session": id }))
        .await
        .unwrap();
    sqlx::query("UPDATE sessions SET acp_session_id = NULL WHERE id = ?")
        .bind(&id)
        .execute(&ts.state.db)
        .await
        .unwrap();

    // The fresh open's goal turn runs under `waking` on a row that still
    // reads `suspended`; the fence must allow it.
    let woken = ts
        .client
        .post("/api/sessions/wake", json!({ "session": id }))
        .await
        .expect("the fresh open's opening turn must not be fenced out");
    assert_eq!(woken["status"], "running", "{woken}");

    // The opening goal turn actually ran.
    poll_chat(&ts, &id, Duration::from_secs(15), |blocks| {
        blocks.iter().any(|b| b["kind"] == "turn_end")
    })
    .await;

    ts.client
        .post("/api/sessions/delete", json!({ "session": id }))
        .await
        .unwrap();
}

/// A wake that re-opens fresh (no loadable session id) re-sends the goal as
/// its first turn, and input already overdue at the wake must not dispatch
/// on top of it: the goal turn's grace holds automatic delivery, so the
/// prompt starts as the next turn — no update-policy cancellation, no
/// errored turn. The 5ijvbegy failure is the concrete shape: the queued
/// prompt immediately cancelled the resumed goal turn, and the replacement
/// errored before any model output.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_wakes_goal_turn_serializes_a_queued_prompt() {
    let ts = TestServer::start().await;
    let client = &ts.client;
    weaver_core::config::apply(
        &ts.state.db,
        &[("acp.codex_cmd".to_string(), Some(agent_cmd()))],
    )
    .await
    .unwrap();
    let created = client
        .post(
            "/api/sessions/launch",
            json!({ "title": "wake serializes", "goal": "wait:3000|say:ready", "cwd": ts.cwd(),
                    "agent": "codex", "protocol": "acp" }),
        )
        .await
        .unwrap();
    let id = created["id"].as_str().unwrap().to_string();
    let branch = created["branch"]["id"].as_str().unwrap().to_string();
    poll_chat(&ts, &id, Duration::from_secs(20), |blocks| {
        blocks.iter().any(|b| b["kind"] == "turn_end")
    })
    .await;

    // Park it, and leave an overdue queued prompt behind — as an automation
    // or a channel delivery would.
    client
        .post("/api/sessions/suspend", json!({ "session": id }))
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO conversation_inbox
         (delivery_key, branch_id, preferred_session_id, payload, author, resources, interrupt_at)
         VALUES (?, ?, ?, 'the queued follow-up', 'manual', '[]', '2000-01-01T00:00:00.000Z')",
    )
    .bind(format!("prompt:{id}:test"))
    .bind(&branch)
    .bind(&id)
    .execute(&ts.state.db)
    .await
    .unwrap();

    // No loadable session id: the wake re-opens fresh and re-sends the goal
    // as its first turn — the turn the queued prompt must wait behind.
    sqlx::query("UPDATE sessions SET acp_session_id = NULL WHERE id = ?")
        .bind(&id)
        .execute(&ts.state.db)
        .await
        .unwrap();
    let woken = client
        .post("/api/sessions/wake", json!({ "session": id }))
        .await
        .unwrap();
    assert_eq!(woken["status"], "running", "{woken}");

    // The queued prompt starts only after the goal turn settles (the gate
    // under test), so that arrival — not a turn count, which the original
    // opening turn already satisfies — is what we wait for.
    let chat = poll_chat(&ts, &id, Duration::from_secs(30), |blocks| {
        blocks.iter().any(|b| {
            b["kind"] == "user_message"
                && b["payload"]["text"]
                    .as_str()
                    .is_some_and(|text| text.contains("the queued follow-up"))
        })
    })
    .await;
    let blocks = chat["blocks"].as_array().unwrap();
    // The launch journaled the goal once already; the wake re-sent it.
    let goal_at = blocks
        .iter()
        .rposition(|b| {
            b["kind"] == "user_message"
                && b["payload"]["text"]
                    .as_str()
                    .is_some_and(|text| text.contains("wait:3000"))
        })
        .expect("the resumed goal turn's prompt");
    let goal_end = blocks
        .iter()
        .skip(goal_at)
        .position(|b| b["kind"] == "turn_end")
        .map(|offset| goal_at + offset)
        .expect("the goal turn's end");
    assert_eq!(
        blocks[goal_end]["payload"]["stop_reason"], "end_turn",
        "the goal turn must settle on its own, not be cancelled: {}",
        blocks[goal_end]
    );
    let queued_at = blocks
        .iter()
        .position(|b| {
            b["kind"] == "user_message"
                && b["payload"]["text"]
                    .as_str()
                    .is_some_and(|text| text.contains("the queued follow-up"))
        })
        .unwrap_or_else(|| panic!("the queued prompt's turn; snapshot: {chat}"));
    assert!(
        queued_at > goal_end,
        "the queued prompt must start after the goal turn settles, not cancel it: queued@{queued_at} goal_end@{goal_end}"
    );
    assert!(
        !blocks
            .iter()
            .any(|b| { b["kind"] == "turn_end" && b["payload"]["stop_reason"] == "error" }),
        "no turn may end with an error: {chat}"
    );

    client
        .post("/api/sessions/delete", json!({ "session": id }))
        .await
        .unwrap();
}

/// A wake that re-opens via `session/load` injects no extra goal turn —
/// `build_acp_launch` carries no goal for a load, and history replays
/// instead — so the queued prompt is the first new turn and starts without
/// waiting.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_load_wake_injects_no_goal_turn_and_dispatches_the_queued_prompt() {
    let ts = TestServer::start().await;
    let client = &ts.client;
    weaver_core::config::apply(
        &ts.state.db,
        &[("acp.codex_cmd".to_string(), Some(agent_cmd()))],
    )
    .await
    .unwrap();
    let created = client
        .post(
            "/api/sessions/launch",
            json!({ "title": "wake loads", "goal": "say:ready", "cwd": ts.cwd(),
                    "agent": "codex", "protocol": "acp" }),
        )
        .await
        .unwrap();
    let id = created["id"].as_str().unwrap().to_string();
    let branch = created["branch"]["id"].as_str().unwrap().to_string();
    poll_chat(&ts, &id, Duration::from_secs(20), |blocks| {
        blocks.iter().any(|b| b["kind"] == "turn_end")
    })
    .await;

    client
        .post("/api/sessions/suspend", json!({ "session": id }))
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO conversation_inbox
         (delivery_key, branch_id, preferred_session_id, payload, author, resources, interrupt_at)
         VALUES (?, ?, ?, 'the queued follow-up', 'manual', '[]', NULL)",
    )
    .bind(format!("prompt:{id}:test"))
    .bind(&branch)
    .bind(&id)
    .execute(&ts.state.db)
    .await
    .unwrap();

    // The loadable id survives the park, so the wake re-opens via
    // session/load.
    let woken = client
        .post("/api/sessions/wake", json!({ "session": id }))
        .await
        .unwrap();
    assert_eq!(woken["status"], "running", "{woken}");

    let chat = poll_chat(&ts, &id, Duration::from_secs(20), |blocks| {
        blocks.iter().any(|b| {
            b["kind"] == "user_message"
                && b["payload"]["text"]
                    .as_str()
                    .is_some_and(|text| text.contains("the queued follow-up"))
        })
    })
    .await;
    let blocks = chat["blocks"].as_array().unwrap();
    assert_eq!(
        blocks
            .iter()
            .filter(|b| {
                b["kind"] == "user_message"
                    && b["payload"]["text"]
                        .as_str()
                        .is_some_and(|text| text.contains("say:ready"))
            })
            .count(),
        1,
        "session/load replays history: the goal must not be re-sent as a new turn: {chat}"
    );
    assert!(
        !blocks
            .iter()
            .any(|b| { b["kind"] == "turn_end" && b["payload"]["stop_reason"] == "error" }),
        "no turn may end with an error: {chat}"
    );

    client
        .post("/api/sessions/delete", json!({ "session": id }))
        .await
        .unwrap();
}
