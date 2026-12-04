//! Shared harness for the loom integration suites: a real server bound to a
//! random port, backed by an isolated weaver home (which also isolates the
//! `tapestry` terminal sockets), and a throwaway git repo. See the sibling
//! modules (`sessions`, `terminal`, `scratch`, `files`, `branches`, `archive`)
//! for the focused cases.
//!
//! `TestServer::start` mutates process-global env (`WEAVER_HOME` /
//! `WEAVER_API` / `WEAVER_TAPESTRY_BIN`), so every test that uses it is marked
//! `#[serial]` — they share one binary and would otherwise race on that env.

use std::net::SocketAddr;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use futures_util::SinkExt;
use loom::client::Client;
use loom::AppState;
use loom::Ctx;
use loom::{db, server};
use tempfile::TempDir;
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message;
use weaver_core::config as core_config;
use weaver_core::events::EventBus;

use crate::support::tapestry_bin;
use crate::support_schema::seed_migrated_db;

/// Run `program args` in `dir`, asserting it succeeds.
pub fn sh(dir: &Path, program: &str, args: &[&str]) {
    let status = Command::new(program)
        .args(args)
        .current_dir(dir)
        .status()
        .unwrap_or_else(|e| panic!("failed to run {program}: {e}"));
    assert!(status.success(), "{program} {args:?} failed");
}

/// Best-effort teardown: kill every supervisor whose socket lives under this
/// test's home, so its detached terminal processes don't outlive the test. Sends
/// a raw `KILL` frame (`u32`-BE length `1` + the `KILL` opcode `0x13`) on each
/// socket — synchronous so it is safe to call from `Drop` inside the tokio
/// runtime (where spinning a new runtime would panic).
fn kill_supervisors_in(sock_dir: &Path) {
    use std::io::Write;
    let Ok(entries) = std::fs::read_dir(sock_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("sock") {
            continue;
        }
        if let Ok(mut stream) = std::os::unix::net::UnixStream::connect(&path) {
            let _ = stream.write_all(&[0, 0, 0, 1, 0x13]);
            let _ = stream.flush();
        }
    }
}

/// Seed the command-less `shell` custom agent the suites launch no-op sessions
/// with. A custom agent with no `launch` command execs a bare login shell
/// (hookless → `running` at once), which is exactly the cheap session the tests want.
pub async fn seed_shell_agent(db: &loom::db::Db) {
    loom::custom_agents::set(
        db,
        &loom::custom_agents::CustomAgent {
            name: "shell".to_string(),
            label: "Shell".to_string(),
            setup: String::new(),
            launch: String::new(),
            resume: String::new(),
            reports_status: false,
            protocol: "terminal".to_string(),
            created_at: String::new(),
            updated_at: String::new(),
        },
    )
    .await
    .unwrap();
}

/// Build a throwaway git repo with a single commit on `main`.
fn init_repo(dir: &Path) {
    sh(dir, "git", &["init", "-b", "main"]);
    sh(dir, "git", &["config", "user.email", "t@t.test"]);
    sh(dir, "git", &["config", "user.name", "Test"]);
    std::fs::write(dir.join("README.md"), "hello\n").unwrap();
    sh(dir, "git", &["add", "."]);
    sh(dir, "git", &["commit", "-m", "init"]);
}

/// A running loom server with fully isolated state: its own temp `WEAVER_HOME`
/// (and therefore its own sqlite db and `tapestry` socket dir), plus a temporary
/// working directory that launch-capable constructors initialize as a Git
/// repository. Drop kills any supervisors it spawned; the temp dirs clean
/// themselves up.
pub struct TestServer {
    pub client: Client,
    pub addr: SocketAddr,
    /// The running server's embedded-editor manager (shared `Arc`). The IDE
    /// proxy tests register a stub upstream on it instead of spawning a real
    /// code-server.
    pub ide: std::sync::Arc<loom::ide::IdeManager>,
    /// A clone of the server's [`AppState`] — the DB pool, event bus, and ACP
    /// registry are all `Arc`/pool-shared, so this handle drives the *same*
    /// server (the ACP suite calls `loom::acp::start` on it, and the task
    /// registers in the registry the HTTP routes read).
    pub state: AppState,
    repo: TempDir,
    _home: TempDir,
    /// Fails the test loudly on a deadlock instead of hanging the suite.
    _watchdog: Watchdog,
}

enum GithubFixture {
    Production,
    Gateway(std::sync::Arc<dyn loom::github_trigger::GithubApi>),
    ConfiguredApp(Option<serde_json::Value>),
}

/// Per-test timeout.
///
/// libtest has no such thing: a test that deadlocks blocks the whole suite
/// until CI kills the job, and the output names no test at all. Every test here
/// boots a `TestServer`, so hanging the watchdog off its lifetime covers all of
/// them without touching a single test body.
///
/// On expiry the process aborts — a test thread cannot be unwound from
/// outside — after printing the test's name, which libtest sets as the thread
/// name. Override the budget with `LOOM_TEST_TIMEOUT_SECS=0` to disable it when
/// stepping through a test under a debugger.
struct Watchdog {
    done: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl Watchdog {
    fn start() -> Self {
        let seconds = std::env::var("LOOM_TEST_TIMEOUT_SECS")
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or(120);
        let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        if seconds == 0 {
            return Self { done };
        }
        let test = std::thread::current()
            .name()
            .unwrap_or("<unnamed test>")
            .to_string();
        let flag = done.clone();
        std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + Duration::from_secs(seconds);
            while std::time::Instant::now() < deadline {
                if flag.load(std::sync::atomic::Ordering::Relaxed) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            eprintln!(
                "\n\n=== TEST TIMEOUT ===\n\
                 `{test}` exceeded {seconds}s and is presumed deadlocked.\n\
                 Aborting so the suite reports this test rather than hanging.\n\
                 Raise or disable the budget with LOOM_TEST_TIMEOUT_SECS.\n"
            );
            std::process::abort();
        });
        Self { done }
    }
}

impl Drop for Watchdog {
    fn drop(&mut self) {
        self.done.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        // Tear down detached terminal supervisors before the home (and its
        // sockets) is removed, so they don't outlive the test.
        kill_supervisors_in(&self._home.path().join("sock"));
    }
}

impl TestServer {
    /// Boot a server on a random port with isolated state and wait for it to
    /// answer `/api/health`. The caller must be `#[serial]`: setup writes
    /// process-global env.
    pub async fn start() -> Self {
        Self::start_inner(GithubFixture::Production, true).await
    }

    /// Boot the REST server and database without initializing the fixture
    /// directory as a Git repository. API journeys that never provision a
    /// session should use this cheaper boundary.
    pub async fn start_api_only() -> Self {
        Self::start_inner(GithubFixture::Production, false).await
    }

    /// Like [`start`](Self::start) but installs a fake GitHub trigger gateway so
    /// the webhook suite can drive the permission check and reply in-process.
    pub async fn start_with_github(
        gh: std::sync::Arc<dyn loom::github_trigger::GithubApi>,
    ) -> Self {
        Self::start_inner(GithubFixture::Gateway(gh), true).await
    }

    /// Boot with a configured App client pointed at Loom's mock GitHub REST
    /// service. Used by journeys that exercise App-owned server operations.
    pub async fn start_with_app() -> Self {
        Self::start_inner(GithubFixture::ConfiguredApp(None), true).await
    }

    pub async fn start_with_pull_request_app(pull: serde_json::Value) -> Self {
        Self::start_inner(GithubFixture::ConfiguredApp(Some(pull)), false).await
    }

    async fn start_inner(github: GithubFixture, initialize_repo: bool) -> Self {
        // Armed before any I/O, so a hang during setup is caught too.
        let watchdog = Watchdog::start();
        // Isolate weaver state in a temp home (its own db) for the lifetime of
        // the test; that home also scopes the `tapestry` socket dir. Point loom
        // at the sibling supervisor binary.
        let home = tempfile::tempdir().unwrap();
        std::env::set_var("WEAVER_HOME", home.path());
        seed_migrated_db();
        std::env::set_var("WEAVER_TAPESTRY_BIN", tapestry_bin());
        // Never let the outer loom session's scoped bearer leak into this
        // isolated server or CLI subprocesses spawned by a test.
        std::env::remove_var("LOOM_TOKEN");
        // Tests exercise the local ProcessRunner: their worktrees live in
        // temp dirs the ContainerRunner would refuse (any cwd outside
        // /home/app), and a docker-runner deployment exports LOOM_RUNNER
        // ambiently — without this scrub, every supervisor-spawning test
        // fails there with "work directory ... is outside /home/app".
        std::env::remove_var("LOOM_RUNNER");
        // The suite's requests ride loopback trust, which needs a seeded owner to
        // resolve to.
        std::env::set_var("LOOM_OWNER_GITHUB", "rjpower");

        // The suites drive the catalogue directly and must not probe the host's
        // real harnesses (which would also consult the developer's credentials).
        std::env::set_var("LOOM_CATALOG_DISABLED", "1");
        let repo = tempfile::tempdir().unwrap();
        if initialize_repo {
            init_repo(repo.path());
        }

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let pool = db::connect(&db::default_db_path()).await.unwrap();
        let trigger = match github {
            GithubFixture::Gateway(gh) => {
                let app = loom::github_app::tests::configured_test_app(pool.clone()).await;
                loom::github_trigger::GithubTrigger::with_gateway_and_app(
                    gh,
                    std::sync::Arc::new(app),
                )
            }
            GithubFixture::ConfiguredApp(pull) => {
                let app =
                    loom::github_app::tests::configured_review_test_app(pool.clone(), pull).await;
                loom::github_trigger::GithubTrigger::with_app(std::sync::Arc::new(app))
            }
            GithubFixture::Production => {
                loom::github_trigger::GithubTrigger::production(pool.clone())
            }
        };
        let state = AppState {
            ctx: Ctx {
                db: pool,
                bus: EventBus::new(),
                addr: addr.to_string(),
            },
            ide: std::sync::Arc::new(loom::ide::IdeManager::new(loom::ide::ide_home())),
            trigger,
            acp: loom::acp::AcpRegistry::new(),
            launch_gate: loom::launch_gate::RepoLaunchGate::default(),
            live_launches: Default::default(),
        };
        // The watch master switch ships on by default, but these tests
        // drive the engine directly and must not race the background loop that
        // `server::serve` spawns. Pin it off so the daemon's own engine idles.
        core_config::apply(
            &state.db,
            &[("watch.enabled".to_string(), Some("false".to_string()))],
        )
        .await
        .unwrap();
        // The suites launch cheap no-op sessions with `"agent": "shell"`. Seed it
        // as a command-less custom agent: it execs a bare login shell and is
        // hookless (so it comes up `running` immediately, never stuck `launching`).
        seed_shell_agent(&state.db).await;
        // Keep a handle to the editor manager and a full state clone before
        // `state` moves into serve, so a test can register a stub upstream on the
        // same IDE manager and drive the same ACP registry.
        let ide = state.ide.clone();
        let state_clone = state.clone();
        tokio::spawn(server::serve(state, listener));

        std::env::set_var("WEAVER_API", format!("http://{addr}"));
        // The developer or CI process may itself be running inside a loom
        // session and therefore carry a scoped `LOOM_TOKEN`.  That credential
        // belongs to a different database and, correctly, an explicit invalid
        // bearer may not fall through to loopback trust.  This fixture is
        // specifically exercising trusted-loopback requests, so construct an
        // unauthenticated client deliberately instead of inheriting ambient
        // credentials through `client::default()`.
        let client = Client::new(format!("http://{addr}"));
        // A server that panics on startup fails here with a clear error
        // message.
        let mut ready = false;
        for _ in 0..60 {
            if client.get("/api/health").await.is_ok() {
                ready = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(
            ready,
            "the test server never answered /api/health on {addr} — it panicked while \
             starting. Its panic was printed above, from a task named `tokio-rt-worker`."
        );

        Self {
            client,
            addr,
            ide,
            state: state_clone,
            _watchdog: watchdog,
            repo,
            _home: home,
        }
    }

    /// Path to the throwaway repo used as `cwd` when creating sessions.
    ///
    /// This is only a Git repository when the server came from [`Self::start`]
    /// or [`Self::start_with_github`].
    pub fn repo_path(&self) -> &Path {
        self.repo.path()
    }

    /// `repo_path()` as the lossy string the API expects in `cwd`.
    pub fn cwd(&self) -> String {
        self.repo.path().to_string_lossy().into_owned()
    }
}

/// Backdate a session far enough that a `launching` row reads as a launch
/// whose provisioning task died (the monitor's launching grace is 15 minutes).
pub async fn age_past_launching_grace(db: &loom::db::Db, id: &str) {
    let backdated = (chrono::Utc::now() - chrono::Duration::minutes(16))
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string();
    let updated = sqlx::query("UPDATE sessions SET created_at = ? WHERE id = ?")
        .bind(&backdated)
        .bind(id)
        .execute(db)
        .await
        .expect("backdating the session's creation time")
        .rows_affected();
    assert_eq!(
        updated, 1,
        "no session {id} to age past the launching grace"
    );
}

/// A launch returns while the session is still `launching` — provisioning
/// finishes in a background server task. Poll until that task settles the
/// row (running, or failed) and return the session view.
pub async fn wait_until_settled(ts: &TestServer, id: &str) -> serde_json::Value {
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    loop {
        let ws = ts
            .client
            .post("/api/sessions/get", serde_json::json!({ "session": id }))
            .await
            .expect("session get");
        let status = ws["status"].as_str().unwrap_or_default();
        if status != "launching" {
            return ws;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "a launch is stuck in provisioning"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// A launch returns while the session is still `launching` — provisioning
/// finishes in a background server task. Poll until the agent is live so a
/// test can assert on the running session; a session that fails instead
/// surfaces here with its status, not as a mystery later in the test.
pub async fn wait_until_running(ts: &TestServer, id: &str) -> serde_json::Value {
    let ws = wait_until_settled(ts, id).await;
    assert_eq!(
        ws["status"], "running",
        "a launch never came up: {}",
        ws["status"]
    );
    ws
}

/// Restores `$HOME` on drop, so a test that points it at a temp dir (to exercise
/// transcript capture / the conversation view, which read `~/.claude`) can't leak
/// that into siblings. The suite is `#[serial]`, so the swap is safe.
pub struct HomeGuard(Option<std::ffi::OsString>);
impl HomeGuard {
    pub fn set(path: &Path) -> Self {
        let prev = std::env::var_os("HOME");
        std::env::set_var("HOME", path);
        HomeGuard(prev)
    }
}
impl Drop for HomeGuard {
    fn drop(&mut self) {
        match &self.0 {
            Some(v) => std::env::set_var("HOME", v),
            None => std::env::remove_var("HOME"),
        }
    }
}

/// Plant a minimal two-turn Claude transcript where the agent would have written
/// it for `work_dir` (`$HOME/.claude/projects/<munged-cwd>/session.jsonl`), so a
/// test can exercise capture / the conversation view without a real agent run.
pub fn plant_claude_transcript(home: &Path, work_dir: &str, user: &str, assistant: &str) {
    let proj = home.join(".claude").join("projects").join(
        weaver_core::transcript::claude_project_dir_name(Path::new(work_dir)),
    );
    std::fs::create_dir_all(&proj).unwrap();
    let transcript = [
        serde_json::json!({"type": "user", "sessionId": "abc",
            "timestamp": "2026-06-17T10:00:00.000Z",
            "message": {"role": "user", "content": user}}),
        serde_json::json!({"type": "assistant", "sessionId": "abc",
            "timestamp": "2026-06-17T10:00:01.000Z",
            "message": {"role": "assistant", "model": "claude-opus-4-8",
                        "content": [{"type": "text", "text": assistant}]}}),
    ]
    .iter()
    .map(ToString::to_string)
    .collect::<Vec<_>>()
    .join("\n");
    std::fs::write(proj.join("session.jsonl"), transcript).unwrap();
}

/// One tag off a `SessionView` (or `BranchView`) JSON `branch.tags` array by
/// key, or `None` when the branch carries no tag for that key. The status axes
/// — the agent's `attention` and a watch's `triage` — are tags, so this is
/// how a test reads a level/note/author from the JSON response.
pub fn branch_tag<'a>(view: &'a serde_json::Value, key: &str) -> Option<&'a serde_json::Value> {
    view.get("branch")
        .and_then(|b| b.get("tags"))
        .and_then(|t| t.as_array())
        .and_then(|tags| {
            tags.iter()
                .find(|t| t.get("key").and_then(|k| k.as_str()) == Some(key))
        })
}

/// The value of a `branch.tags` tag by key, or `""` when absent — the resolved
/// level for the loud keys (absence is the calm `ok` state, so an unmarked axis
/// reads as empty).
pub fn branch_tag_value<'a>(view: &'a serde_json::Value, key: &str) -> &'a str {
    branch_tag(view, key)
        .and_then(|t| t.get("value"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
}

/// The note of a `branch.tags` tag by key, or `""` when absent.
pub fn branch_tag_note<'a>(view: &'a serde_json::Value, key: &str) -> &'a str {
    branch_tag(view, key)
        .and_then(|t| t.get("note"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
}

// ---------------------------------------------------------------------------
// Terminal WebSocket helpers (used by `terminal.rs`)
// ---------------------------------------------------------------------------

pub type TermWs =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// Connect a terminal WebSocket to a session. No `Origin` header is sent, so the
/// server's same-origin check takes the missing-Origin (non-browser) path.
pub async fn connect_terminal(addr: &SocketAddr, id: &str) -> TermWs {
    let url = format!("ws://{addr}/api/sessions/terminal?session={id}");
    let (ws, _resp) = tokio_tungstenite::connect_async(url)
        .await
        .expect("terminal websocket should connect");
    ws
}

/// A `0x00`-prefixed keystroke frame.
pub fn input_frame(s: &str) -> Vec<u8> {
    let mut v = vec![0x00u8];
    v.extend_from_slice(s.as_bytes());
    v
}

/// A `0x01 <cols_be> <rows_be>` resize frame.
pub fn resize_frame(cols: u16, rows: u16) -> Vec<u8> {
    let mut v = vec![0x01u8];
    v.extend_from_slice(&cols.to_be_bytes());
    v.extend_from_slice(&rows.to_be_bytes());
    v
}

/// Send a keystroke frame down a terminal WebSocket.
pub async fn send_input(ws: &mut TermWs, s: &str) {
    ws.send(Message::Binary(input_frame(s).into()))
        .await
        .unwrap();
}

/// Accumulate ALL binary output frames into one buffer (the marker may span
/// frames and is interleaved with ANSI escapes) until `marker` appears or the
/// timeout elapses. Returns the decoded buffer either way.
pub async fn drain_until(ws: &mut TermWs, marker: &str, timeout: Duration) -> String {
    use futures_util::StreamExt;
    let mut buf: Vec<u8> = Vec::new();
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        match tokio::time::timeout(remaining, ws.next()).await {
            Ok(Some(Ok(Message::Binary(b)))) => {
                buf.extend_from_slice(&b);
                if String::from_utf8_lossy(&buf).contains(marker) {
                    break;
                }
            }
            Ok(Some(Ok(_))) => {}                 // text/ping/pong/close
            Ok(Some(Err(_))) | Ok(None) => break, // stream error / end
            Err(_) => break,                      // timeout
        }
    }
    String::from_utf8_lossy(&buf).to_string()
}

/// The command that runs the scripted fake ACP agent
/// (`tests/fixtures/fake-acp-agent.mjs`) over stdio.
pub fn fake_acp_agent_cmd() -> String {
    format!(
        "node {}/tests/fixtures/fake-acp-agent.mjs",
        env!("CARGO_MANIFEST_DIR")
    )
}
