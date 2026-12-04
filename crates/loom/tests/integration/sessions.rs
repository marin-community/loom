//! Session lifecycle over the HTTP API: create → list → recent-repos → delete,
//! plus adoption of an externally-killed session and the no-goal create path.

use std::os::unix::fs::PermissionsExt;
use std::process::Command;
use std::time::Duration;

use serde_json::json;
use serial_test::serial;
use weaver_api::operations::auth::users;

use loom::backend;

use crate::fixtures::{sh, TestServer};

struct EnvVarGuard {
    name: &'static str,
    value: Option<std::ffi::OsString>,
}

impl EnvVarGuard {
    fn set(name: &'static str, new_value: &str) -> Self {
        let value = std::env::var_os(name);
        std::env::set_var(name, new_value);
        Self { name, value }
    }
}

impl Drop for EnvVarGuard {
    fn drop(&mut self) {
        match &self.value {
            Some(value) => std::env::set_var(self.name, value),
            None => std::env::remove_var(self.name),
        }
    }
}

/// Creating a session provisions a worktree + terminal session and records the repo;
/// deleting it tears the terminal session down and releases the repo's active count.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn create_lists_and_tears_down() {
    let ts = TestServer::start().await;
    let client = &ts.client;

    let ws = client
        .post(
            "/api/sessions/launch",
            json!({
                "goal": "integration test goal",
                "cwd": ts.cwd(),
                "agent": "shell",
            }),
        )
        .await
        .unwrap();
    let id = ws["id"].as_str().unwrap().to_string();
    let session = ws["term_session"].as_str().unwrap().to_string();
    let work_dir = ws["work_dir"].as_str().unwrap().to_string();
    let repo_root = ws["branch"]["repo_root"].as_str().unwrap().to_string();
    crate::fixtures::wait_until_running(&ts, &id).await;

    assert!(
        std::path::Path::new(&work_dir).join(".git").exists(),
        "worktree was not created"
    );
    assert!(
        work_dir.ends_with("/.worktrees/integration-test-goal"),
        "worktree should live inside the repo at .worktrees/<slug>, got {work_dir}"
    );
    assert_eq!(ws["branch"]["branch"], "weaver/integration-test-goal");
    assert_eq!(
        ws["branch"]["title"], "integration test goal",
        "title derived from goal"
    );
    assert!(
        ws["tracking_issue"].is_null(),
        "ordinary launch uses its default channel, got {ws}"
    );
    let channel = client
        .post("/api/channels/get", json!({ "channel": id }))
        .await
        .unwrap();
    assert_eq!(channel["session_id"], id);
    let messages = client
        .post(
            "/api/channels/messages/list",
            json!({ "channel": id, "kinds": [] }),
        )
        .await
        .unwrap();
    assert_eq!(messages[0]["kind"], "goal");
    assert_eq!(messages[0]["body"], "integration test goal");
    assert!(
        backend::has_session(&session).await,
        "terminal session missing"
    );

    let list = client.post("/api/sessions/list", json!({})).await.unwrap();
    assert_eq!(list.as_array().unwrap().len(), 1);

    let recent = client.post("/api/repos/recent", json!({})).await.unwrap();
    let recent = recent.as_array().unwrap();
    assert_eq!(
        recent.len(),
        1,
        "repo should be recorded after first session"
    );
    assert_eq!(recent[0]["repo_root"], repo_root);
    assert_eq!(recent[0]["active_branches"], 1);

    // Deleting the session tears down the terminal session and the DB row.
    client
        .post("/api/sessions/delete", json!({ "session": id }))
        .await
        .unwrap();
    assert!(
        !backend::has_session(&session).await,
        "terminal session was not killed"
    );
    let list = client.post("/api/sessions/list", json!({})).await.unwrap();
    assert_eq!(list.as_array().unwrap().len(), 0);

    // The repo outlives its sessions, now with no active branches.
    let recent = client.post("/api/repos/recent", json!({})).await.unwrap();
    let recent = recent.as_array().unwrap();
    assert_eq!(recent.len(), 1, "recent repo should outlive its sessions");
    assert_eq!(recent[0]["repo_root"], repo_root);
    assert_eq!(recent[0]["active_branches"], 0);
}

/// Explicit names are hints for readable branches and worktrees, not globally
/// reserved identities. Reusing one gets the same suffixing as a derived name.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn duplicate_explicit_name_gets_unique_suffix() {
    let ts = TestServer::start().await;

    let first = ts
        .client
        .post(
            "/api/sessions/launch",
            json!({
                "goal": "first rollout",
                "cwd": ts.cwd(),
                "agent": "shell",
                "name": "iris-rollout",
            }),
        )
        .await
        .unwrap();
    let second = ts
        .client
        .post(
            "/api/sessions/launch",
            json!({
                "goal": "second rollout",
                "cwd": ts.cwd(),
                "agent": "shell",
                "name": "iris-rollout",
            }),
        )
        .await
        .unwrap();

    assert_eq!(first["branch"]["branch"], "weaver/iris-rollout");
    assert_eq!(second["branch"]["branch"], "weaver/iris-rollout-2");
    assert!(second["work_dir"]
        .as_str()
        .unwrap()
        .ends_with("/.worktrees/iris-rollout-2"));

    for session in [&first, &second] {
        ts.client
            .post(
                "/api/sessions/delete",
                json!({ "session": session["id"].as_str().unwrap() }),
            )
            .await
            .unwrap();
    }
}

/// New-session provisioning waits at the repository boundary before it fetches,
/// selects a branch, or creates a worktree. Holding the same gate here gives the
/// route a deterministic concurrency test without racing real git subprocesses.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_creation_waits_for_the_repository_launch_gate() {
    let ts = TestServer::start().await;
    let repo = ts.repo_path().canonicalize().unwrap();
    let permit = ts.state.launch_gate.acquire(&repo).await;
    let client = weaver_api::Client::new(format!("http://{}", ts.addr));
    let cwd = ts.cwd();

    let launch = tokio::spawn(async move {
        client
            .post(
                "/api/sessions/launch",
                json!({
                    "goal": "wait for repository",
                    "cwd": cwd,
                    "agent": "shell",
                }),
            )
            .await
    });
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert!(
        !launch.is_finished(),
        "launch should wait while the repository permit is held"
    );
    assert!(
        !ts.repo_path().join(".worktrees").exists(),
        "git provisioning must not begin before the permit is acquired"
    );

    drop(permit);
    let session = tokio::time::timeout(std::time::Duration::from_secs(5), launch)
        .await
        .expect("launch should resume when the repository is ready")
        .unwrap()
        .unwrap();
    let id = session["id"].as_str().unwrap();
    ts.client
        .post("/api/sessions/delete", json!({ "session": id }))
        .await
        .unwrap();
}

/// An interactive launch returns as soon as the session row exists; the
/// clone/fetch, worktree build, and agent startup finish in the background.
/// The response may catch either side of that race, so the contract under
/// test is that the row settles `running` — the request never waits for it.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interactive_launch_returns_before_provisioning_completes() {
    let ts = TestServer::start().await;
    let ws = ts
        .client
        .post(
            "/api/sessions/launch",
            json!({ "goal": "deferred launch", "cwd": ts.cwd(), "agent": "shell" }),
        )
        .await
        .unwrap();
    let status = ws["status"].as_str().unwrap();
    // The response is built from the rows the request just created, so it
    // always reports `launching` — the request never waits for provisioning.
    assert_eq!(status, "launching");
    let id = ws["id"].as_str().unwrap().to_string();
    let settled = crate::fixtures::wait_until_settled(&ts, &id).await;
    assert_eq!(settled["status"], "running");
    assert!(
        backend::has_session(ws["term_session"].as_str().unwrap()).await,
        "the agent supervisor came up with the row"
    );

    ts.client
        .post("/api/sessions/delete", json!({ "session": id }))
        .await
        .unwrap();
}

/// A read-only launch preview must not queue behind the resolver permit: a
/// deferred launch holds it from validation through agent startup, and the
/// "launch another" flow re-resolves the default profile the moment the
/// create returns. If the preview waited for the permit, the launch form's
/// settings would stay blank until the other session's agent is live — the
/// exact regression this pins.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn launch_preview_resolves_while_provisioning_holds_the_resolver_permit() {
    let ts = TestServer::start().await;
    // Stand in for the deferred-launch task's hold: the global resolver
    // permit is held from validate_launch until the agent has started.
    let resolver = ts.state.launch_gate.acquire_resolver().await;
    let preview = ts.client.post(
        "/api/sessions/launches/resolve",
        json!({ "selection": { "profile": "default", "overrides": {} } }),
    );
    let resolved = tokio::time::timeout(Duration::from_secs(2), preview)
        .await
        .expect("a read-only preview resolves without the resolver permit")
        .unwrap();
    drop(resolver);
    assert_eq!(resolved["selection"]["profile"], "default");
    assert!(
        !resolved["agent"].as_str().unwrap_or("").is_empty(),
        "the preview carries the default profile's agent"
    );
    assert!(resolved["valid"].as_bool().unwrap());
}

/// A provisioning failure after the row exists — a base revision that resolves
/// nowhere — settles the session as a recoverable error with a blocked
/// handoff note, while the launch request itself still succeeded.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deferred_provisioning_failure_lands_on_the_session_row() {
    let ts = TestServer::start().await;
    let ws = ts
        .client
        .post(
            "/api/sessions/launch",
            json!({
                "goal": "bad base",
                "cwd": ts.cwd(),
                "agent": "shell",
                "base": "no-such-revision-anywhere"
            }),
        )
        .await
        .unwrap();
    let id = ws["id"].as_str().unwrap().to_string();
    let mut settled = crate::fixtures::wait_until_settled(&ts, &id).await;
    assert_eq!(settled["status"], "error");
    // The status flip and the blocked-handoff note are two separate writes;
    // under load the note can trail the settle by a moment, so poll for it.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let note = crate::fixtures::branch_tag_note(&settled, "attention");
        if note.starts_with("Launch failed:") {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the failure note should name the provisioning error: {note}"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
        settled = ts
            .client
            .post("/api/sessions/get", json!({ "session": id }))
            .await
            .unwrap();
    }
    assert!(
        !std::path::Path::new(ws["work_dir"].as_str().unwrap()).exists(),
        "a failed fork point leaves no worktree behind"
    );

    ts.client
        .post("/api/sessions/delete", json!({ "session": id }))
        .await
        .unwrap();
}

/// A second launch is admitted while the first is still provisioning: the
/// New Session surface is free the moment the row exists. Both launches share
/// this repo's launch gate (the first task holds it through agent start), so
/// the second request may queue briefly behind it — what must not happen is
/// waiting for the first session to be fully live before the form answers.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_second_launch_starts_while_the_first_provisions() {
    let ts = TestServer::start().await;
    let first = ts
        .client
        .post(
            "/api/sessions/launch",
            json!({ "goal": "first deferred", "cwd": ts.cwd(), "agent": "shell" }),
        )
        .await
        .unwrap();
    let first_id = first["id"].as_str().unwrap().to_string();
    // No wait: the second request must be admitted immediately.
    let second = ts
        .client
        .post(
            "/api/sessions/launch",
            json!({ "goal": "second deferred", "cwd": ts.cwd(), "agent": "shell" }),
        )
        .await
        .unwrap();
    let second_id = second["id"].as_str().unwrap().to_string();
    assert_ne!(first_id, second_id);
    crate::fixtures::wait_until_running(&ts, &first_id).await;
    crate::fixtures::wait_until_running(&ts, &second_id).await;

    for id in [&first_id, &second_id] {
        ts.client
            .post("/api/sessions/delete", json!({ "session": id }))
            .await
            .unwrap();
    }
}

/// Suspending while the launch is still provisioning wins: whatever the
/// interleaving, the row settles suspended and no runtime is left behind —
/// either the suspend tears down a live agent, or provisioning abandons (or
/// stops the agent it just started) once it notices the row moved.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn suspending_mid_launch_leaves_no_live_runtime() {
    let ts = TestServer::start().await;
    let ws = ts
        .client
        .post(
            "/api/sessions/launch",
            json!({ "goal": "suspend during provisioning", "cwd": ts.cwd(), "agent": "shell" }),
        )
        .await
        .unwrap();
    let id = ws["id"].as_str().unwrap().to_string();
    let term = ws["term_session"].as_str().unwrap().to_string();

    ts.client
        .post("/api/sessions/suspend", json!({ "session": id }))
        .await
        .unwrap();

    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    loop {
        let view = ts
            .client
            .post("/api/sessions/get", json!({ "session": id }))
            .await
            .unwrap();
        let settled = view["status"] == "suspended" && !backend::has_session(&term).await;
        if settled {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "suspend mid-launch never settled: {} (runtime {})",
            view["status"],
            backend::has_session(&term).await
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Removing the row mid-launch settles the same way: no agent is left running
/// against a row that no longer exists.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn removing_mid_launch_leaves_no_live_runtime() {
    let ts = TestServer::start().await;
    let ws = ts
        .client
        .post(
            "/api/sessions/launch",
            json!({ "goal": "remove during provisioning", "cwd": ts.cwd(), "agent": "shell" }),
        )
        .await
        .unwrap();
    let id = ws["id"].as_str().unwrap().to_string();
    let term = ws["term_session"].as_str().unwrap().to_string();

    ts.client
        .post("/api/sessions/delete", json!({ "session": id }))
        .await
        .unwrap();

    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    while backend::has_session(&term).await {
        assert!(
            std::time::Instant::now() < deadline,
            "the removed launch's runtime is still alive"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Whatever the interleaving, deleting a launching session leaves no durable
/// disk state behind: if provisioning had not created the worktree yet it
/// abandons before doing so, and if it had, its abandon cleanup removes the
/// worktree — and the git branch it forked — that no row references anymore.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn removing_mid_launch_leaves_no_worktree_behind() {
    let ts = TestServer::start().await;
    let ws = ts
        .client
        .post(
            "/api/sessions/launch",
            json!({ "goal": "remove before the worktree settles", "cwd": ts.cwd(), "agent": "shell" }),
        )
        .await
        .unwrap();
    let id = ws["id"].as_str().unwrap().to_string();
    let work_dir = ws["work_dir"].as_str().unwrap().to_string();
    let branch_name = ws["branch"]["branch"].as_str().unwrap().to_string();

    ts.client
        .post("/api/sessions/delete", json!({ "session": id }))
        .await
        .unwrap();

    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    loop {
        let gone = !std::path::Path::new(&work_dir).exists()
            && !weaver_core::git::branch_exists(ts.repo_path(), &branch_name).await;
        if gone {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the removed launch's worktree or branch is still on disk: {work_dir} / {branch_name}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// A real agent launch against a GitHub repository needs either the launching
/// user's Account PAT or allowlisted App access. Without either, reject before
/// provisioning anything.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_agent_without_github_access_is_rejected_before_provisioning() {
    let ts = TestServer::start().await;
    let client = &ts.client;
    let repo_root = ts.repo_path().canonicalize().unwrap();
    loom::repo::register(
        &ts.state.db,
        "marin-community/marin",
        "https://github.com/marin-community/marin.git",
        &repo_root.to_string_lossy(),
    )
    .await
    .unwrap();

    let err = client
        .post(
            "/api/sessions/launch",
            json!({
                "goal": "needs credentials",
                "cwd": ts.cwd(),
                "agent": "codex",
            }),
        )
        .await
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("server returned 428") && err.contains("No GitHub credential configured"),
        "unexpected error: {err}"
    );

    let list = client.post("/api/sessions/list", json!({})).await.unwrap();
    assert!(
        list.as_array().unwrap().is_empty(),
        "rejected launch should not create a session row: {list}"
    );
    assert!(
        !ts.repo_path().join(".worktrees").exists(),
        "rejected launch should not create a worktree directory"
    );
}

/// A user's Account token is Loom's sole direct-token source. It permits an
/// interactive GitHub launch without App access and reaches the stock client
/// adapters together with the explicit `direct` mode stamp.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interactive_session_uses_the_launching_users_account_token() {
    let ts = TestServer::start().await;
    let repo_root = ts.repo_path().canonicalize().unwrap();
    loom::repo::register(
        &ts.state.db,
        "marin-community/marin",
        "https://github.com/marin-community/marin.git",
        &repo_root.to_string_lossy(),
    )
    .await
    .unwrap();
    loom::user_token::set(&ts.state.db, "rjpower", "github_pat_test_user")
        .await
        .unwrap();

    let capture = ts.repo_path().join("credential-capture.txt");
    let wrapper = ts.repo_path().join("capture-acp.sh");
    // Three adapter spawns run this wrapper — the disposable provisioning
    // handshake, the real session, and the post-launch title-generation
    // helper — and the first and third carry no session credentials on
    // purpose. Append every write, then wait for the real session's own
    // line pair: it is the only spawn whose env carries the launching
    // user's PAT.
    std::fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\nprintf '%s\\n%s\\n' \"$LOOM_GITHUB_AUTH_MODE\" \"$GH_TOKEN\" >> '{}'\nexec {}\n",
            capture.display(),
            crate::fixtures::fake_acp_agent_cmd(),
        ),
    )
    .unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
    let _adapter = EnvVarGuard::set("WEAVER_CODEX_ACP_CMD", &wrapper.to_string_lossy());

    let session = ts
        .client
        .post(
            "/api/sessions/launch",
            json!({
                "goal": "use my GitHub identity",
                "cwd": ts.cwd(),
                "agent": "codex",
            }),
        )
        .await
        .unwrap();
    crate::fixtures::wait_until_running(&ts, session["id"].as_str().unwrap()).await;
    let expected = "direct\ngithub_pat_test_user\n";
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let captured = std::fs::read_to_string(&capture).unwrap_or_default();
        if captured.contains(expected) {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the real adapter never captured the launching user's credential"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    ts.client
        .post(
            "/api/sessions/delete",
            json!({ "session": session["id"].as_str().unwrap() }),
        )
        .await
        .unwrap();
}

/// An interactive profile can use the configured GitHub App as its default
/// credential while stamping only the current repository — never the profile's
/// other entries.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interactive_profile_brokers_its_current_github_repository() {
    let _adapter = EnvVarGuard::set(
        "WEAVER_CODEX_ACP_CMD",
        &crate::fixtures::fake_acp_agent_cmd(),
    );
    let ts = TestServer::start().await;
    let repo_root = ts.repo_path().canonicalize().unwrap();
    loom::repo::register(
        &ts.state.db,
        "marin-community/marin",
        "https://github.com/marin-community/marin.git",
        &repo_root.to_string_lossy(),
    )
    .await
    .unwrap();
    let mut profile = loom::profile::get(&ts.state.db, loom::profile::DEFAULT_PROFILE)
        .await
        .unwrap()
        .unwrap()
        .as_input()
        .unwrap();
    profile.github_repositories = vec![
        "Open-Athena/marinmirror".to_string(),
        "marin-community/marin".to_string(),
    ];
    loom::profile::upsert(&ts.state.db, &profile).await.unwrap();
    weaver_core::config::apply(
        &ts.state.db,
        &[
            (
                loom::github_app::APP_ID_KEY.to_string(),
                Some("123456".to_string()),
            ),
            (
                loom::github_app::APP_PRIVATE_KEY_KEY.to_string(),
                Some("configured-for-preflight".to_string()),
            ),
        ],
    )
    .await
    .unwrap();

    let session = ts
        .client
        .post(
            "/api/sessions/launch",
            json!({
                "goal": "use brokered credentials",
                "cwd": ts.cwd(),
                "agent": "codex",
            }),
        )
        .await
        .unwrap();
    let id = session["id"].as_str().unwrap();
    let repositories: String =
        sqlx::query_scalar("SELECT policy_github_repositories FROM sessions WHERE id = ?")
            .bind(id)
            .fetch_one(&ts.state.db)
            .await
            .unwrap();
    assert_eq!(repositories, r#"["marin-community/marin"]"#);
    ts.client
        .post("/api/sessions/delete", json!({ "session": id }))
        .await
        .unwrap();
}

/// A session's own repository is its baseline App scope. The profile allowlist
/// governs expansion *beyond* the current repository, so an empty one still
/// lets the session push the branch it was created on.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interactive_session_brokers_its_own_repository_without_an_allowlist() {
    let _adapter = EnvVarGuard::set(
        "WEAVER_CODEX_ACP_CMD",
        &crate::fixtures::fake_acp_agent_cmd(),
    );
    let ts = TestServer::start().await;
    let repo_root = ts.repo_path().canonicalize().unwrap();
    loom::repo::register(
        &ts.state.db,
        "marin-community/marin",
        "https://github.com/marin-community/marin.git",
        &repo_root.to_string_lossy(),
    )
    .await
    .unwrap();
    // The stock profile allowlists nothing at all.
    assert!(
        loom::profile::get(&ts.state.db, loom::profile::DEFAULT_PROFILE)
            .await
            .unwrap()
            .unwrap()
            .github_repositories()
            .unwrap()
            .is_empty()
    );
    weaver_core::config::apply(
        &ts.state.db,
        &[
            (
                loom::github_app::APP_ID_KEY.to_string(),
                Some("123456".to_string()),
            ),
            (
                loom::github_app::APP_PRIVATE_KEY_KEY.to_string(),
                Some("configured-for-preflight".to_string()),
            ),
        ],
    )
    .await
    .unwrap();

    let session = ts
        .client
        .post(
            "/api/sessions/launch",
            json!({
                "goal": "push my own branch",
                "cwd": ts.cwd(),
                "agent": "codex",
            }),
        )
        .await
        .unwrap();
    let id = session["id"].as_str().unwrap();
    let repositories: String =
        sqlx::query_scalar("SELECT policy_github_repositories FROM sessions WHERE id = ?")
            .bind(id)
            .fetch_one(&ts.state.db)
            .await
            .unwrap();
    assert_eq!(repositories, r#"["marin-community/marin"]"#);
    ts.client
        .post("/api/sessions/delete", json!({ "session": id }))
        .await
        .unwrap();
}

/// With an `origin` remote present, a launch that doesn't pin `--base` forks the
/// new branch from the freshly-fetched `origin/<default branch>`, recorded as
/// the branch's base.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn launch_forks_from_fresh_origin_default() {
    let ts = TestServer::start().await;
    let client = &ts.client;
    let repo = ts.repo_path();

    // Give the throwaway repo a bare `origin` and publish `main` to it, so the
    // remote-tracking ref + origin/HEAD exist (what `default_base` resolves).
    let remote = tempfile::tempdir().unwrap();
    sh(
        remote.path(),
        "git",
        &["init", "-q", "--bare", "-b", "main"],
    );
    let remote_url = remote.path().to_string_lossy().to_string();
    sh(repo, "git", &["remote", "add", "origin", &remote_url]);
    sh(repo, "git", &["push", "-q", "origin", "main"]);
    sh(repo, "git", &["fetch", "-q", "origin"]);
    sh(repo, "git", &["remote", "set-head", "origin", "main"]);

    let ws = client
        .post(
            "/api/sessions/launch",
            json!({ "goal": "fork from fresh main", "cwd": ts.cwd(), "agent": "shell" }),
        )
        .await
        .unwrap();
    assert_eq!(
        ws["branch"]["base_branch"], "origin/main",
        "launch should fork from the fetched origin default, got {ws}"
    );

    let id = ws["id"].as_str().unwrap().to_string();
    client
        .post("/api/sessions/delete", json!({ "session": id }))
        .await
        .unwrap();
}

#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn settings_validate_agent_model_effort_against_registry() {
    let ts = TestServer::start().await;
    let client = &ts.client;

    let err = client
        .post(
            "/api/settings/patch",
            json!({ "changes": { "agent.default": "codex", "agent.model": "haiku" } }),
        )
        .await
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("unknown model 'haiku' for codex"),
        "unexpected error: {err}"
    );
}

/// The active fleet and archived history remain disjoint at the HTTP API:
/// the default (and therefore `loom session ls`) contains only actionable work,
/// while inventory callers can opt into both with `?archived=true`. Search
/// narrows the selected set over qualified Group / Task names and other fleet
/// metadata. Renames use provenance-aware compare-and-swap and become
/// user-owned labels.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn list_keeps_active_fleet_disjoint_from_archived_history_and_searches() {
    let ts = TestServer::start().await;
    let client = &ts.client;

    let alpha = client
        .post(
            "/api/sessions/launch",
            json!({ "goal": "alpha search target", "cwd": ts.cwd(), "agent": "shell", "name": "alpha" }),
        )
        .await
        .unwrap();
    let alpha_id = alpha["id"].as_str().unwrap().to_string();
    assert_eq!(alpha["branch"]["title"], "alpha search target");
    assert_eq!(alpha["branch"]["title_provenance"], "derived");

    let beta = client
        .post(
            "/api/sessions/launch",
            json!({ "goal": "beta other work", "cwd": ts.cwd(), "agent": "shell", "name": "beta" }),
        )
        .await
        .unwrap();
    let beta_id = beta["id"].as_str().unwrap().to_string();

    let ops = client
        .post(
            "/api/sessions/launch",
            json!({
                "goal": "automated ops work",
                "cwd": ts.cwd(),
                "agent": "shell",
                "name": "ops-work",
                "class": "automation"
            }),
        )
        .await
        .unwrap();
    let ops_id = ops["id"].as_str().unwrap().to_string();
    sqlx::query(
        "UPDATE sessions
         SET created_by = CASE id WHEN ? THEN 'other-user' ELSE 'ops-service' END,
             creator_kind = CASE id WHEN ? THEN 'user' ELSE 'automation' END,
             creator_subject = CASE id WHEN ? THEN 'other-user' ELSE 'ops-service' END
         WHERE id IN (?, ?)",
    )
    .bind(&beta_id)
    .bind(&beta_id)
    .bind(&beta_id)
    .bind(&beta_id)
    .bind(&ops_id)
    .execute(&ts.state.db)
    .await
    .unwrap();

    // Archive beta — it leaves the active fleet.
    client
        .post("/api/sessions/archive", json!({ "session": beta_id }))
        .await
        .unwrap();

    // Default: only the live session, archived and automation-class hidden.
    // `automation` defaults to `true` on `sessions.list` (a fleet listing means
    // "every session"), so it must be requested off explicitly here to isolate
    // the archived-visibility behaviour under test.
    let list = client
        .post("/api/sessions/list", json!({ "automation": false }))
        .await
        .unwrap();
    let ids: Vec<&str> = list
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, vec![alpha_id.as_str()], "archived hidden by default");

    // Opt in: both, beta marked archived.
    let all = client
        .post(
            "/api/sessions/list",
            json!({ "history": true, "automation": false }),
        )
        .await
        .unwrap();
    let all = all.as_array().unwrap();
    assert_eq!(all.len(), 2, "history = true includes the archived session");
    assert_eq!(
        all.iter().filter(|s| s["status"] == "archived").count(),
        1,
        "the inventory has one archived history row"
    );
    assert_eq!(
        all.iter().filter(|s| s["status"] != "archived").count(),
        list.as_array().unwrap().len(),
        "the active count is exactly the default fleet projection"
    );
    let beta_row = all.iter().find(|s| s["id"] == beta_id.as_str()).unwrap();
    assert_eq!(beta_row["status"], "archived");

    for route in ["/api/sessions/list", "/api/sessions/summary/list"] {
        let history = client
            .post(route, json!({ "archived_only": true }))
            .await
            .unwrap();
        let history = history.as_array().unwrap();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0]["id"], beta_id.as_str());
    }

    // The SPA's polling contract carries only row-level fields. Large launch
    // and goal context stays behind the per-session detail route.
    let summaries = client
        .post("/api/sessions/summary/list", json!({ "archived": true }))
        .await
        .unwrap();
    let summaries = summaries.as_array().unwrap();
    assert_eq!(summaries.len(), 2);
    let alpha_summary = summaries
        .iter()
        .find(|session| session["id"] == alpha_id.as_str())
        .unwrap();
    assert_eq!(alpha_summary["branch"]["title"], "alpha search target");
    assert!(
        alpha_summary["branch"].get("goal").is_none(),
        "fleet summaries must omit goal text"
    );
    assert!(
        alpha_summary.get("resolved_launch").is_none(),
        "fleet summaries must omit launch snapshots"
    );
    assert!(
        alpha_summary.get("mcp_policy").is_none(),
        "fleet summaries must omit MCP policy"
    );

    // Search over title / branch / goal, on the live set.
    let hit = client
        .post("/api/sessions/list", json!({ "q": "alpha" }))
        .await
        .unwrap();
    assert_eq!(
        hit.as_array().unwrap().len(),
        1,
        "alpha matches its goal/name"
    );
    let miss = client
        .post("/api/sessions/list", json!({ "q": "nope-nothing" }))
        .await
        .unwrap();
    assert!(miss.as_array().unwrap().is_empty(), "no match ⇒ empty");
    let compact_hit = client
        .post(
            "/api/sessions/summary/list",
            json!({ "q": "alpha search target" }),
        )
        .await
        .unwrap();
    assert_eq!(
        compact_hit.as_array().unwrap().len(),
        1,
        "compact search matches server-side goal text without returning it"
    );
    assert!(compact_hit[0]["branch"].get("goal").is_none());

    // Creator scope is viewer-relative and composes with active/history and
    // automation inventory. Ops means the durable automation class, while
    // other-users excludes both the caller and Ops work.
    for (creator, expected) in [
        ("mine", vec![alpha_id.as_str()]),
        ("ops", vec![ops_id.as_str()]),
        ("mine-and-ops", vec![alpha_id.as_str(), ops_id.as_str()]),
        ("other-users", vec![beta_id.as_str()]),
    ] {
        let scoped = client
            .post(
                "/api/sessions/summary/list",
                json!({ "archived": true, "creator": creator }),
            )
            .await
            .unwrap();
        let mut ids: Vec<&str> = scoped
            .as_array()
            .unwrap()
            .iter()
            .map(|session| session["id"].as_str().unwrap())
            .collect();
        ids.sort_unstable();
        let mut expected = expected;
        expected.sort_unstable();
        assert_eq!(ids, expected, "creator={creator}");
    }

    // An archived session is excluded from a default search, included when asked.
    let beta_hidden = client
        .post("/api/sessions/list", json!({ "q": "beta" }))
        .await
        .unwrap();
    assert!(
        beta_hidden.as_array().unwrap().is_empty(),
        "archived excluded from the default search"
    );
    let beta_shown = client
        .post(
            "/api/sessions/list",
            json!({ "q": "beta", "history": true }),
        )
        .await
        .unwrap();
    assert_eq!(
        beta_shown.as_array().unwrap().len(),
        1,
        "archived search opt-in finds beta"
    );

    // Renaming a session (the title PATCH the `loom session rename` CLI wraps)
    // claims the label for the user and is reflected in qualified fleet search.
    let renamed_view = client
        .post(
            "/api/sessions/update",
            json!({
                "session": alpha_id,
                "title": "renamed-zeta",
                "expected_title": "alpha search target",
                "expected_title_provenance": "derived",
            }),
        )
        .await
        .unwrap();
    assert_eq!(renamed_view["branch"]["title_provenance"], "user");
    assert_eq!(renamed_view["title_generation"]["status"], "protected");
    let renamed = client
        .post("/api/sessions/list", json!({ "q": "Inbox / renamed-zeta" }))
        .await
        .unwrap();
    assert_eq!(
        renamed.as_array().unwrap().len(),
        1,
        "qualified Group / Task search follows the canonical label"
    );
    assert_eq!(renamed[0]["placement"]["group_name"], "Inbox");

    // A second tab editing the old value cannot overwrite the user-owned title.
    let stale = reqwest::Client::new()
        .post(format!("http://{}/api/sessions/update", ts.addr))
        .json(&json!({
            "session": alpha_id,
            "title": "late-overwrite",
            "expected_title": "alpha search target",
            "expected_title_provenance": "derived",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(stale.status(), reqwest::StatusCode::CONFLICT);
    let stale: serde_json::Value = stale.json().await.unwrap();
    assert_eq!(stale["branch"]["title"], "renamed-zeta");
    assert_eq!(stale["branch"]["title_provenance"], "user");

    client
        .post("/api/sessions/delete", json!({ "session": alpha_id }))
        .await
        .unwrap();
    client
        .post("/api/sessions/delete", json!({ "session": beta_id }))
        .await
        .unwrap();
    client
        .post("/api/sessions/delete", json!({ "session": ops_id }))
        .await
        .unwrap();
}

/// A session can be created with no goal at all — just a title.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bare_session_has_no_goal() {
    let ts = TestServer::start().await;
    let client = &ts.client;

    let bare = client
        .post(
            "/api/sessions/launch",
            json!({
                "cwd": ts.cwd(),
                "title": "no goal here",
                "agent": "shell",
            }),
        )
        .await
        .unwrap();
    assert_eq!(bare["branch"]["goal"], "", "goal should be empty");
    assert_eq!(bare["branch"]["title"], "no goal here");

    let bare_id = bare["id"].as_str().unwrap().to_string();
    client
        .post("/api/sessions/delete", json!({ "session": bare_id }))
        .await
        .unwrap();
}

/// Adoption recovers a session whose terminal supervisor was killed out from under
/// loom: it recreates the terminal; adopting a live one is rejected.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn adopt_recreates_killed_session() {
    let ts = TestServer::start().await;
    let client = &ts.client;

    let ws = client
        .post(
            "/api/sessions/launch",
            json!({
                "goal": "adopt me",
                "cwd": ts.cwd(),
                "agent": "shell",
            }),
        )
        .await
        .unwrap();
    let id = ws["id"].as_str().unwrap().to_string();
    let session = ws["term_session"].as_str().unwrap().to_string();
    // The launch returns before the agent is up; only kill a live runtime.
    crate::fixtures::wait_until_running(&ts, &id).await;

    backend::kill_session(&session).await.unwrap();
    assert!(
        !backend::has_session(&session).await,
        "session should be gone after kill"
    );

    let adopted = client
        .post("/api/sessions/adopt", json!({ "session": id }))
        .await
        .unwrap();
    // A shell runtime is hookless, so adopt brings it straight back `running`
    // (the same status it launches with) rather than stranding it in `launching`
    // waiting for a promotion hook that never fires. A claude adopt stays
    // `launching` until its first hook.
    assert_eq!(
        adopted["status"], "running",
        "a hookless (shell) session adopts straight to running"
    );
    assert!(
        backend::has_session(&session).await,
        "adopt should recreate the terminal session"
    );
    assert!(
        client
            .post("/api/sessions/adopt", json!({ "session": id }))
            .await
            .is_err(),
        "adopting a live session should fail"
    );

    client
        .post("/api/sessions/delete", json!({ "session": id }))
        .await
        .unwrap();
}

/// A session records the principal that launched it (`created_by`) — attribution
/// for the shared board. The value is read from the resolving `Principal` (here
/// the loopback owner the harness authenticates as), stored on the row at create
/// time, and survives a re-list (and a get-by-id) unchanged.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_records_its_creating_principal() {
    let ts = TestServer::start().await;
    let client = &ts.client;

    // Assert against the harness's actual resolved principal, not a hardcoded
    // name, so a coincidental match can't hide a broken read.
    let me = client.post("/api/auth/me", json!({})).await.unwrap();
    let who = me["username"].as_str().unwrap().to_string();
    assert!(!who.is_empty(), "the loopback caller resolves to a user");

    let ws = client
        .post(
            "/api/sessions/launch",
            json!({ "goal": "attributed work", "cwd": ts.cwd(), "agent": "shell" }),
        )
        .await
        .unwrap();
    let id = ws["id"].as_str().unwrap().to_string();
    assert_eq!(
        ws["created_by"].as_str(),
        Some(who.as_str()),
        "the create response attributes the session to the launching principal"
    );

    // Stored, not recomputed: the attribution is still there on a plain list…
    let list = client.post("/api/sessions/list", json!({})).await.unwrap();
    let row = list
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == id.as_str())
        .expect("session in list");
    assert_eq!(row["created_by"].as_str(), Some(who.as_str()));

    // …and on a get-by-id.
    let got = client
        .post("/api/sessions/get", json!({ "session": id }))
        .await
        .unwrap();
    assert_eq!(got["created_by"].as_str(), Some(who.as_str()));

    client
        .post("/api/sessions/delete", json!({ "session": id }))
        .await
        .unwrap();
}

#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn authorization_revocation_closes_only_the_users_active_sessions() {
    let ts = TestServer::start().await;
    let username = loom::auth::primary_user(&ts.state.db)
        .await
        .unwrap()
        .unwrap();
    let cwd = ts.cwd();
    for (id, branch_name, created_by) in [
        ("owned-session", "weaver/owned", username.as_str()),
        ("unrelated-session", "weaver/unrelated", "another-user"),
    ] {
        let branch = weaver_core::branch::upsert(&ts.state.db, &cwd, branch_name, "main")
            .await
            .unwrap();
        loom::session::insert(
            &ts.state.db,
            &loom::session::NewSession {
                id: id.to_string(),
                branch_id: branch.id,
                work_dir: format!("{cwd}/missing-{id}"),
                term_session: format!("missing-{id}"),
                agent_kind: "shell".to_string(),
                model: String::new(),
                effort: String::new(),
                status: "running".to_string(),
                github_repo: None,
                parent_branch_id: None,
                managed_by: None,
                created_by: Some(created_by.to_string()),
                protocol: "terminal".to_string(),
                origin: "user".to_string(),
                class: "interactive".to_string(),
                tracking_issue_id: None,
            },
        )
        .await
        .unwrap();
    }

    loom::lifecycle::close_sessions_created_by(&ts.state, &username).await;

    let owned = loom::session::get(&ts.state.db, "owned-session")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(owned.status, "archived");
    let unrelated = loom::session::get(&ts.state.db, "unrelated-session")
        .await
        .unwrap()
        .unwrap();
    assert!(!loom::session::is_terminal(&unrelated.status));
}

#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shared_mode_latch_survives_failed_workload_teardown_and_user_removal() {
    let ts = TestServer::start().await;
    let cwd = ts.cwd();
    let (admin_token, _) = loom::auth::create_token(&ts.state.db, "rjpower", "admin-api", None)
        .await
        .unwrap();
    weaver_core::config::apply(
        &ts.state.db,
        &[(
            loom::auth::GH_ORGANIZATIONS_KEY.to_string(),
            Some("Acme:303".to_string()),
        )],
    )
    .await
    .unwrap();
    weaver_core::config::apply(
        &ts.state.db,
        &[(
            loom::auth::GH_ORGANIZATIONS_KEY.to_string(),
            Some(String::new()),
        )],
    )
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO users
         (username, github_login, github_user_id, role, authorization_kind,
          authorization_github_org_id, authorization_github_org_login,
          authorization_valid_until)
         VALUES ('derived', 'derived', 404, 'user', 'github_organization', 303, 'Acme',
                 '2000-01-01T00:00:00.000Z')",
    )
    .execute(&ts.state.db)
    .await
    .unwrap();
    let branch = weaver_core::branch::upsert(&ts.state.db, &cwd, "weaver/removed", "main")
        .await
        .unwrap();
    loom::session::insert(
        &ts.state.db,
        &loom::session::NewSession {
            id: "removed-user-session".to_string(),
            branch_id: branch.id,
            work_dir: format!("{cwd}/missing-removed"),
            term_session: "missing-removed".to_string(),
            agent_kind: "shell".to_string(),
            model: String::new(),
            effort: String::new(),
            status: "running".to_string(),
            github_repo: None,
            parent_branch_id: None,
            managed_by: None,
            created_by: Some("derived".to_string()),
            protocol: "terminal".to_string(),
            origin: "user".to_string(),
            class: "interactive".to_string(),
            tracking_issue_id: None,
        },
    )
    .await
    .unwrap();

    let admin =
        weaver_api::Client::new(format!("http://{}", ts.addr)).with_token(Some(admin_token));
    let removed = admin
        .invoke::<users::remove::Op>(&users::remove::Input {
            username: "derived".to_string(),
        })
        .await
        .unwrap();
    assert!(removed.removed);

    let session = loom::session::get(&ts.state.db, "removed-user-session")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(session.status, "archived");
    assert!(loom::auth::loopback_principal(&ts.state.db)
        .await
        .unwrap()
        .is_none());
}

/// A delegated launch records its launcher as the session's tree parent
/// (`parent_id`); a top-level launch has none. The link is stored on the session
/// row at create time, so it survives a re-list unchanged.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_records_its_launcher_as_tree_parent() {
    let ts = TestServer::start().await;
    let client = &ts.client;
    let cwd = ts.cwd();

    // A top-level (human) launch has no parent.
    let parent = client
        .post(
            "/api/sessions/launch",
            json!({ "goal": "parent work", "cwd": cwd, "agent": "shell", "name": "parent" }),
        )
        .await
        .unwrap();
    let parent_branch_id = parent["branch"]["id"].as_str().unwrap().to_string();
    let parent_session_id = parent["id"].as_str().unwrap().to_string();
    assert!(
        parent["parent_id"].is_null(),
        "a top-level launch has no tree parent"
    );

    // A delegated launch names the parent branch; its session points back at it.
    let child = client
        .post(
            "/api/sessions/launch",
            json!({
                "goal": "child work",
                "cwd": cwd,
                "agent": "shell",
                "name": "child",
                "parent_branch": parent_branch_id,
            }),
        )
        .await
        .unwrap();
    let child_id = child["id"].as_str().unwrap().to_string();
    assert_eq!(
        child["parent_id"].as_str(),
        Some(parent_branch_id.as_str()),
        "the child's tree parent is the launching branch"
    );
    assert_eq!(
        child["parent_session_id"].as_str(),
        Some(parent_session_id.as_str()),
        "the exact launching session is retained separately from branch ancestry"
    );

    // Stored, not recomputed: the link is still there on a plain list.
    let list = client.post("/api/sessions/list", json!({})).await.unwrap();
    let row = list
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == child_id.as_str())
        .expect("child session in list");
    assert_eq!(row["parent_id"].as_str(), Some(parent_branch_id.as_str()));
    assert_eq!(
        row["parent_session_id"].as_str(),
        Some(parent_session_id.as_str())
    );

    client
        .post(
            "/api/sessions/archive",
            json!({ "session": parent_session_id }),
        )
        .await
        .unwrap();
    let replacement = client
        .post(
            "/api/sessions/launch",
            json!({
                "goal": "replacement parent generation",
                "cwd": cwd,
                "agent": "shell",
                "existing_branch": parent["branch"]["branch"]
            }),
        )
        .await
        .unwrap();
    assert_eq!(replacement["branch"]["id"], parent["branch"]["id"]);
    let replacement_id = replacement["id"].as_str().unwrap().to_string();
    let second_child = client
        .post(
            "/api/sessions/launch",
            json!({
                "goal": "child of replacement generation",
                "cwd": cwd,
                "agent": "shell",
                "name": "second-child",
                "parent_branch": parent_branch_id,
            }),
        )
        .await
        .unwrap();
    let second_child_id = second_child["id"].as_str().unwrap().to_string();
    assert_eq!(second_child["parent_id"], parent["branch"]["id"]);
    assert_eq!(second_child["parent_session_id"], replacement["id"]);

    client
        .post("/api/sessions/delete", json!({ "session": replacement_id }))
        .await
        .unwrap();
    let after_parent_delete = client
        .post("/api/sessions/get", json!({ "session": second_child_id }))
        .await
        .unwrap();
    assert_eq!(
        after_parent_delete["parent_session_id"], replacement["id"],
        "exact provenance remains immutable after parent removal"
    );

    sqlx::query("UPDATE sessions SET parent_session_id = NULL WHERE id = ?")
        .bind(&second_child_id)
        .execute(&ts.state.db)
        .await
        .unwrap();
    let legacy = client
        .post("/api/sessions/get", json!({ "session": second_child_id }))
        .await
        .unwrap();
    assert!(legacy["parent_session_id"].is_null());
    assert_eq!(legacy["parent_id"], parent["branch"]["id"]);

    client
        .post("/api/sessions/delete", json!({ "session": child_id }))
        .await
        .unwrap();
    client
        .post(
            "/api/sessions/delete",
            json!({ "session": second_child_id }),
        )
        .await
        .unwrap();
}

/// `sessions.url` — the link an agent hands a human. It resolves by any
/// session key (id or branch id, the `$WEAVER_BRANCH` the agent carries), and
/// honours the operator's public origin so the URL works off-box.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_url_resolves_by_key_and_honours_the_public_base() {
    let ts = TestServer::start().await;
    let client = &ts.client;

    let ws = client
        .post(
            "/api/sessions/launch",
            json!({ "goal": "link me", "cwd": ts.cwd(), "agent": "shell" }),
        )
        .await
        .unwrap();
    let id = ws["id"].as_str().unwrap().to_string();
    let branch_id = ws["branch"]["id"].as_str().unwrap().to_string();

    // With no `auth.base_url`, the origin is derived from the request's Host —
    // for a loopback CLI that is the server it just talked to — right for a
    // single-machine loom where the browser is on that same box.
    let derived = client
        .post("/api/sessions/url", json!({ "session": id }))
        .await
        .unwrap();
    assert_eq!(
        derived["url"].as_str().unwrap(),
        format!("http://{}/s/{id}", ts.addr),
        "derived from the request origin"
    );

    // The branch id is a session key too — that is what `$WEAVER_BRANCH` holds,
    // so `loom session url` inside a session resolves to the same link.
    let by_branch = client
        .post("/api/sessions/url", json!({ "session": branch_id }))
        .await
        .unwrap();
    assert_eq!(
        by_branch["url"], derived["url"],
        "branch id and session id name the same session"
    );

    // Once the operator declares a public origin, the URL is one an off-box
    // reader (of a PR, say) can actually open. The trailing slash is absorbed.
    client
        .post(
            "/api/settings/patch",
            json!({ "changes": { "auth.base_url": "https://loom.example.com/" } }),
        )
        .await
        .unwrap();
    let public = client
        .post("/api/sessions/url", json!({ "session": id }))
        .await
        .unwrap();
    assert_eq!(
        public["url"].as_str().unwrap(),
        format!("https://loom.example.com/s/{id}"),
        "the configured public origin wins, with no doubled slash"
    );

    let out = Command::new(env!("CARGO_BIN_EXE_loom"))
        .args(["sessions", "url", "--path", "reports/a #?% café.md"])
        .env("WEAVER_API", ts.addr.to_string())
        .env("WEAVER_BRANCH", &branch_id)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let link = reqwest::Url::parse(String::from_utf8_lossy(&out.stdout).trim()).unwrap();
    assert_eq!(
        link.origin().ascii_serialization(),
        "https://loom.example.com"
    );
    assert_eq!(
        link.path(),
        format!("/s/{id}/files/reports/a%20%23%3F%25%20caf%C3%A9%2Emd")
    );
    assert_eq!(link.query(), None);
    assert_eq!(link.fragment(), None);

    // And the CLI an agent actually runs: no argument, `$WEAVER_BRANCH` as loom
    // exports it into a session. It must print the bare URL and nothing else, so
    // `$(loom session url)` drops straight into a PR body.
    let out = Command::new(env!("CARGO_BIN_EXE_loom"))
        .args(["session", "url"])
        .env("WEAVER_API", ts.addr.to_string())
        .env("WEAVER_BRANCH", &branch_id)
        .output()
        .expect("running loom session url");
    assert!(
        out.status.success(),
        "loom session url failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        format!("https://loom.example.com/s/{id}\n"),
        "the bare URL, ready to interpolate"
    );

    // Outside a session, with nothing to resolve, it says so rather than
    // printing a URL for some arbitrary session.
    let out = Command::new(env!("CARGO_BIN_EXE_loom"))
        .args(["session", "url"])
        .env("WEAVER_API", ts.addr.to_string())
        .env_remove("WEAVER_BRANCH")
        .output()
        .expect("running loom session url");
    assert!(
        !out.status.success(),
        "no session key ⇒ an error, not a guess"
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("not inside a loom session"),
        "names the cause: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    client
        .post("/api/sessions/delete", json!({ "session": id }))
        .await
        .unwrap();
}

/// A hand-launched session is stamped `origin: user` / `class: interactive`
/// and ordinary launches remain free of compatibility work items.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_records_origin_class_without_an_automatic_issue() {
    let ts = TestServer::start().await;
    let client = &ts.client;

    let ws = client
        .post(
            "/api/sessions/launch",
            json!({ "goal": "stamped provenance", "cwd": ts.cwd(), "agent": "shell" }),
        )
        .await
        .unwrap();
    let id = ws["id"].as_str().unwrap().to_string();
    assert_eq!(ws["origin"], "user", "a plain HTTP launch is origin 'user'");
    assert_eq!(ws["class"], "interactive");
    assert!(ws["tracking_issue"].is_null());

    // Stored, not recomputed: the same identity comes back on a get-by-id.
    let got = client
        .post("/api/sessions/get", json!({ "session": id }))
        .await
        .unwrap();
    assert_eq!(got["origin"], "user");
    assert_eq!(got["class"], "interactive");
    assert!(got["tracking_issue"].is_null());

    client
        .post("/api/sessions/delete", json!({ "session": id }))
        .await
        .unwrap();
}

/// An automation-class session is machinery: absent from the default fleet
/// listing, present with `?automation=true` — symmetric with `archived`.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn automation_class_hidden_from_the_default_listing() {
    let ts = TestServer::start().await;
    let client = &ts.client;

    let auto = client
        .post(
            "/api/sessions/launch",
            json!({
                "goal": "background machinery",
                "cwd": ts.cwd(),
                "agent": "shell",
                "class": "automation",
            }),
        )
        .await
        .unwrap();
    let auto_id = auto["id"].as_str().unwrap().to_string();
    assert_eq!(
        auto["class"], "automation",
        "the request's class override sticks"
    );

    // `automation` visibility is an operand, not a per-route default.
    let hidden = client
        .post("/api/sessions/list", json!({ "automation": false }))
        .await
        .unwrap();
    assert!(
        hidden
            .as_array()
            .unwrap()
            .iter()
            .all(|s| s["id"] != auto_id.as_str()),
        "automation = false hides automation-class sessions: {hidden}"
    );

    let shown = client
        .post("/api/sessions/list", json!({ "automation": true }))
        .await
        .unwrap();
    assert!(
        shown
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["id"] == auto_id.as_str()),
        "automation = true includes the automation session: {shown}"
    );

    client
        .post("/api/sessions/delete", json!({ "session": auto_id }))
        .await
        .unwrap();
}

/// A session carries a user-owned notes memo: `sessions.update` writes it,
/// `sessions.get` reads it back, and an empty string clears it.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_notes_round_trip() {
    let ts = TestServer::start().await;
    let client = &ts.client;

    let ws = client
        .post(
            "/api/sessions/launch",
            json!({
                "goal": "keep a user memo",
                "cwd": ts.cwd(),
                "agent": "shell",
            }),
        )
        .await
        .unwrap();
    let id = ws["id"].as_str().unwrap().to_string();
    assert_eq!(ws["notes"], "", "a fresh session carries no notes");

    let updated = client
        .post(
            "/api/sessions/update",
            json!({ "session": id, "notes": "check the deploy env before merging" }),
        )
        .await
        .unwrap();
    assert_eq!(updated["notes"], "check the deploy env before merging");

    let fetched = client
        .post("/api/sessions/get", json!({ "session": id }))
        .await
        .unwrap();
    assert_eq!(fetched["notes"], "check the deploy env before merging");

    // An update touching other fields leaves the memo alone — `notes` is an
    // independent operand, which the dashboard's editor relies on.
    let touched = client
        .post(
            "/api/sessions/update",
            json!({ "session": id, "description": "state message" }),
        )
        .await
        .unwrap();
    assert_eq!(touched["notes"], "check the deploy env before merging");
    assert_eq!(touched["branch"]["description"], "state message");

    let cleared = client
        .post(
            "/api/sessions/update",
            json!({ "session": id, "notes": "" }),
        )
        .await
        .unwrap();
    assert_eq!(cleared["notes"], "");

    client
        .post("/api/sessions/delete", json!({ "session": id }))
        .await
        .unwrap();
}

/// Archiving a session frees its branch slot: a fresh session can attach to the
/// same branch via `existing_branch`. The branch key then resolves to the live tenant.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn archive_frees_the_branch_for_a_new_session() {
    let ts = TestServer::start().await;
    let client = &ts.client;

    let first = client
        .post(
            "/api/sessions/launch",
            json!({ "goal": "first tenant", "cwd": ts.cwd(), "agent": "shell", "name": "slot" }),
        )
        .await
        .unwrap();
    let first_id = first["id"].as_str().unwrap().to_string();
    let branch_ref = first["branch"]["branch"].as_str().unwrap().to_string();
    crate::fixtures::wait_until_running(&ts, &first_id).await;

    client
        .post("/api/sessions/archive", json!({ "session": first_id }))
        .await
        .unwrap();

    // The archived session no longer occupies the slot: a fresh session attaches
    // to the kept branch (re-provisioning its worktree).
    let second = client
        .post(
            "/api/sessions/launch",
            json!({
                "goal": "second tenant",
                "cwd": ts.cwd(),
                "agent": "shell",
                "existing_branch": branch_ref,
            }),
        )
        .await
        .unwrap();
    let second_id = second["id"].as_str().unwrap().to_string();
    assert_eq!(second["branch"]["branch"], branch_ref.as_str());
    assert_ne!(second_id, first_id, "a new session, not a resume");

    // The branch key resolves to the live tenant, not the archived one.
    let branch_id = second["branch"]["id"].as_str().unwrap().to_string();
    let got = client
        .post("/api/sessions/get", json!({ "session": branch_id }))
        .await
        .unwrap();
    assert_eq!(got["id"], second_id.as_str());

    client
        .post("/api/sessions/delete", json!({ "session": second_id }))
        .await
        .unwrap();
}

/// The issue board hides an issue only while its branch's *current* claim-holder
/// is automation-class. Archiving releases the issue to the visible backlog;
/// historical automation tenancy must not hide work that no session owns.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn issue_hiding_follows_the_branch_current_claim_holder() {
    let ts = TestServer::start().await;
    let client = &ts.client;
    let work_item = weaver_core::issue::add(
        &ts.state.db,
        &weaver_core::issue::NewIssue {
            repo_root: ts.cwd(),
            title: "background run".to_string(),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    let auto = client
        .post(
            "/api/sessions/launch",
            json!({
                "goal": "background run",
                "cwd": ts.cwd(),
                "agent": "shell",
                "name": "relet",
                "class": "automation",
                "claim_issue": work_item.id,
            }),
        )
        .await
        .unwrap();
    let auto_id = auto["id"].as_str().unwrap().to_string();
    let branch_ref = auto["branch"]["branch"].as_str().unwrap().to_string();
    let issue = auto["tracking_issue"].as_i64().unwrap();
    crate::fixtures::wait_until_running(&ts, &auto_id).await;

    let on_board = |board: serde_json::Value| {
        board
            .as_array()
            .unwrap()
            .iter()
            .any(|i| i["id"].as_i64() == Some(issue))
    };

    let board = client.post("/api/issues/board", json!({})).await.unwrap();
    assert!(
        !on_board(board),
        "an issue claimed by a live automation session is hidden by default"
    );

    client
        .post("/api/sessions/archive", json!({ "session": auto_id }))
        .await
        .unwrap();
    let board = client.post("/api/issues/board", json!({})).await.unwrap();
    assert!(
        on_board(board),
        "an archived automation run releases its issue to the visible backlog"
    );

    // A person picks the branch back up: the freed slot is re-let interactively.
    let human = client
        .post(
            "/api/sessions/launch",
            json!({
                "goal": "picked up by hand",
                "cwd": ts.cwd(),
                "agent": "shell",
                "existing_branch": branch_ref,
            }),
        )
        .await
        .unwrap();
    let human_id = human["id"].as_str().unwrap().to_string();

    let board = client.post("/api/issues/board", json!({})).await.unwrap();
    assert!(
        on_board(board),
        "an interactive re-let surfaces the branch's issues on the default board"
    );

    client
        .post("/api/sessions/delete", json!({ "session": human_id }))
        .await
        .unwrap();
}
