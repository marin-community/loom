//! The inbound GitHub trigger end-to-end over HTTP: a signed `issue_comment`,
//! `issues`, or `pull_request_review` delivery to `POST /api/github/webhook`
//! turns `@loom work on this` into a session and replies with its URL. The
//! security boundary is exercised here — a bad/missing signature is a hard 401,
//! a replay is a no-op, and a non-trigger or unauthorized request launches
//! nothing.
//!
//! No network and no real `gh`: the clone source is a *local bare repo* and the
//! GitHub gateway (permission check + reply) is a recording fake installed into
//! the server via [`TestServer::start_with_github`].

use std::path::Path;
use std::sync::{Arc, Mutex};

use hmac::{Hmac, Mac};
use serde_json::json;
use serial_test::serial;
use sha2::Sha256;

use crate::fixtures::{sh, TestServer};

const SECRET: &str = "test-webhook-secret";
const ACTOR_ID: i64 = 4242;
const UNAUTHORIZED_ACTOR_ID: i64 = 4243;

/// Forge the `X-Hub-Signature-256` value a genuine GitHub delivery carries for
/// `(secret, body)`.
fn sign(secret: &str, body: &[u8]) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).unwrap();
    mac.update(body);
    format!("sha256={}", hex::encode(mac.finalize().into_bytes()))
}

/// A recording GitHub gateway standing in for `gh`: it captures every comment
/// posted or edited and answers `pr_head` with a value a PR-flow test can pin.
/// Posted comments get ids 1, 2, … in order, so a test can follow an edit back
/// to the post it targets.
#[derive(Default)]
struct FakeGithub {
    comments: Mutex<Vec<(String, i64, String)>>,
    /// Every `update_issue_comment` call as `(repo, comment_id, body)`.
    updates: Mutex<Vec<(String, i64, String)>>,
    /// What `pr_head` returns; a PR-flow test sets this to a branch it created in
    /// the fixture remote. `None` → a plain same-repo head named `feature`.
    pr_head: Mutex<Option<loom::github_trigger::PrHead>>,
    /// Every `react_to_comment` call as `(repo, comment_id, content)`.
    reactions: Mutex<Vec<(String, i64, String)>>,
    /// When set, `react_to_comment` fails — an installation without the
    /// reactions permission — so a test can watch the ack-comment fallback.
    fail_reactions: Mutex<bool>,
}

#[async_trait::async_trait]
impl loom::github_trigger::GithubApi for FakeGithub {
    async fn post_issue_comment(&self, repo: &str, issue: i64, body: &str) -> anyhow::Result<i64> {
        let mut comments = self.comments.lock().unwrap();
        comments.push((repo.to_string(), issue, body.to_string()));
        Ok(comments.len() as i64)
    }

    async fn update_issue_comment(
        &self,
        repo: &str,
        comment_id: i64,
        body: &str,
    ) -> anyhow::Result<bool> {
        self.updates
            .lock()
            .unwrap()
            .push((repo.to_string(), comment_id, body.to_string()));
        Ok(true)
    }

    async fn pr_head(
        &self,
        _repo: &str,
        _number: i64,
    ) -> anyhow::Result<loom::github_trigger::PrHead> {
        Ok(self
            .pr_head
            .lock()
            .unwrap()
            .clone()
            .unwrap_or(loom::github_trigger::PrHead {
                head_ref: "feature".to_string(),
                cross_repo: false,
            }))
    }

    async fn react_to_comment(
        &self,
        repo: &str,
        comment_id: i64,
        content: &str,
    ) -> anyhow::Result<()> {
        if *self.fail_reactions.lock().unwrap() {
            anyhow::bail!("Resource not accessible by integration (HTTP 403)");
        }
        self.reactions
            .lock()
            .unwrap()
            .push((repo.to_string(), comment_id, content.to_string()));
        Ok(())
    }

    async fn issue_state(
        &self,
        _repo: &str,
        _number: i64,
    ) -> anyhow::Result<loom::github_trigger::IssueState> {
        Ok(loom::github_trigger::IssueState {
            state: "open".to_string(),
            title: "fixture issue".to_string(),
            updated_at: "2026-07-18T00:00:00Z".to_string(),
        })
    }
}

/// Boot a test server with the webhook secret set and a fake GitHub gateway
/// installed, returning both so a test can drive permission/replies.
async fn boot() -> (TestServer, Arc<FakeGithub>) {
    std::env::set_var("LOOM_GITHUB_WEBHOOK_SECRET", SECRET);
    let fake = Arc::new(FakeGithub::default());
    let ts = TestServer::start_with_github(fake.clone()).await;
    sqlx::query("UPDATE users SET github_user_id = ? WHERE username = 'rjpower'")
        .bind(ACTOR_ID)
        .execute(&ts.state.db)
        .await
        .unwrap();
    (ts, fake)
}

/// Lay out a bare repo whose path tail is `acme/widgets` (so the registered slug
/// is `acme/widgets`) and return its `file://` clone URL. Mirrors the repo-store
/// suite; kept local so the two don't share a fixture.
fn make_bare_remote(root: &Path) -> String {
    let work = root.join("work");
    std::fs::create_dir_all(&work).unwrap();
    sh(&work, "git", &["init", "-q", "-b", "main"]);
    sh(&work, "git", &["config", "user.email", "t@t.test"]);
    sh(&work, "git", &["config", "user.name", "Test"]);
    std::fs::write(work.join("README.md"), "hello\n").unwrap();
    sh(&work, "git", &["add", "."]);
    sh(&work, "git", &["commit", "-q", "-m", "init"]);
    // A second branch so a PR-head-attach test has an `origin/feature` to fetch.
    sh(&work, "git", &["branch", "feature"]);

    let bare = root.join("acme").join("widgets");
    std::fs::create_dir_all(bare.parent().unwrap()).unwrap();
    sh(
        &work,
        "git",
        &[
            "clone",
            "--bare",
            "-q",
            &work.to_string_lossy(),
            &bare.to_string_lossy(),
        ],
    );
    format!("file://{}", bare.display())
}

/// Register `acme/widgets` (pointing at a local bare remote) into the managed
/// allowlist, and make new sessions launch the fast `shell` agent. Returns the
/// remotes tempdir, which must stay alive until the clone has happened.
async fn prepare_repo(ts: &TestServer) -> tempfile::TempDir {
    let remotes = tempfile::tempdir().unwrap();
    let url = make_bare_remote(remotes.path());
    ts.client
        .post("/api/repos/register", json!({ "repo": url }))
        .await
        .unwrap();
    // The webhook's ordinary interactive session has no Account PAT in this
    // fixture, so explicitly approve its repository for the App broker through
    // the selected profile, as an operator would in production.
    let profile_name = weaver_core::config::get_or(
        &ts.state.db,
        "github.profile",
        weaver_core::config::DEFAULT_GITHUB_PROFILE,
    )
    .await;
    let mut profile = loom::profile::get(&ts.state.db, &profile_name)
        .await
        .unwrap()
        .unwrap()
        .as_input()
        .unwrap();
    profile.github_repositories = vec!["acme/widgets".to_string()];
    loom::profile::upsert(&ts.state.db, &profile).await.unwrap();
    // The webhook builds a sessions::launch::Input with no agent, so it uses `agent.default`;
    // pin it to `shell` so the test doesn't try to launch a real claude.
    ts.client
        .post(
            "/api/settings/patch",
            json!({ "changes": { "agent.default": "shell" } }),
        )
        .await
        .unwrap();
    remotes
}

/// The raw JSON body of an `issue_comment.created` carrying `comment` from
/// `login` on issue `number` of `acme/widgets`.
fn trigger_body(login: &str, number: i64, comment: &str) -> Vec<u8> {
    trigger_body_with_ids(login, ACTOR_ID, number, comment, 1001)
}

/// Like [`trigger_body`], with explicit GitHub actor and comment ids.
fn trigger_body_with_ids(
    login: &str,
    actor_id: i64,
    number: i64,
    comment: &str,
    comment_id: i64,
) -> Vec<u8> {
    json!({
        "action": "created",
        "issue": {"number": number, "title": "Make it faster", "body": "perf please"},
        "comment": {"id": comment_id, "body": comment, "user": {"login": login, "id": actor_id}},
        "repository": {"full_name": "acme/widgets"},
        "sender": {"login": login, "id": actor_id}
    })
    .to_string()
    .into_bytes()
}

/// Like [`trigger_body`], but the issue carries a `pull_request` link, so the
/// handler treats it as a PR comment (attaching to the PR's head branch).
fn trigger_body_pr(login: &str, number: i64, comment: &str) -> Vec<u8> {
    json!({
        "action": "created",
        "issue": {
            "number": number,
            "title": "Fix the tests",
            "body": "they are red",
            "pull_request": {"url": "https://api.github.com/repos/acme/widgets/pulls/7"}
        },
        "comment": {"body": comment, "user": {"login": login, "id": ACTOR_ID}},
        "repository": {"full_name": "acme/widgets"},
        "sender": {"login": login, "id": ACTOR_ID}
    })
    .to_string()
    .into_bytes()
}

/// A `pull_request_review.submitted` event with a review body from `login`.
fn submitted_review_event(login: &str, number: i64, review_body: &str) -> Vec<u8> {
    json!({
        "action": "submitted",
        "pull_request": {
            "number": number,
            "title": "Fix the tests",
            "body": "they are red"
        },
        "review": {
            "id": 3001,
            "body": review_body,
            "state": "commented",
            "user": {"login": login, "id": ACTOR_ID}
        },
        "repository": {"full_name": "acme/widgets"},
        "sender": {"login": login, "id": ACTOR_ID}
    })
    .to_string()
    .into_bytes()
}

/// The raw JSON body of an `issues.opened` event carrying an issue body from
/// `login`.
fn opened_issue_body_event(login: &str, number: i64, issue_body: &str) -> Vec<u8> {
    json!({
        "action": "opened",
        "issue": {"number": number, "title": "Make it faster", "body": issue_body},
        "repository": {"full_name": "acme/widgets"},
        "sender": {"login": login, "id": ACTOR_ID}
    })
    .to_string()
    .into_bytes()
}

fn edited_issue_body_event(editor: &str, number: i64, previous: &str, current: &str) -> Vec<u8> {
    json!({
        "action": "edited",
        "changes": {"body": {"from": previous}},
        "issue": {"number": number, "title": "Make it faster", "body": current},
        "repository": {"full_name": "acme/widgets"},
        "sender": {"login": editor, "id": ACTOR_ID}
    })
    .to_string()
    .into_bytes()
}

fn edited_comment_event(editor: &str, number: i64, previous: &str, current: &str) -> Vec<u8> {
    json!({
        "action": "edited",
        "changes": {"body": {"from": previous}},
        "issue": {"number": number, "title": "Make it faster", "body": "perf please"},
        "comment": {
            "id": 2001,
            "body": current,
            "user": {"login": "original-author", "id": 2002}
        },
        "repository": {"full_name": "acme/widgets"},
        "sender": {"login": editor, "id": ACTOR_ID}
    })
    .to_string()
    .into_bytes()
}

/// POST a delivery to the webhook. `sig` is sent as `X-Hub-Signature-256` when
/// `Some`; the body bytes are sent verbatim (so a caller-computed signature over
/// the same bytes stays valid).
async fn post(
    ts: &TestServer,
    delivery: &str,
    sig: Option<String>,
    body: &[u8],
) -> reqwest::Response {
    post_event(ts, "issue_comment", delivery, sig, body).await
}

async fn post_event(
    ts: &TestServer,
    event: &str,
    delivery: &str,
    sig: Option<String>,
    body: &[u8],
) -> reqwest::Response {
    let mut req = reqwest::Client::new()
        .post(format!("http://{}/api/github/webhook", ts.addr))
        .header("X-GitHub-Event", event)
        .header("X-GitHub-Delivery", delivery)
        .header("Content-Type", "application/json")
        .body(body.to_vec());
    if let Some(sig) = sig {
        req = req.header("X-Hub-Signature-256", sig);
    }
    req.send().await.unwrap()
}

#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn github_webhook_launches_the_configured_run_once_across_transports() {
    const REPO: &str = "acme/widgets";
    const WORKFLOW: &str = "acme/widgets/.github/workflows/review.yml@refs/heads/main";
    let remotes = tempfile::tempdir().unwrap();
    let url = make_bare_remote(remotes.path());
    let head = std::process::Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(remotes.path().join("work"))
        .output()
        .unwrap();
    assert!(head.status.success());
    let sha = String::from_utf8(head.stdout).unwrap();
    let sha = sha.trim();
    let repo = json!({ "id": 99, "full_name": REPO });
    std::env::set_var("LOOM_GITHUB_WEBHOOK_SECRET", SECRET);
    let ts = TestServer::start_with_pull_request_app(json!({
        "number": 42,
        "state": "open",
        "draft": true,
        "user": { "login": "writer", "id": 281, "type": "User" },
        "base": { "sha": sha, "repo": repo },
        "head": { "sha": sha, "repo": repo },
        "labels": [],
    }))
    .await;
    ts.client
        .post("/api/repos/register", json!({ "repo": url }))
        .await
        .unwrap();
    let mut profile = super::profiles::interactive_shell_profile("review");
    profile["class"] = json!("automation");
    profile["strict"] = json!(true);
    profile["env_clear"] = json!(true);
    profile["github_repositories"] = json!([REPO]);
    ts.client
        .post("/api/profiles/create", profile)
        .await
        .unwrap();
    let mapping = loom::automation::federation_add(
        &ts.state.db,
        &serde_json::from_value(json!({
            "name": "review",
            "provider": "github",
            "issuer": "https://token.actions.githubusercontent.com",
            "audience": "loom",
            "repository_id": "99",
            "workflow_ref": WORKFLOW,
            "event_name": "pull_request_target",
            "service_tag": "review",
            "profiles": ["review"],
        }))
        .unwrap(),
    )
    .await
    .unwrap();
    let route = json!({
        "name": "remark",
        "repository_id": 99,
        "target": {"federation": mapping.name},
        "events": [{"actions": ["unlabeled"], "label": "reviewed"}],
        "excluded_labels": ["reviewed"],
        "run": {
            "title": "Check #{number}",
            "goal": "Inspect {head} for #{number}",
            "idempotency_key": "check:{number}:{head}"
        },
    });
    let mut ready_only = route.clone();
    ready_only["name"] = json!("ready-only");
    ready_only["run"]["idempotency_key"] = json!("ready-only:{number}:{head}");
    ts.client
        .post(
            "/api/deployment/reconcile",
            json!({ "settings": { "github.pull_request_rules": json!([ready_only]).to_string() } }),
        )
        .await
        .unwrap();

    let mut event = json!({
        "action": "unlabeled",
        "label": {"name": "reviewed"},
        "number": 42,
        "repository": repo,
        "pull_request": {"draft": true, "head": {"sha": sha, "repo": repo}},
    });
    let draft_body = serde_json::to_vec(&event).unwrap();
    let ignored_draft = post_event(
        &ts,
        "pull_request",
        "default-draft",
        Some(sign(SECRET, &draft_body)),
        &draft_body,
    )
    .await;
    assert_eq!(ignored_draft.status(), reqwest::StatusCode::OK);

    let mut draft_inclusive = route;
    draft_inclusive["include_drafts"] = json!(true);
    let routes = json!([ready_only, draft_inclusive]);
    ts.client
        .post(
            "/api/deployment/reconcile",
            json!({ "settings": { "github.pull_request_rules": routes.to_string() } }),
        )
        .await
        .unwrap();

    event["label"]["name"] = json!("unrelated");
    let ignored_body = serde_json::to_vec(&event).unwrap();
    let ignored = post_event(
        &ts,
        "pull_request",
        "unrelated-label",
        Some(sign(SECRET, &ignored_body)),
        &ignored_body,
    )
    .await;
    assert_eq!(ignored.status(), reqwest::StatusCode::OK);

    event["label"]["name"] = json!("reviewed");
    let body = serde_json::to_vec(&event).unwrap();
    let rejected = post_event(&ts, "pull_request", "review-delivery", None, &body).await;
    assert_eq!(rejected.status(), reqwest::StatusCode::UNAUTHORIZED);
    let signature = sign(SECRET, &body);
    let accepted = post_event(
        &ts,
        "pull_request",
        "review-delivery",
        Some(signature.clone()),
        &body,
    )
    .await;
    assert_eq!(accepted.status(), reqwest::StatusCode::ACCEPTED);
    let replay = post_event(
        &ts,
        "pull_request",
        "review-delivery",
        Some(signature),
        &body,
    )
    .await;
    assert_eq!(replay.status(), reqwest::StatusCode::OK);

    let run = tokio::time::timeout(std::time::Duration::from_secs(15), async {
        loop {
            let runs = loom::runs::list_for(&ts.state.db, None).await.unwrap();
            if let Some(run) = runs.into_iter().find(|run| run.status != "creating") {
                break run;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the webhook should launch without an Actions job");
    assert_eq!(run.status, "running");
    let request: serde_json::Value = serde_json::from_str(&run.request_json).unwrap();
    assert_eq!(request["session"]["base"], sha);
    assert_eq!(request["session"]["github_issue"], 42);
    assert_eq!(request["session"]["title"], "Check #42");
    assert_eq!(request["session"]["goal"], format!("Inspect {sha} for #42"));
    assert_eq!(request["idempotency_key"], format!("check:42:{sha}"));

    let actions_subject = "github:99:acme/widgets/.github/workflows/review.yml@refs/heads/main:repo:acme/widgets:pull_request";
    let token = loom::automation::mint(
        &ts.state.db,
        actions_subject,
        mapping.profiles,
        60,
        Some(loom::automation::FederationContext {
            provider: "github".into(),
            service_tag: mapping.service_tag,
            github: Some(loom::automation::GithubContext {
                repository_id: "99".into(),
                repository: REPO.into(),
                workflow_ref: WORKFLOW.into(),
                ..Default::default()
            }),
            ..Default::default()
        }),
    )
    .await
    .unwrap();
    // Recreate the provisioning window after the session row is inserted
    // but before the webhook request publishes the run as running.
    sqlx::query("UPDATE automation_runs SET status = 'creating' WHERE id = ?")
        .bind(&run.id)
        .execute(&ts.state.db)
        .await
        .unwrap();
    let duplicate: serde_json::Value = reqwest::Client::new()
        .post(format!("http://{}/api/runs/create", ts.addr))
        .bearer_auth(token.token)
        .json(&request)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(duplicate["id"], run.id);
    assert_eq!(duplicate["status"], "creating");
    assert!(loom::runs::launched(&ts.state.db, &run.id, &run.session_id)
        .await
        .unwrap());
    assert_eq!(session_count(&ts).await, 1);
}

#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn github_webhook_reviews_only_trusted_forks() {
    let remotes = tempfile::tempdir().unwrap();
    let url = make_bare_remote(remotes.path());
    let base = weaver_core::git::resolve_commit(&remotes.path().join("work"), "HEAD")
        .await
        .unwrap();
    let fork_head = "a".repeat(40);
    let repo = json!({"id": 99, "full_name": "acme/widgets"});
    let author = json!({"id": 281, "login": "writer", "type": "User"});
    let other_user = json!({"id": 282, "login": "other", "type": "User"});
    std::env::set_var("LOOM_GITHUB_WEBHOOK_SECRET", SECRET);

    for (name, owner, permission, forks, expected) in [
        ("rule must opt in", &author, "write", None, false),
        ("committer owns fork", &author, "write", Some(vec![]), true),
        (
            "trusted user owns fork",
            &author,
            "read",
            Some(vec![281]),
            true,
        ),
        (
            "untrusted user owns fork",
            &author,
            "read",
            Some(vec![]),
            false,
        ),
        (
            "author alone is trusted",
            &other_user,
            "write",
            Some(vec![281]),
            false,
        ),
        (
            "untrusted author",
            &other_user,
            "read",
            Some(vec![282]),
            false,
        ),
    ] {
        let fork = json!({"id": 100, "full_name": "alice/widgets", "fork": true, "owner": owner});
        let ts = TestServer::start_with_pull_request_app(json!({
            "number": 42,
            "state": "open",
            "draft": false,
            "user": author,
            "base": {"sha": base, "repo": repo},
            "head": {"sha": fork_head, "repo": fork},
            "labels": [],
            "fixture_user_permission": permission,
        }))
        .await;
        ts.client
            .post("/api/repos/register", json!({"repo": url}))
            .await
            .unwrap();
        let mut profile = super::profiles::interactive_shell_profile("review");
        profile["class"] = json!("automation");
        profile["strict"] = json!(true);
        profile["env_clear"] = json!(true);
        profile["github_repositories"] = json!(["acme/widgets"]);
        ts.client
            .post("/api/profiles/create", profile)
            .await
            .unwrap();

        let mut rule = json!({
            "name": "review",
            "repository_id": 99,
            "target": {"profile": "review"},
            "events": [{"actions": ["opened"]}],
            "run": {
                "title": "Review #{number}",
                "goal": "Review {head}",
                "idempotency_key": "review:{number}:{head}",
            },
        });
        if let Some(ids) = &forks {
            rule["forks"] = json!({"allowed_owner_ids": ids});
        }
        ts.client
            .post(
                "/api/deployment/reconcile",
                json!({"settings": {"github.pull_request_rules": json!([rule]).to_string()}}),
            )
            .await
            .unwrap();
        let body = serde_json::to_vec(&json!({
            "action": "opened",
            "number": 42,
            "repository": repo,
            "pull_request": {"draft": false, "head": {"repo": {"id": 100, "owner": author}}},
        }))
        .unwrap();
        let response = post_event(
            &ts,
            "pull_request",
            "fork-review",
            Some(sign(SECRET, &body)),
            &body,
        )
        .await;
        if forks.is_some() {
            assert_eq!(response.status(), reqwest::StatusCode::ACCEPTED, "{name}");
            tokio::time::timeout(std::time::Duration::from_secs(15), async {
                loop {
                    let pending: bool = sqlx::query_scalar(
                        "SELECT rule_payload IS NOT NULL FROM processed_deliveries WHERE delivery_id = 'fork-review'",
                    )
                    .fetch_one(&ts.state.db)
                    .await
                    .unwrap();
                    if !pending {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
            })
            .await
            .unwrap_or_else(|_| panic!("dispatch did not finish for {name}"));
        } else {
            assert_eq!(response.status(), reqwest::StatusCode::OK, "{name}");
        }
        let runs = loom::runs::list_for(&ts.state.db, None).await.unwrap();
        assert_eq!(runs.len(), usize::from(expected), "{name}");
        if let Some(run) = runs.first() {
            assert_eq!(run.status, "running", "{name}");
            let request: serde_json::Value = serde_json::from_str(&run.request_json).unwrap();
            assert_eq!(request["session"]["repo"], "acme/widgets");
            assert_eq!(request["session"]["base"], base);
            assert_eq!(request["idempotency_key"], format!("review:42:{fork_head}"));
            assert!(request["session"]["goal"]
                .as_str()
                .unwrap()
                .contains("git fetch origin refs/pull/42/head"));
        }
    }
}

/// How many sessions the fleet listing shows.
async fn session_count(ts: &TestServer) -> usize {
    ts.client
        .post("/api/sessions/list", json!({}))
        .await
        .unwrap()
        .as_array()
        .unwrap()
        .len()
}

/// The trigger's real work — clone, session create, reply — now runs in a detached
/// task *after* the webhook's `200`, so tests wait for the effect rather than
/// reading it synchronously. Poll until the fleet shows at least `n` sessions.
async fn wait_for_sessions(ts: &TestServer, n: usize) {
    for _ in 0..200 {
        if session_count(ts).await >= n {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    panic!("expected >= {n} sessions, saw {}", session_count(ts).await);
}

/// Poll until the fake gateway has recorded at least `n` replies.
async fn wait_for_comments(fake: &FakeGithub, n: usize) {
    for _ in 0..200 {
        if fake.comments.lock().unwrap().len() >= n {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    let have = fake.comments.lock().unwrap().len();
    panic!("expected >= {n} replies, saw {have}");
}

/// The fake records a reply inside `post_issue_comment`, one await before the
/// detached webhook task persists the reply id. Wait for that durable boundary
/// when a test needs to assert the bookkeeping tag rather than racing it.
async fn wait_for_session_tag(ts: &TestServer, session_id: &str, key: &str) -> serde_json::Value {
    for _ in 0..200 {
        let sessions = ts
            .client
            .post("/api/sessions/list", json!({}))
            .await
            .unwrap();
        if let Some(session) = sessions.as_array().unwrap().iter().find(|session| {
            session["id"] == session_id
                && session["branch"]["tags"]
                    .as_array()
                    .is_some_and(|tags| tags.iter().any(|tag| tag["key"] == key))
        }) {
            return session.clone();
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    panic!("session {session_id} never acquired tag {key}");
}

/// Poll until the fake gateway has recorded at least `n` reactions.
async fn wait_for_reactions(fake: &FakeGithub, n: usize) {
    for _ in 0..200 {
        if fake.reactions.lock().unwrap().len() >= n {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    let have = fake.reactions.lock().unwrap().len();
    panic!("expected >= {n} reactions, saw {have}");
}

/// A missing signature, and one computed with the wrong secret, are both
/// rejected with 401 — and nothing is launched.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bad_and_missing_signature_are_rejected() {
    let (ts, fake) = boot().await;
    let _remotes = prepare_repo(&ts).await;
    let body = trigger_body("alice", 1, "@loom work on this");

    // No signature header at all.
    let resp = post(&ts, "d-nosig", None, &body).await;
    assert_eq!(resp.status(), 401, "missing signature must be unauthorized");

    // A signature over the right body but with the wrong secret.
    let wrong = sign("not-the-secret", &body);
    let resp = post(&ts, "d-wrongsig", Some(wrong), &body).await;
    assert_eq!(
        resp.status(),
        401,
        "wrong-secret signature must be unauthorized"
    );

    assert_eq!(
        session_count(&ts).await,
        0,
        "no session from a rejected delivery"
    );
    assert!(
        fake.comments.lock().unwrap().is_empty(),
        "no reply from a rejected delivery"
    );
}

/// A correctly-signed comment that is not the trigger phrase is acknowledged
/// (200) but launches nothing.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn non_trigger_comment_is_ignored() {
    let (ts, fake) = boot().await;
    let _remotes = prepare_repo(&ts).await;

    let body = trigger_body("rjpower", 1, "just a normal comment, nothing to see");
    let resp = post(&ts, "d-chatter", Some(sign(SECRET, &body)), &body).await;
    assert_eq!(resp.status(), 200, "a non-trigger comment is acknowledged");
    assert_eq!(
        session_count(&ts).await,
        0,
        "no session from a non-trigger comment"
    );
    assert!(fake.comments.lock().unwrap().is_empty());
}

/// The trigger is a **mention**, not a prefix: tagging the phrase mid-sentence
/// launches, while a mention that only appears inside a quote does not. (The
/// unit tests in `github_trigger` pin the matcher itself; this is the same
/// distinction through the real handler.)
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_mid_comment_mention_triggers_and_a_quoted_one_does_not() {
    let (ts, fake) = boot().await;
    let _remotes = prepare_repo(&ts).await;

    // A quote-reply pastes the comment being answered; that is not a new trigger.
    let quoted = trigger_body("rjpower", 8, "> @loom work on this\n\nagreed — nice one");
    let resp = post(&ts, "d-quoted", Some(sign(SECRET, &quoted)), &quoted).await;
    assert_eq!(resp.status(), 200, "a quoted mention is acknowledged");
    assert_eq!(
        session_count(&ts).await,
        0,
        "no session from a mention that only appears in a quote"
    );
    assert!(fake.comments.lock().unwrap().is_empty());

    // ...but tagging it part-way through a comment does launch.
    let body = trigger_body("rjpower", 8, "nice catch — @loom take it from here please");
    let resp = post(&ts, "d-midtext", Some(sign(SECRET, &body)), &body).await;
    assert_eq!(resp.status(), 200);
    wait_for_sessions(&ts, 1).await;
    wait_for_comments(&fake, 1).await;
}

/// A commenter who is not an approved loom user launches nothing — but instead of
/// a silent drop, loom replies once with a friendly "request access" note so they
/// know how to proceed. (Repo write access is not itself a grant — only the
/// approved-user allowlist is; the per-repo rate limit bounds the reply.)
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unauthorized_commenter_gets_access_reply() {
    let (ts, fake) = boot().await;
    let _remotes = prepare_repo(&ts).await;

    let body = trigger_body_with_ids(
        "stranger",
        UNAUTHORIZED_ACTOR_ID,
        5,
        "@loom work on this",
        1001,
    );
    let resp = post(&ts, "d-stranger", Some(sign(SECRET, &body)), &body).await;
    assert_eq!(
        resp.status(),
        200,
        "an unauthorized trigger is acknowledged, not errored"
    );

    // The reply is posted from a detached task; wait for it.
    wait_for_comments(&fake, 1).await;
    let comments = fake.comments.lock().unwrap().clone();
    assert_eq!(comments.len(), 1, "exactly one access-info reply");
    let (repo, issue, reply) = &comments[0];
    assert_eq!(repo, "acme/widgets");
    assert_eq!(*issue, 5);
    assert!(
        reply.contains("access"),
        "the reply tells them they need access: {reply}"
    );

    assert_eq!(
        session_count(&ts).await,
        0,
        "an unauthorized commenter launches nothing"
    );
}

/// The happy path: an approved loom user triggers a session, and loom replies on
/// the issue with the live session URL.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn happy_path_creates_session_and_replies() {
    let (ts, fake) = boot().await;
    let _remotes = prepare_repo(&ts).await;
    assert_eq!(session_count(&ts).await, 0);

    // `rjpower` is the seeded approved user (see the fixtures' LOOM_OWNER_GITHUB).
    let body = trigger_body("rjpower", 42, "@loom work on this please");
    let resp = post(&ts, "d-happy", Some(sign(SECRET, &body)), &body).await;
    assert_eq!(resp.status(), 200);

    // The launch runs in a detached task after the 200; wait for it to land.
    wait_for_sessions(&ts, 1).await;

    // A session now exists, seeded from the issue title.
    let sessions = ts
        .client
        .post("/api/sessions/list", json!({}))
        .await
        .unwrap();
    let sessions = sessions.as_array().unwrap();
    assert_eq!(
        sessions.len(),
        1,
        "the trigger launched exactly one session"
    );
    let session = &sessions[0];
    let id = session["id"].as_str().unwrap().to_string();
    assert_eq!(
        session["branch"]["title"].as_str(),
        Some("Make it faster"),
        "the session title is seeded from the issue"
    );
    assert_eq!(
        session["created_by"].as_str(),
        Some("rjpower"),
        "attribution selects the commenter's Account PAT and records ownership/audit"
    );

    // loom replied on the triggering issue with the session URL.
    wait_for_comments(&fake, 1).await;
    let comments = fake.comments.lock().unwrap().clone();
    assert_eq!(comments.len(), 1, "exactly one reply");
    let (repo, issue, reply) = &comments[0];
    assert_eq!(repo, "acme/widgets");
    assert_eq!(*issue, 42);
    assert!(
        reply.starts_with("On it — http://"),
        "reply leads with the cue: {reply}"
    );
    assert!(
        reply.contains(&format!("/s/{id}")),
        "reply links the session: {reply}"
    );

    ts.client
        .post("/api/sessions/delete", json!({ "session": id }))
        .await
        .unwrap();
}

/// An `issues.opened` delivery may carry the request in the issue body instead
/// of a follow-up comment. It enters the same launch path without duplicating
/// the issue body in the generated goal.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn issue_body_mention_creates_session_and_replies() {
    let (ts, fake) = boot().await;
    let _remotes = prepare_repo(&ts).await;

    let request = "@loom work on this from the issue body";
    let body = opened_issue_body_event("rjpower", 43, request);
    let resp = post_event(
        &ts,
        "issues",
        "d-issue-opened",
        Some(sign(SECRET, &body)),
        &body,
    )
    .await;
    assert_eq!(resp.status(), 200);

    wait_for_sessions(&ts, 1).await;
    let sessions = ts
        .client
        .post("/api/sessions/list", json!({}))
        .await
        .unwrap();
    let session = &sessions.as_array().unwrap()[0];
    let id = session["id"].as_str().unwrap();
    assert_eq!(session["created_by"].as_str(), Some("rjpower"));
    let goal = session["branch"]["goal"].as_str().unwrap();
    assert_eq!(
        goal.matches(request).count(),
        1,
        "the issue body should appear once in the goal: {goal}"
    );
    assert!(
        goal.contains("via its body"),
        "the goal identifies the trigger source: {goal}"
    );
    assert!(!goal.contains("Triggering comment"));

    wait_for_comments(&fake, 1).await;
    let comments = fake.comments.lock().unwrap().clone();
    assert_eq!(comments.len(), 1);
    assert_eq!(comments[0].0, "acme/widgets");
    assert_eq!(comments[0].1, 43);
    assert!(comments[0].2.contains(&format!("/s/{id}")));
}

/// A newly opened issue without a prose mention remains a no-op.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn issue_body_without_mention_is_ignored() {
    let (ts, fake) = boot().await;
    let _remotes = prepare_repo(&ts).await;

    let body = opened_issue_body_event("rjpower", 44, "please make this faster");
    let resp = post_event(
        &ts,
        "issues",
        "d-issue-no-mention",
        Some(sign(SECRET, &body)),
        &body,
    )
    .await;
    assert_eq!(resp.status(), 200);

    assert_eq!(session_count(&ts).await, 0);
    assert!(fake.comments.lock().unwrap().is_empty());
}

/// Adding the trigger phrase in an issue-body edit launches through the same
/// path as a newly opened issue.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn issue_edit_that_introduces_the_mention_creates_a_session() {
    let (ts, fake) = boot().await;
    let _remotes = prepare_repo(&ts).await;

    let issue_request = "please make this faster\n\n@loom work on this";
    let body = edited_issue_body_event("rjpower", 45, "please make this faster", issue_request);
    let resp = post_event(
        &ts,
        "issues",
        "d-issue-edited-add-mention",
        Some(sign(SECRET, &body)),
        &body,
    )
    .await;
    assert_eq!(resp.status(), 200);

    wait_for_sessions(&ts, 1).await;
    wait_for_comments(&fake, 1).await;
    let sessions = ts
        .client
        .post("/api/sessions/list", json!({}))
        .await
        .unwrap();
    let sessions = sessions.as_array().unwrap();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0]["created_by"].as_str(), Some("rjpower"));
    let goal = sessions[0]["branch"]["goal"].as_str().unwrap();
    assert_eq!(goal.matches(issue_request).count(), 1);
    assert!(goal.contains("via its body, edited by @rjpower"));
}

/// Adding the trigger phrase in a comment edit launches through the same path
/// as a newly created comment. The editor, not the original author, owns the
/// resulting session.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn comment_edit_that_introduces_the_mention_creates_a_session() {
    let (ts, fake) = boot().await;
    let _remotes = prepare_repo(&ts).await;

    let comment_request = "follow-up details\n\n@loom work on this";
    let body = edited_comment_event("rjpower", 46, "follow-up details", comment_request);
    let resp = post_event(
        &ts,
        "issue_comment",
        "d-comment-edited-add-mention",
        Some(sign(SECRET, &body)),
        &body,
    )
    .await;
    assert_eq!(resp.status(), 200);

    wait_for_sessions(&ts, 1).await;
    wait_for_comments(&fake, 1).await;
    let sessions = ts
        .client
        .post("/api/sessions/list", json!({}))
        .await
        .unwrap();
    let sessions = sessions.as_array().unwrap();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0]["created_by"].as_str(), Some("rjpower"));
    let goal = sessions[0]["branch"]["goal"].as_str().unwrap();
    assert!(goal.contains(comment_request));
    assert!(goal.contains("via an edited comment by @rjpower"));
}

/// An edit that leaves an existing trigger phrase in place is not a new
/// request, even if other prose changed around it.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn edits_that_retain_the_mention_are_ignored() {
    let (ts, fake) = boot().await;
    let _remotes = prepare_repo(&ts).await;

    let body = edited_issue_body_event(
        "rjpower",
        47,
        "@loom work on this",
        "@loom work on this with more detail",
    );
    let resp = post_event(
        &ts,
        "issues",
        "d-issue-edited-retain-mention",
        Some(sign(SECRET, &body)),
        &body,
    )
    .await;
    assert_eq!(resp.status(), 200);

    let body = edited_comment_event(
        "rjpower",
        48,
        "@loom work on this",
        "@loom work on this with more detail",
    );
    let resp = post_event(
        &ts,
        "issue_comment",
        "d-comment-edited-retain-mention",
        Some(sign(SECRET, &body)),
        &body,
    )
    .await;
    assert_eq!(resp.status(), 200);

    assert_eq!(session_count(&ts).await, 0);
    assert!(fake.comments.lock().unwrap().is_empty());
}

/// An issue trigger wires the branch to the thread (the `github` tag) and
/// records the "On it" reply's comment id; a `loom status` write then edits
/// that same comment into the status card, and a later write re-renders it
/// with the whole trail.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn status_writes_mirror_onto_the_on_it_comment() {
    let (ts, fake) = boot().await;
    let _remotes = prepare_repo(&ts).await;
    // The card links sessions through the configured public base; without one
    // the mirror deliberately stays quiet.
    ts.client
        .post(
            "/api/settings/patch",
            json!({ "changes": { "auth.base_url": "http://loom.test" } }),
        )
        .await
        .unwrap();

    let body = trigger_body("rjpower", 42, "@loom work on this please");
    let resp = post(&ts, "d-mirror", Some(sign(SECRET, &body)), &body).await;
    assert_eq!(resp.status(), 200);
    wait_for_sessions(&ts, 1).await;
    wait_for_comments(&fake, 1).await;

    let sessions = ts
        .client
        .post("/api/sessions/list", json!({}))
        .await
        .unwrap();
    let session_id = sessions[0]["id"].as_str().unwrap().to_string();
    let session = wait_for_session_tag(&ts, &session_id, "github.status_comment").await;
    let branch_id = session["branch"]["id"].as_str().unwrap().to_string();
    let tags = session["branch"]["tags"].as_array().unwrap();
    let tag = |key: &str| {
        tags.iter()
            .find(|t| t["key"] == key)
            .unwrap_or_else(|| panic!("missing tag {key} in {tags:?}"))
    };
    assert_eq!(
        tag("github")["value"].as_str(),
        Some("acme/widgets#42"),
        "the trigger wires the branch to the thread"
    );
    assert_eq!(
        tag("github.status_comment")["value"].as_str(),
        Some("1"),
        "the On-it reply's comment id is recorded"
    );

    // First status report → the reply is edited in place into the card.
    ts.client
        .post(
            "/api/branches/status/set",
            json!({ "branch": branch_id, "level": "ok", "message": "wired the gateway" }),
        )
        .await
        .unwrap();
    for _ in 0..200 {
        if !fake.updates.lock().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    let updates = fake.updates.lock().unwrap().clone();
    assert_eq!(updates.len(), 1, "one edit per status write: {updates:?}");
    let (repo, comment_id, card) = &updates[0];
    assert_eq!(repo, "acme/widgets");
    assert_eq!(*comment_id, 1, "the edit targets the On-it reply");
    assert!(
        card.starts_with(&format!("On it — http://loom.test/s/{session_id}")),
        "the card keeps the session link: {card}"
    );
    assert!(card.contains("wired the gateway"), "trail bullet: {card}");

    // A second report re-renders the card with the whole trail.
    ts.client
        .post(
            "/api/branches/status/set",
            json!({ "branch": branch_id, "level": "attention", "message": "ready for review" }),
        )
        .await
        .unwrap();
    for _ in 0..200 {
        if fake.updates.lock().unwrap().len() >= 2 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    let updates = fake.updates.lock().unwrap().clone();
    assert_eq!(updates.len(), 2, "a second edit landed: {updates:?}");
    let card = &updates[1].2;
    assert!(
        card.contains("wired the gateway") && card.contains("**attention** — ready for review"),
        "the whole trail renders: {card}"
    );
    assert_eq!(
        fake.comments.lock().unwrap().len(),
        1,
        "status mirroring edits the one comment, never posts new ones"
    );

    ts.client
        .post("/api/sessions/delete", json!({ "session": session_id }))
        .await
        .unwrap();
}

/// A replayed (or GitHub-retried) delivery with a GUID we've already processed
/// is a no-op: no second session, no second reply.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replayed_delivery_is_a_noop() {
    let (ts, fake) = boot().await;
    let _remotes = prepare_repo(&ts).await;

    let body = trigger_body("rjpower", 9, "@loom work on this");
    let sig = sign(SECRET, &body);

    let resp = post(&ts, "d-replay", Some(sig.clone()), &body).await;
    assert_eq!(resp.status(), 200);
    wait_for_sessions(&ts, 1).await;
    wait_for_comments(&fake, 1).await;

    // The exact same delivery again — same GUID, body, signature. The GUID dedupe
    // rejects it synchronously (before any spawn), so nothing new can appear.
    let resp = post(&ts, "d-replay", Some(sig), &body).await;
    assert_eq!(resp.status(), 200);
    assert_eq!(
        session_count(&ts).await,
        1,
        "the replay launches nothing new"
    );
    assert_eq!(
        fake.comments.lock().unwrap().len(),
        1,
        "the replay posts no second reply"
    );

    let id = ts
        .client
        .post("/api/sessions/list", json!({}))
        .await
        .unwrap()[0]["id"]
        .as_str()
        .unwrap()
        .to_string();
    ts.client
        .post("/api/sessions/delete", json!({ "session": id }))
        .await
        .unwrap();
}

/// A second @loom comment on a thread that already has a live session forwards the
/// comment into that session and acknowledges it with a 👀 reaction on that
/// comment — no ack comment, no duplicate session. The thread stays quiet.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn repeat_trigger_forwards_to_active_session() {
    let (ts, fake) = boot().await;
    let _remotes = prepare_repo(&ts).await;

    let body = trigger_body("rjpower", 42, "@loom start");
    assert_eq!(
        post(&ts, "d-first", Some(sign(SECRET, &body)), &body)
            .await
            .status(),
        200
    );
    // Wait for the first session to exist *and* its reply to land, so the second
    // delivery deterministically finds an active session to forward into.
    wait_for_sessions(&ts, 1).await;
    wait_for_comments(&fake, 1).await;

    // A second @loom on the same issue (new delivery) is forwarded, not forked.
    let body2 = trigger_body_with_ids(
        "rjpower",
        ACTOR_ID,
        42,
        "@loom also handle the edge case",
        2002,
    );
    assert_eq!(
        post(&ts, "d-second", Some(sign(SECRET, &body2)), &body2)
            .await
            .status(),
        200
    );
    wait_for_reactions(&fake, 1).await;
    assert_eq!(
        session_count(&ts).await,
        1,
        "the repeat trigger spawns no duplicate session"
    );

    // The forward is acknowledged where it was typed, not with a new comment.
    let reactions = fake.reactions.lock().unwrap().clone();
    assert_eq!(
        reactions,
        vec![("acme/widgets".to_string(), 2002, "eyes".to_string())],
        "the triggering comment gets the 👀"
    );
    assert_eq!(
        fake.comments.lock().unwrap().len(),
        1,
        "the forward posts no ack comment"
    );

    let id = ts
        .client
        .post("/api/sessions/list", json!({}))
        .await
        .unwrap()[0]["id"]
        .as_str()
        .unwrap()
        .to_string();
    ts.client
        .post("/api/sessions/delete", json!({ "session": id }))
        .await
        .unwrap();
}

/// When the reaction can't land (an App installation that predates the
/// reactions permission), the forward falls back to an ack comment —
/// feedback that the note reached the session beats staying quiet.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn forward_ack_falls_back_to_a_comment_when_the_reaction_fails() {
    let (ts, fake) = boot().await;
    let _remotes = prepare_repo(&ts).await;

    let body = trigger_body("rjpower", 42, "@loom start");
    assert_eq!(
        post(&ts, "d-first", Some(sign(SECRET, &body)), &body)
            .await
            .status(),
        200
    );
    wait_for_sessions(&ts, 1).await;
    wait_for_comments(&fake, 1).await;

    *fake.fail_reactions.lock().unwrap() = true;
    let body2 = trigger_body("rjpower", 42, "@loom one more thing");
    assert_eq!(
        post(&ts, "d-second", Some(sign(SECRET, &body2)), &body2)
            .await
            .status(),
        200
    );
    wait_for_comments(&fake, 2).await;

    let comments = fake.comments.lock().unwrap().clone();
    assert!(
        comments[1].2.contains("Passed your note"),
        "the forward is acked as a comment when the reaction fails: {}",
        comments[1].2
    );

    let id = ts
        .client
        .post("/api/sessions/list", json!({}))
        .await
        .unwrap()[0]["id"]
        .as_str()
        .unwrap()
        .to_string();
    ts.client
        .post("/api/sessions/delete", json!({ "session": id }))
        .await
        .unwrap();
}

/// A follow-up @loom comment on a thread whose session is orphaned — its terminal
/// died but the DB row still counts as active — must not be dropped. loom fails to
/// forward into the dead terminal, retires the orphaned session, and launches a
/// fresh one on the same branch (the trigger goal carries the comment), replying
/// with the launch cue rather than a forward ack.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn orphaned_session_terminal_relaunches_instead_of_dropping() {
    let (ts, fake) = boot().await;
    let _remotes = prepare_repo(&ts).await;

    // First trigger → one session with a live terminal.
    let body = trigger_body("rjpower", 42, "@loom start");
    assert_eq!(
        post(&ts, "d-orphan-1", Some(sign(SECRET, &body)), &body)
            .await
            .status(),
        200
    );
    wait_for_sessions(&ts, 1).await;
    wait_for_comments(&fake, 1).await;

    let first_id = ts
        .client
        .post("/api/sessions/list", json!({}))
        .await
        .unwrap()[0]["id"]
        .as_str()
        .unwrap()
        .to_string();

    // Orphan it: kill the terminal but leave the DB row active, then wait until the
    // terminal is genuinely gone so the next forward attempt deterministically fails.
    let term = format!("weaver-{first_id}");
    loom::backend::kill_session(&term).await.unwrap();
    for _ in 0..200 {
        if !loom::backend::has_session(&term).await {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert!(
        !loom::backend::has_session(&term).await,
        "the first session's terminal is dead before the second trigger"
    );

    // A second @loom comment on the same issue: forwarding into the dead terminal
    // fails, so loom retires the orphaned session and launches a fresh one.
    let body2 = trigger_body("rjpower", 42, "@loom pick this back up");
    assert_eq!(
        post(&ts, "d-orphan-2", Some(sign(SECRET, &body2)), &body2)
            .await
            .status(),
        200
    );

    // A fresh session appears, the unreachable one is archived out of the
    // default fleet (both rows visible under `?archived=true`), and a second
    // reply lands.
    for _ in 0..200 {
        let n = ts
            .client
            .post("/api/sessions/summary/list", json!({ "archived": true }))
            .await
            .unwrap()
            .as_array()
            .unwrap()
            .len();
        if n >= 2 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    wait_for_comments(&fake, 2).await;

    let sessions = ts
        .client
        .post("/api/sessions/summary/list", json!({ "archived": true }))
        .await
        .unwrap();
    let sessions = sessions.as_array().unwrap().clone();
    assert_eq!(sessions.len(), 2, "the archived session plus the fresh one");
    let retired = sessions
        .iter()
        .find(|s| s["id"].as_str() == Some(first_id.as_str()))
        .expect("the orphaned session is still recorded");
    assert_eq!(
        retired["status"].as_str(),
        Some("archived"),
        "the unreachable session was archived so the branch is free"
    );
    // The default fleet shows only the fresh session.
    let visible = ts
        .client
        .post("/api/sessions/list", json!({}))
        .await
        .unwrap();
    let visible = visible.as_array().unwrap().clone();
    assert_eq!(
        visible.len(),
        1,
        "the archived session is hidden by default"
    );
    let fresh_id = visible[0]["id"].as_str().unwrap().to_string();
    assert_ne!(fresh_id, first_id, "a fresh session was launched");

    // The reply is the launch cue, not a forward ack — proving a relaunch happened
    // rather than the comment being silently swallowed by the dead terminal.
    let comments = fake.comments.lock().unwrap().clone();
    assert_eq!(comments.len(), 2, "one reply per trigger");
    assert!(
        comments[1].2.starts_with("On it — "),
        "the follow-up trigger replies with the launch cue: {}",
        comments[1].2
    );
    assert!(
        comments[1].2.contains(&format!("/s/{fresh_id}")),
        "the reply links the fresh session: {}",
        comments[1].2
    );

    ts.client
        .post("/api/sessions/delete", json!({ "session": fresh_id }))
        .await
        .unwrap();
}

/// A comment on a **pull request** attaches the session's worktree to the PR's own
/// head branch, so the agent's commits land on the PR.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pr_trigger_attaches_to_pr_head_branch() {
    let (ts, fake) = boot().await;
    let _remotes = prepare_repo(&ts).await;
    // The mock resolves PR #7's head to the `feature` branch the fixture created.
    *fake.pr_head.lock().unwrap() = Some(loom::github_trigger::PrHead {
        head_ref: "feature".to_string(),
        cross_repo: false,
    });

    let body = trigger_body_pr("rjpower", 7, "@loom fix the failing tests");
    assert_eq!(
        post(&ts, "d-pr", Some(sign(SECRET, &body)), &body)
            .await
            .status(),
        200
    );
    wait_for_sessions(&ts, 1).await;

    let sessions = ts
        .client
        .post("/api/sessions/list", json!({}))
        .await
        .unwrap();
    let sessions = sessions.as_array().unwrap();
    assert_eq!(sessions.len(), 1, "the PR trigger launched one session");
    assert_eq!(
        sessions[0]["branch"]["branch"].as_str(),
        Some("feature"),
        "the session is attached to the PR's head branch, not a fresh one"
    );

    let id = sessions[0]["id"].as_str().unwrap().to_string();
    ts.client
        .post("/api/sessions/delete", json!({ "session": id }))
        .await
        .unwrap();
}

/// A submitted PR review mention launches a session on the PR head.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn submitted_pr_review_mention_triggers_a_session() {
    let (ts, fake) = boot().await;
    let _remotes = prepare_repo(&ts).await;
    *fake.pr_head.lock().unwrap() = Some(loom::github_trigger::PrHead {
        head_ref: "feature".to_string(),
        cross_repo: false,
    });

    let body = submitted_review_event("rjpower", 7, "@loom fix the review comments");
    assert_eq!(
        post_event(
            &ts,
            "pull_request_review",
            "d-pr-review",
            Some(sign(SECRET, &body)),
            &body,
        )
        .await
        .status(),
        200
    );
    wait_for_sessions(&ts, 1).await;

    let sessions = ts
        .client
        .post("/api/sessions/list", json!({}))
        .await
        .unwrap();
    assert_eq!(sessions[0]["branch"]["branch"].as_str(), Some("feature"));

    let id = sessions[0]["id"].as_str().unwrap();
    ts.client
        .post("/api/sessions/delete", json!({ "session": id }))
        .await
        .unwrap();
}
