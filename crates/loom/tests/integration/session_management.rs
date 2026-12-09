//! Session ownership and the launch-attempt escape hatches.

use std::collections::HashSet;
use std::time::Duration;

use serde_json::json;
use serial_test::serial;

use loom::backend;
use loom::runs::{self, NewRun, Reservation};

use crate::fixtures::TestServer;

async fn reserve(ts: &TestServer, key: &str) -> runs::Run {
    match runs::reserve(
        &ts.state.db,
        NewRun {
            subject: "automation:test",
            source: "grafana",
            service_tag: "grafana",
            profile: "default",
            idempotency_key: key,
            channel: None,
            request_json: "{}",
        },
    )
    .await
    .unwrap()
    {
        Reservation::Created(run) => run,
        Reservation::Existing(_) => panic!("test reservation must be new"),
    }
}

async fn wait_dead(name: &str) {
    for _ in 0..300 {
        if !backend::has_session(name).await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("supervisor {name} did not stop");
}

#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clearing_launch_attempts_preserves_promoted_and_provisioning_runs() {
    let ts = TestServer::start().await;
    let failed = reserve(&ts, "clear-failed").await;
    runs::failed(&ts.state.db, &failed.id, "capacity exhausted")
        .await
        .unwrap();
    let waiting = reserve(&ts, "clear-waiting").await;
    runs::waiting(&ts.state.db, &waiting.id, "capacity exhausted")
        .await
        .unwrap();
    let creating = reserve(&ts, "keep-creating").await;
    let promoted = reserve(&ts, "keep-promoted").await;
    let session = ts
        .client
        .post(
            "/api/sessions/launch",
            json!({ "goal": "promoted launch", "cwd": ts.cwd(), "agent": "shell" }),
        )
        .await
        .unwrap();
    // A launch can acquire its session before its run row is promoted.
    sqlx::query("UPDATE automation_runs SET status = 'waiting', session_id = ? WHERE id = ?")
        .bind(session["id"].as_str().unwrap())
        .bind(&promoted.id)
        .execute(&ts.state.db)
        .await
        .unwrap();
    crate::fixtures::wait_until_running(&ts, session["id"].as_str().unwrap()).await;
    let input =
        json!({ "ids": [failed.id, waiting.id, creating.id, promoted.id, failed.id, "missing"] });
    let result = ts
        .client
        .post("/api/runs/clear", input.clone())
        .await
        .unwrap();
    let cleared: HashSet<_> = result
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["branch"].as_str().unwrap())
        .collect();
    assert_eq!(
        cleared,
        HashSet::from([failed.session_id.as_str(), waiting.session_id.as_str()])
    );
    for run in [&failed, &waiting] {
        let saved = runs::get(&ts.state.db, &run.id).await.unwrap().unwrap();
        assert_eq!(saved.status, "cancelled");
        assert_eq!(saved.outcome.as_deref(), Some("cancelled"));
        assert!(!runs::launched(&ts.state.db, &run.id, &run.session_id)
            .await
            .unwrap());
    }
    assert_eq!(
        runs::get(&ts.state.db, &creating.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        "creating"
    );
    assert_eq!(
        runs::get(&ts.state.db, &promoted.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        "waiting"
    );
    assert!(backend::has_session(session["term_session"].as_str().unwrap()).await);
    assert_eq!(
        ts.client.post("/api/runs/clear", input).await.unwrap(),
        json!([])
    );
}

#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_launch_attempt_can_be_archived_then_removed_by_reserved_session_id() {
    let ts = TestServer::start().await;
    let run = reserve(&ts, "failed-attempt").await;
    assert!(runs::failed(&ts.state.db, &run.id, "capacity exhausted")
        .await
        .unwrap());

    let archived = ts
        .client
        .post(
            "/api/sessions/archive",
            json!({ "session": run.session_id }),
        )
        .await
        .unwrap();
    assert_eq!(archived["archived"], true);
    assert_eq!(archived["kind"], "launch_attempt");
    let cancelled = runs::get(&ts.state.db, &run.id).await.unwrap().unwrap();
    assert_eq!(cancelled.status, "cancelled");
    assert_eq!(cancelled.summary, "launch attempt archived by user");

    let removed = ts
        .client
        .post("/api/sessions/delete", json!({ "session": run.session_id }))
        .await
        .unwrap();
    assert_eq!(removed["deleted"], true);
    assert_eq!(removed["kind"], "launch_attempt");
    assert!(runs::get(&ts.state.db, &run.id).await.unwrap().is_none());
}

#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn archiving_a_creating_attempt_tears_down_its_reserved_runtime() {
    let ts = TestServer::start().await;
    let run = reserve(&ts, "creating-attempt").await;
    let term = format!("weaver-{}", run.session_id);
    backend::new_session(&term, ts.repo_path(), "sleep 60", &[], false, 0)
        .await
        .unwrap();
    assert!(backend::has_session(&term).await);

    ts.client
        .post(
            "/api/sessions/archive",
            json!({ "session": run.session_id }),
        )
        .await
        .unwrap();
    wait_dead(&term).await;
    assert_eq!(
        runs::get(&ts.state.db, &run.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        "cancelled"
    );
}

#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn supervisor_reconciliation_removes_only_unowned_loom_resources() {
    let ts = TestServer::start().await;
    let active = reserve(&ts, "active-owner").await;
    let owned = format!("weaver-{}", active.session_id);
    let finished = ts
        .client
        .post(
            "/api/sessions/launch",
            json!({
                "goal": "finished but inspectable",
                "cwd": ts.cwd(),
                "agent": "shell"
            }),
        )
        .await
        .unwrap();
    let finished_id = finished["id"].as_str().unwrap();
    let finished_term = finished["term_session"].as_str().unwrap();
    crate::fixtures::wait_until_running(&ts, finished_id).await;
    ts.client
        .post(
            "/api/sessions/update",
            json!({ "session": finished_id, "status": "done" }),
        )
        .await
        .unwrap();
    let stray = "weaver-no-database-owner";
    let transient = "weaver-acp-prompt-active";
    let stale_transient = "weaver-acp-prompt-stale";
    let unrelated = "other-tapestry-user";
    let transient_lease = ts.state.acp.transient_sessions().lease(transient);
    for name in [&owned, stray, transient, stale_transient, unrelated] {
        backend::new_session(name, ts.repo_path(), "sleep 60", &[], false, 0)
            .await
            .unwrap();
    }

    let report = loom::session_manager::reconcile_supervisors(&ts.state.db, &ts.state.acp)
        .await
        .unwrap();
    assert_eq!(report.removed_agents, 2);
    wait_dead(stray).await;
    wait_dead(stale_transient).await;
    assert!(backend::has_session(&owned).await);
    assert!(
        backend::has_session(transient).await,
        "an in-flight one-shot ACP relay retains process-local ownership"
    );
    assert!(
        backend::has_session(finished_term).await,
        "rollout must preserve supervisors owned by inspectable terminal sessions"
    );
    assert!(backend::has_session(unrelated).await);

    sqlx::query("UPDATE automation_runs SET updated_at = '2000-01-01T00:00:00.000Z' WHERE id = ?")
        .bind(&active.id)
        .execute(&ts.state.db)
        .await
        .unwrap();
    loom::session_manager::reconcile_supervisors(&ts.state.db, &ts.state.acp)
        .await
        .unwrap();
    wait_dead(&owned).await;
    let expired = runs::get(&ts.state.db, &active.id).await.unwrap().unwrap();
    assert_eq!(expired.status, "failed");
    assert!(expired.summary.contains("provisioning timed out"));
    drop(transient_lease);
    loom::session_manager::reconcile_supervisors(&ts.state.db, &ts.state.acp)
        .await
        .unwrap();
    wait_dead(transient).await;
    ts.client
        .post("/api/sessions/delete", json!({ "session": finished_id }))
        .await
        .unwrap();
    backend::kill_session(unrelated).await.unwrap();
}

#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reconciliation_terminalizes_a_session_that_landed_after_cancellation() {
    let ts = TestServer::start().await;
    let run = reserve(&ts, "cancel-race").await;
    let session = ts
        .client
        .post(
            "/api/sessions/launch",
            json!({
                "goal": "late automation session",
                "cwd": ts.cwd(),
                "agent": "shell",
                "class": "automation"
            }),
        )
        .await
        .unwrap();
    let id = session["id"].as_str().unwrap();
    let term = session["term_session"].as_str().unwrap();
    sqlx::query("UPDATE sessions SET automation_run_id = ? WHERE id = ?")
        .bind(&run.id)
        .bind(id)
        .execute(&ts.state.db)
        .await
        .unwrap();
    sqlx::query("UPDATE automation_runs SET session_id = ? WHERE id = ?")
        .bind(id)
        .bind(&run.id)
        .execute(&ts.state.db)
        .await
        .unwrap();
    runs::cancel_for_session_with_summary(&ts.state.db, id, "launch attempt archived by user")
        .await
        .unwrap();

    let report = loom::session_manager::reconcile_supervisors(&ts.state.db, &ts.state.acp)
        .await
        .unwrap();
    assert_eq!(report.invalidated_sessions, 1);
    wait_dead(term).await;
    let view = ts
        .client
        .post("/api/sessions/get", json!({ "session": id }))
        .await
        .unwrap();
    assert_eq!(view["status"], "error");

    ts.client
        .post("/api/sessions/delete", json!({ "session": id }))
        .await
        .unwrap();
}

#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn admin_inventory_can_see_and_remove_managed_sessions() {
    let ts = TestServer::start().await;
    let session = ts
        .client
        .post(
            "/api/sessions/launch",
            json!({
                "goal": "managed inventory",
                "cwd": ts.cwd(),
                "agent": "shell",
                "class": "automation"
            }),
        )
        .await
        .unwrap();
    let id = session["id"].as_str().unwrap();
    sqlx::query("UPDATE sessions SET managed_by = 'watch-test' WHERE id = ?")
        .bind(id)
        .execute(&ts.state.db)
        .await
        .unwrap();

    // `managed` is the operator escape hatch, off unless asked for: a warm
    // session an engine owns is invisible to an ordinary listing even with
    // automation and history widened all the way open.
    let ordinary = ts
        .client
        .post(
            "/api/sessions/list",
            json!({ "automation": true, "history": true }),
        )
        .await
        .unwrap();
    assert!(ordinary.as_array().unwrap().is_empty());

    let admin = ts
        .client
        .post(
            "/api/sessions/list",
            json!({ "automation": true, "history": true, "managed": true }),
        )
        .await
        .unwrap();
    assert_eq!(admin.as_array().unwrap().len(), 1);
    assert_eq!(admin[0]["id"], id);

    ts.client
        .post("/api/sessions/delete", json!({ "session": id }))
        .await
        .unwrap();
}

#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_recorded_session_state_can_be_archived_and_removed() {
    let ts = TestServer::start().await;
    for status in ["created", "running", "orphaned", "done", "error"] {
        let session = ts
            .client
            .post(
                "/api/sessions/launch",
                json!({
                    "goal": format!("archive {status}"),
                    "name": format!("archive-{status}"),
                    "cwd": ts.cwd(),
                    "agent": "shell"
                }),
            )
            .await
            .unwrap();
        let id = session["id"].as_str().unwrap();
        crate::fixtures::wait_until_running(&ts, id).await;
        ts.client
            .post(
                "/api/sessions/update",
                json!({ "session": id, "status": status }),
            )
            .await
            .unwrap();

        let archived = ts
            .client
            .post("/api/sessions/archive", json!({ "session": id }))
            .await
            .unwrap();
        assert_eq!(archived["archived"], true, "could not archive {status}");
        let view = ts
            .client
            .post("/api/sessions/get", json!({ "session": id }))
            .await
            .unwrap();
        assert_eq!(view["status"], "archived");

        // Archive is idempotent and remove remains available afterwards.
        ts.client
            .post("/api/sessions/archive", json!({ "session": id }))
            .await
            .unwrap();
        ts.client
            .post("/api/sessions/delete", json!({ "session": id }))
            .await
            .unwrap();
    }
}

/// A `launching` row whose provisioning task died with the server (or whose
/// rows predate a restart) is settled as an unrecoverable error by the
/// monitor once the launching grace passes — there is no runtime to adopt, so
/// marking it orphaned would only mislead.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_abandoned_launch_settles_as_an_error() {
    let ts = TestServer::start().await;
    let branch =
        weaver_core::branch::upsert(&ts.state.db, &ts.cwd(), "weaver/stuck-launch", "main")
            .await
            .unwrap();
    let id = "stuck-launch";
    loom::session::insert(
        &ts.state.db,
        &loom::session::NewSession {
            id: id.to_string(),
            branch_id: branch.id.clone(),
            work_dir: ts.cwd(),
            term_session: format!("weaver-{id}"),
            agent_kind: "shell".to_string(),
            model: String::new(),
            effort: String::new(),
            status: "launching".to_string(),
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
    crate::fixtures::age_past_launching_grace(&ts.state.db, id).await;

    // The monitor sweep runs on its 1.5s tick; poll for the settled row.
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    loop {
        let view = ts
            .client
            .post("/api/sessions/get", json!({ "session": id }))
            .await
            .unwrap();
        if view["status"] == "error" {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the abandoned launch was never settled: {}",
            view["status"]
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

/// The same past-grace row is left alone while its provisioning task is
/// registered as live in this process: the sweep is crash recovery, and a
/// launch that is merely slow — a long clone, a slow handshake — must not be
/// declared dead by its own grace expiring. Once the liveness entry goes, the
/// row settles normally.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_live_launch_past_grace_is_not_settled_as_abandoned() {
    let ts = TestServer::start().await;
    let branch = weaver_core::branch::upsert(&ts.state.db, &ts.cwd(), "weaver/slow-launch", "main")
        .await
        .unwrap();
    let id = "slow-launch";
    loom::session::insert(
        &ts.state.db,
        &loom::session::NewSession {
            id: id.to_string(),
            branch_id: branch.id.clone(),
            work_dir: ts.cwd(),
            term_session: format!("weaver-{id}"),
            agent_kind: "shell".to_string(),
            model: String::new(),
            effort: String::new(),
            status: "launching".to_string(),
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
    crate::fixtures::age_past_launching_grace(&ts.state.db, id).await;
    ts.state.live_launches.insert(id).await;

    // Several monitor ticks pass without the row being touched.
    tokio::time::sleep(Duration::from_secs(5)).await;
    let view = ts
        .client
        .post("/api/sessions/get", json!({ "session": id }))
        .await
        .unwrap();
    assert_eq!(
        view["status"], "launching",
        "a live provisioning must not be settled by the sweep"
    );

    // The entry gone, the sweep recovers the row as before.
    ts.state.live_launches.remove(id).await;
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    loop {
        let view = ts
            .client
            .post("/api/sessions/get", json!({ "session": id }))
            .await
            .unwrap();
        if view["status"] == "error" {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the launch was never settled after its task entry went away: {}",
            view["status"]
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}
