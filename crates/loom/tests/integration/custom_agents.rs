//! Custom agents over HTTP: the `agents.custom.*` CRUD operations, how the
//! definitions merge into `agents.list`, and launching a session with one.

use std::path::Path;

use serde_json::json;
use serial_test::serial;

use crate::fixtures::TestServer;

/// Find an agent by kind in the `agents.list` picker list.
fn find<'a>(agents: &'a serde_json::Value, kind: &str) -> Option<&'a serde_json::Value> {
    agents
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["kind"] == kind)
}

#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agents_list_merges_builtins_and_custom() {
    let ts = TestServer::start().await;
    let client = &ts.client;

    let res = client.post("/api/agents/list", json!({})).await.unwrap();
    let agents = &res["agents"];
    // Builtins are present and flagged as such.
    let claude = find(agents, "claude").expect("claude is builtin");
    assert_eq!(claude["builtin"], true);
    assert!(find(agents, "codex").is_some(), "codex is builtin");
    let antigravity = find(agents, "antigravity").expect("antigravity is builtin");
    assert_eq!(antigravity["builtin"], true);
    assert_eq!(antigravity["protocol"], "acp");
    let models = antigravity["models"].as_array().unwrap();
    for id in ["gemini-4-neon", "gemini-4-carbon"] {
        assert!(models.iter().any(|model| model["id"] == id));
    }
    // The fixture seeds "shell" as a custom agent, so it shows up as non-builtin.
    let shell = find(agents, "shell").expect("fixture seeds a custom shell agent");
    assert_eq!(shell["builtin"], false);
    // The full custom definitions ride alongside the picker list.
    let custom = res["custom"].as_array().unwrap();
    assert!(custom.iter().any(|a| a["name"] == "shell"));
}

#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn catalog_refresh_reports_whether_it_started() {
    let ts = TestServer::start().await;
    let client = &ts.client;

    // The fixture disables catalogue probing, so a valid request is accepted and
    // reports that no probe was started rather than claiming one runs.
    let res = client
        .post(
            "/api/agents/catalog/refresh",
            json!({ "harness": "cursor-agent" }),
        )
        .await
        .expect("catalog refresh");
    assert_eq!(res["started"], false);
}

#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn catalog_refresh_rejects_an_unknown_harness() {
    let ts = TestServer::start().await;
    let client = &ts.client;

    // A typo would otherwise queue a probe of a harness that cannot exist and
    // report success, which reads like a completed refresh.
    let err = client
        .post(
            "/api/agents/catalog/refresh",
            json!({ "harness": "curser-agent" }),
        )
        .await
        .expect_err("an unknown harness is rejected");
    let message = err.to_string();
    assert!(
        message.contains("unknown harness 'curser-agent'"),
        "unexpected error: {message}"
    );
    assert!(
        message.contains("cursor-agent"),
        "unexpected error: {message}"
    );
}

#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn custom_agent_crud_and_validation() {
    let ts = TestServer::start().await;
    let client = &ts.client;

    // Create one. The reply is the refreshed custom list.
    let res = client
        .post(
            "/api/agents/custom/create",
            json!({
                "name": "aider",
                "label": "Aider",
                "setup": "echo hooks",
                "launch": "aider --message",
                "resume": "aider --continue",
                "reports_status": false,
            }),
        )
        .await
        .unwrap();
    let custom = res["custom"].as_array().unwrap();
    let aider = custom.iter().find(|a| a["name"] == "aider").unwrap();
    assert_eq!(aider["label"], "Aider");
    assert_eq!(aider["launch"], "aider --message");

    // It now appears in the merged picker list as a non-builtin.
    let list = client.post("/api/agents/list", json!({})).await.unwrap();
    let picked = find(&list["agents"], "aider").expect("custom agent in picker");
    assert_eq!(picked["builtin"], false);
    assert_eq!(picked["label"], "Aider");

    // A reserved builtin name is rejected.
    assert!(
        client
            .post(
                "/api/agents/custom/create",
                json!({ "name": "claude", "label": "X", "launch": "x" })
            )
            .await
            .is_err(),
        "a builtin name must be rejected"
    );
    // A malformed slug is rejected.
    assert!(
        client
            .post(
                "/api/agents/custom/create",
                json!({ "name": "has space", "label": "X", "launch": "x" })
            )
            .await
            .is_err(),
        "a non-slug name must be rejected"
    );
    // A missing label is rejected (a command-less agent is fine — it's a bare
    // shell — but it still needs a label).
    assert!(
        client
            .post("/api/agents/custom/create", json!({ "name": "empty" }))
            .await
            .is_err(),
        "a label-less agent must be rejected"
    );
    // A duplicate name is a conflict.
    assert!(
        client
            .post(
                "/api/agents/custom/create",
                json!({ "name": "aider", "label": "Dup", "launch": "x" })
            )
            .await
            .is_err(),
        "a duplicate name must be rejected"
    );

    // Update it in place (the name is immutable).
    let res = client
        .post(
            "/api/agents/custom/update",
            json!({
                "name": "aider",
                "label": "Aider v2",
                "setup": "",
                "launch": "aider",
                "resume": "",
                "reports_status": true,
            }),
        )
        .await
        .unwrap();
    let aider = res["custom"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["name"] == "aider")
        .unwrap();
    assert_eq!(aider["label"], "Aider v2");
    assert_eq!(aider["reports_status"], true);

    // Updating an unknown (or builtin) name is a 404.
    assert!(
        client
            .post(
                "/api/agents/custom/update",
                json!({ "name": "claude", "label": "X", "launch": "x" })
            )
            .await
            .is_err(),
        "updating a builtin name must fail"
    );

    // Delete it; it leaves the list. Deleting again is a no-op.
    let res = client
        .post("/api/agents/custom/delete", json!({ "name": "aider" }))
        .await
        .unwrap();
    assert!(
        !res["custom"]
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a["name"] == "aider"),
        "aider is gone after delete"
    );
    assert!(
        client
            .post("/api/agents/custom/delete", json!({ "name": "aider" }))
            .await
            .is_ok(),
        "deleting an absent agent is a no-op"
    );
}

#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn launch_a_session_with_a_custom_agent() {
    let ts = TestServer::start().await;
    let client = &ts.client;

    // A custom agent whose launch command is a real, harmless binary, so the
    // launch script runs cleanly and the session comes up.
    client
        .post(
            "/api/agents/custom/create",
            json!({ "name": "noop", "label": "Noop", "launch": "true", "reports_status": false }),
        )
        .await
        .unwrap();

    let session = client
        .post(
            "/api/sessions/launch",
            json!({ "goal": "hi", "cwd": ts.cwd(), "agent": "noop" }),
        )
        .await
        .unwrap();
    assert_eq!(session["agent_kind"], "noop");
    // A hookless custom agent comes up live once provisioning finishes — the
    // launch request itself returns while the session is still `launching`.
    let session = crate::fixtures::wait_until_running(&ts, session["id"].as_str().unwrap()).await;
    assert_eq!(session["status"], "running");

    // Unknown agents and the retired concierge role are rejected.
    for agent in ["ghost", "concierge"] {
        assert!(
            client
                .post(
                    "/api/sessions/launch",
                    json!({ "goal": "hi", "cwd": ts.cwd(), "agent": agent }),
                )
                .await
                .is_err(),
            "agent '{agent}' must be rejected at create time"
        );
    }
}

/// A canonical launch executes exactly the reviewed custom-agent snapshot it
/// accepted: the agent row captured at resolution rides through provisioning,
/// so registry state at agent-start time cannot change the command a
/// reviewed launch runs.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn canonical_launch_executes_the_reviewed_custom_agent_snapshot() {
    let ts = TestServer::start().await;
    ts.client
        .post(
            "/api/agents/custom/create",
            json!({
                "name": "snapshot-agent",
                "label": "Snapshot agent",
                "launch": "printf old > resolved-agent.txt",
                "reports_status": false
            }),
        )
        .await
        .unwrap();
    let selection = json!({
        "profile": "default",
        "overrides": { "agent": "snapshot-agent" }
    });
    let preview = ts
        .client
        .post(
            "/api/sessions/launches/resolve",
            json!({ "selection": selection }),
        )
        .await
        .unwrap();

    let response = ts
        .client
        .post(
            "/api/sessions/launch",
            json!({
                "cwd": ts.cwd(),
                "goal": "run the reviewed command",
                "selection": selection,
                "expected_profile_revision": preview["profile_revision"].as_i64().unwrap(),
                "expected_resolver_revision": preview["resolver_revision"].as_str().unwrap()
            }),
        )
        .await
        .unwrap();
    let session: serde_json::Value = response;
    let marker = Path::new(session["work_dir"].as_str().unwrap()).join("resolved-agent.txt");
    let mut executed = None;
    for _ in 0..50 {
        if let Ok(value) = tokio::fs::read_to_string(&marker).await {
            executed = Some(value);
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert_eq!(executed.as_deref(), Some("old"));
    ts.client
        .post(
            "/api/sessions/delete",
            json!({ "session": session["id"].as_str().unwrap() }),
        )
        .await
        .unwrap();
}

/// A registry edit racing a launch no longer queues behind it: the request
/// half releases the resolver gate before it waits on the repo gate, so the
/// edit lands immediately — and the launch, whose accepted resolver revision
/// no longer matches the registry, fails onto its session row instead of
/// executing an agent generation nobody previewed.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_registry_edit_racing_a_launch_fails_it_onto_the_row_instead_of_queueing() {
    let ts = TestServer::start().await;
    ts.client
        .post(
            "/api/agents/custom/create",
            json!({
                "name": "snapshot-agent",
                "label": "Snapshot agent",
                "launch": "printf old > resolved-agent.txt",
                "reports_status": false
            }),
        )
        .await
        .unwrap();
    let selection = json!({
        "profile": "default",
        "overrides": { "agent": "snapshot-agent" }
    });
    let preview = ts
        .client
        .post(
            "/api/sessions/launches/resolve",
            json!({ "selection": selection }),
        )
        .await
        .unwrap();

    let repo = ts.repo_path().canonicalize().unwrap();
    let permit = ts.state.launch_gate.acquire(&repo).await;
    let create_url = format!("http://{}/api/sessions/launch", ts.addr);
    let cwd = ts.cwd();
    let profile_revision = preview["profile_revision"].as_i64().unwrap();
    let resolver_revision = preview["resolver_revision"].as_str().unwrap().to_string();
    let creating = tokio::spawn(async move {
        reqwest::Client::new()
            .post(create_url)
            .json(&json!({
                "cwd": cwd,
                "goal": "run the reviewed command",
                "selection": selection,
                "expected_profile_revision": profile_revision,
                "expected_resolver_revision": resolver_revision
            }))
            .send()
            .await
            .unwrap()
    });
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert!(
        !creating.is_finished(),
        "launch should retain its resolved snapshot while waiting for the repo"
    );

    let update_url = format!("http://{}/api/agents/custom/update", ts.addr);
    let updating = tokio::spawn(async move {
        reqwest::Client::new()
            .post(update_url)
            .json(&json!({
                "name": "snapshot-agent",
                "label": "Snapshot agent",
                "launch": "printf new > resolved-agent.txt",
                "reports_status": false
            }))
            .send()
            .await
            .unwrap()
    });
    // The resolver gate is free while the launch queues on the repo gate, so
    // the registry edit completes without waiting for the launch.
    assert!(
        tokio::time::timeout(std::time::Duration::from_secs(2), updating)
            .await
            .expect("a registry edit must not queue behind a launch waiting on the repo gate")
            .unwrap()
            .status()
            .is_success()
    );
    drop(permit);

    let response = tokio::time::timeout(std::time::Duration::from_secs(10), creating)
        .await
        .unwrap()
        .unwrap();
    let status = response.status();
    let body = response.text().await.unwrap();
    assert!(status.is_success(), "canonical launch failed: {body}");
    let session: serde_json::Value = serde_json::from_str(&body).unwrap();
    let id = session["id"].as_str().unwrap().to_string();
    // The provisioning task notices the accepted revision no longer stands
    // and settles the row as a recoverable error instead of running anything.
    let settled = crate::fixtures::wait_until_settled(&ts, &id).await;
    assert_eq!(settled["status"], "error");
    let marker = Path::new(session["work_dir"].as_str().unwrap()).join("resolved-agent.txt");
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    assert!(
        !marker.exists(),
        "the drifted launch must not execute any agent command"
    );
    ts.client
        .post("/api/sessions/delete", json!({ "session": id }))
        .await
        .unwrap();
}

/// A model, effort, fast and mode the picker offers for one harness have to
/// survive the whole path: the `agents.list` catalogue, a profile save, and the
/// launch resolver. Each tier used to validate against a different list.
#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_catalogued_model_effort_and_mode_save_and_resolve() {
    let ts = TestServer::start().await;
    let client = &ts.client;

    // Seed what a probe would have written: a Codex model outside the static
    // list, carrying per-model effort and fast choices.
    sqlx::query(
        "INSERT INTO harness_model_catalog
            (harness, model_id, label, options_json, adapter_version,
             credential_fingerprint, fetched_at)
         VALUES ('codex', 'gpt-7-nova', 'GPT-7 Nova', ?, '9.9.9', 'fp', '2026-01-01T00:00:00Z')",
    )
    .bind(
        json!([
            { "id": "model", "category": "model", "currentValue": "gpt-7-nova" },
            { "id": "reasoning", "category": "thought_level", "options": [
                { "value": "high", "name": "High" }
            ] },
            { "id": "fast-mode", "category": "model_config", "type": "boolean" }
        ])
        .to_string(),
    )
    .execute(&ts.state.db)
    .await
    .unwrap();

    // The picker now serves that model with its scoped choices.
    let agents = client.post("/api/agents/list", json!({})).await.unwrap();
    let codex = find(&agents["agents"], "codex").expect("codex is builtin");
    let nova = codex["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["id"] == "gpt-7-nova")
        .expect("the catalogued model reaches the picker");
    assert_eq!(nova["efforts"][0]["id"], "high");
    assert_eq!(nova["fast"][0]["id"], "true");
    // Modes travel with the harness, so the picker offers only what it honours.
    assert!(codex["modes"]
        .as_array()
        .unwrap()
        .iter()
        .any(|m| m == "plan"));

    // Saving a profile that selects it must not reject the id.
    let saved = client
        .post(
            "/api/profiles/create",
            json!({
                "name": "novel",
                "agent_kind": "codex",
                "model": "gpt-7-nova",
                "effort": "high",
                "fast": "true",
                "mode": "plan",
                "protocol": "acp",
                "ambient_allowlist": [],
                "github_repositories": []
            }),
        )
        .await
        .unwrap();
    assert_eq!(saved["model"], "gpt-7-nova");
    assert_eq!(saved["mode"], "plan");

    // And the launch resolver reaches the same conclusion.
    let resolved = client
        .post(
            "/api/sessions/launches/resolve",
            json!({ "selection": { "profile": "novel" } }),
        )
        .await
        .unwrap();
    assert_eq!(resolved["model"], "gpt-7-nova");
    assert_eq!(resolved["effort"], "high");
    assert_eq!(resolved["fast"], "true");
    assert_eq!(resolved["mode"], "plan");

    // A model the catalogue does not list is still rejected.
    let err = client
        .post(
            "/api/profiles/create",
            json!({
                "name": "unknown-model",
                "agent_kind": "codex",
                "model": "gpt-99-imaginary",
                "protocol": "acp",
                "ambient_allowlist": [],
                "github_repositories": []
            }),
        )
        .await
        .expect_err("an unknown model is rejected");
    assert!(
        err.to_string().contains("unknown model 'gpt-99-imaginary'"),
        "unexpected error: {err}"
    );

    // A posture the harness cannot express is rejected too, rather than saved
    // and then silently ignored by the launch.
    let err = client
        .post(
            "/api/profiles/create",
            json!({
                "name": "bad-mode",
                "agent_kind": "opencode",
                "mode": "bypassPermissions",
                "protocol": "acp",
                "ambient_allowlist": [],
                "github_repositories": []
            }),
        )
        .await
        .expect_err("opencode has no bypass posture");
    assert!(
        err.to_string().contains("has no 'bypassPermissions' mode"),
        "unexpected error: {err}"
    );
}
