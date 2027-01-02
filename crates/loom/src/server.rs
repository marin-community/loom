//! Server bootstrap: opens the database, spawns background tasks, and serves
//! the axum app.

use std::net::SocketAddr;
use std::path::PathBuf;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tokio::net::TcpListener;

use crate::events::EventBus;
use crate::session as session_mod;
use crate::AppState;
use crate::Ctx;
use crate::{backend, config, db, github, monitor, runner, session_manager, watch, web};
use weaver_core::branch as branch_mod;
use weaver_core::watch as watch_store;

const ACP_REPAIR_INTERVAL: std::time::Duration = std::time::Duration::from_millis(1500);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ServerState {
    pub pid: u32,
    pub addr: String,
    pub started_at: String,
}

pub fn state_path() -> PathBuf {
    db::weaver_home().join("loom.json")
}

pub fn read_state() -> Option<ServerState> {
    let text = std::fs::read_to_string(state_path()).ok()?;
    serde_json::from_str(&text).ok()
}

/// Remove the state file on shutdown, but only if it still describes *this*
/// process.
///
/// A restart overlaps two servers on the same port: `loom server stop` drops the old
/// listener (freeing the port) the instant it signals shutdown, but the old
/// process keeps running until its in-flight connections drain — and the
/// dashboard's SSE/terminal streams can hold those open for a long time. In
/// that window the new server binds the freed port and writes its own
/// `loom.json`. If the departing server then deleted the file unconditionally
/// it would wipe the *successor's* state, leaving a live server with no state
/// file — exactly the "loom is running but loom.json is missing" failure on the
/// next `loom server restart`. So we only remove the file when the pid on disk is
/// still ours; otherwise a newer server owns it and we leave it be.
fn remove_state_if_ours(path: &std::path::Path, my_pid: u32) {
    let owner = std::fs::read_to_string(path)
        .ok()
        .and_then(|t| serde_json::from_str::<ServerState>(&t).ok())
        .map(|s| s.pid);
    match owner {
        Some(pid) if pid == my_pid => {
            let _ = std::fs::remove_file(path);
        }
        Some(pid) => {
            tracing::info!(
                owner = pid,
                "leaving loom.json in place — a newer server owns it"
            );
        }
        None => {}
    }
}

/// Refuse to launch a locked-out instance. With an empty operator allowlist no
/// one could ever sign in, so a daemon in that state is a misconfiguration, not
/// a valid deploy. `seed_owner` has already run (inside `db::connect` →
/// `migrate_loom`), so a set `LOOM_OWNER_GITHUB` satisfies this; otherwise the
/// operator runs `loom setup` or sets the env and restarts. Seeding re-runs on
/// every boot, so recovery never needs a fresh database — this guard turns a
/// silently-locked-out instance into a clear, actionable startup error.
pub async fn ensure_bootstrap_operator(db: &db::Db) -> Result<()> {
    if crate::auth::primary_user(db).await?.is_none() {
        anyhow::bail!(
            "refusing to start: no operator is configured, so no one could sign in. Run \
             `loom setup`, or set LOOM_OWNER_GITHUB and restart — seeding re-runs on every \
             boot, so the owner user is created automatically once it is set."
        );
    }
    Ok(())
}

pub async fn run(addr: &str) -> Result<()> {
    let socket: SocketAddr = addr
        .parse()
        .with_context(|| format!("invalid bind address '{addr}'"))?;
    let db = db::connect(&db::default_db_path()).await?;
    ensure_bootstrap_operator(&db).await?;
    runner::validate().await?;

    // The Opencode credential payload is a boot input. Take it out of the
    // process environment before any task or child process can inherit it;
    // provisioning receives the value explicitly (and `serve`'s own read of
    // the now-empty environment imports nothing — the gate already did).
    let opencode_credentials = std::env::var(crate::catalog::CREDENTIALS_ENV).ok();
    std::env::remove_var(crate::catalog::CREDENTIALS_ENV);

    // First boot on an empty catalogue: probe every installed harness before
    // the port opens, so a first visit renders a populated model picker. The
    // bind below is deliberately delayed until this returns (or its 60s cap
    // falls through with a warning; the probes finish in the background).
    crate::catalog::first_boot_gate(&db, opencode_credentials).await;

    let listener = TcpListener::bind(socket).await.map_err(|e| {
        tracing::error!(addr = %socket, error = %e, "failed to bind listener");
        anyhow::Error::new(e).context(format!("binding {socket}"))
    })?;
    let actual = listener.local_addr()?;
    tracing::debug!(addr = %actual, "listener bound");

    let trigger = crate::github_trigger::GithubTrigger::production(db.clone());
    let state = AppState {
        ctx: Ctx {
            db,
            bus: EventBus::new(),
            addr: actual.to_string(),
        },
        ide: std::sync::Arc::new(crate::ide::IdeManager::new(crate::ide::ide_home())),
        trigger,
        acp: crate::acp::AcpRegistry::new(),
        launch_gate: crate::launch_gate::RepoLaunchGate::default(),
    };

    let server_state = ServerState {
        pid: std::process::id(),
        addr: actual.to_string(),
        started_at: db::now_iso(),
    };
    let path = state_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).ok();
    }
    match serde_json::to_string_pretty(&server_state) {
        Ok(json) => {
            if let Err(e) = std::fs::write(&path, json) {
                tracing::warn!("could not write server state file: {e}");
            }
        }
        Err(e) => tracing::warn!("could not serialize server state: {e}"),
    }

    let result = serve(state, listener).await;

    remove_state_if_ours(&path, std::process::id());
    match &result {
        Ok(()) => tracing::info!("loom stopped"),
        Err(e) => tracing::error!(error = %e, "loom stopped with error"),
    }
    result
}

/// Restore the Loom-side driver for every live ACP relay that currently lacks
/// one. Startup calls this once, and the active server repeats it in the
/// background so a transport disconnect cannot leave a durable session row in
/// a permanently undriveable state.
///
/// The relay remains the runtime authority: a missing relay is left for the
/// monitor to mark orphaned, while a surviving relay is re-subscribed from the
/// persisted ACK cursor.
pub async fn repair_acp_sessions(state: &AppState) {
    let sessions = match session_mod::list_active_liveness(&state.db).await {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!("acp repair: listing sessions failed: {e}");
            return;
        }
    };
    for session in sessions {
        if session.protocol != "acp" {
            continue;
        }
        // Deliberate dormancy is outside repair's remit. A suspended row whose
        // relay survived a warned-about kill keeps its dormant label — `wake`
        // owns reviving it (and settles it, if a driver is somehow already
        // live) — and attaching here would put the memory back while the row
        // still reads suspended. A row mid-transition is owned by whatever
        // claimed it; attaching under a suspending wake would race its kill.
        if session_mod::is_suspended(&session.status) || session.lifecycle_transition.is_some() {
            continue;
        }
        if state.acp.is_live(&session.id) {
            continue;
        }
        if !backend::has_session(&session.term_session).await {
            continue; // dead relay — the monitor will mark it orphaned.
        }
        match crate::acp::attach(&state.acp_ctx(), &session.id).await {
            Ok(()) => {
                // Settle the row from its *post-attach* state, never from the
                // snapshot above: a driver this attach evicted can mark the
                // session orphaned while the attach is still in flight.
                crate::lifecycle::settle_reattached_session(state, &session.id, &session.branch_id)
                    .await;
                tracing::info!("acp repair: re-attached session {}", session.id);
            }
            Err(e) => tracing::warn!(
                "acp repair: could not re-attach session {}: {e}",
                session.id
            ),
        }
    }
}

/// Keep repairing live relays only while this process owns `loom.json`.
///
/// `loom server restart` deliberately overlaps the draining old process with
/// its replacement. Without the ownership fence, both generations could notice
/// the other's evicted ACP subscription and repeatedly steal Tapestry's
/// single-subscriber relay from one another.
async fn repair_acp_sessions_loop(state: AppState) {
    let my_pid = std::process::id();
    let mut interval = tokio::time::interval(ACP_REPAIR_INTERVAL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // Startup already performed the first repair pass.
    interval.tick().await;
    loop {
        interval.tick().await;
        if read_state().map(|owner| owner.pid) != Some(my_pid) {
            tracing::info!("acp repair loop stopped because a newer server owns loom.json");
            return;
        }
        repair_acp_sessions(&state).await;
    }
}

/// Complete teardown and reattach surviving relays before the first HTTP request.
/// Return the sessions that must start a new runtime, with interrupted work first.
pub async fn prepare_startup_adoptions(state: &AppState) -> Result<Vec<String>> {
    let mut pending = crate::lifecycle::prepare_interrupted_transitions(state).await?;

    // Detached supervisors outlive this control process. Before reattaching or
    // adopting anything, remove only Loom-namespaced runtimes that have no
    // durable session/active-reservation owner. This is the inverse of the
    // monitor's missing-supervisor -> orphaned transition.
    match session_manager::reconcile_supervisors(&state.db, &state.acp).await {
        Ok(report) if !report.warnings.is_empty() => tracing::warn!(
            warnings = report.warnings.len(),
            "session resource reconciliation completed with warnings"
        ),
        Ok(_) => {}
        Err(error) => tracing::warn!(%error, "initial session resource reconciliation failed"),
    }

    repair_acp_sessions(state).await;
    if config::get_bool(&state.db, "server.auto_adopt", config::DEFAULT_AUTO_ADOPT).await {
        for session in session_mod::list(&state.db).await? {
            if session.managed_by.is_none() && needs_respawn(&session).await {
                pending.push(session.id);
            }
        }
    }
    if config::get_bool(
        &state.db,
        "watch.adopt_warm",
        config::DEFAULT_WATCH_ADOPT_WARM,
    )
    .await
    {
        pending.extend(prepare_managed_sessions(state).await?);
    }

    // A callback from the first agent can delay every subsequent adoption.
    // Invalidate all predecessor tokens before HTTP can accept one of them.
    for id in &pending {
        crate::auth::revoke_session_tokens(&state.db, id).await?;
    }
    Ok(pending)
}

async fn needs_respawn(session: &session_mod::Session) -> bool {
    session.lifecycle_transition.is_none()
        && !session_mod::is_terminal(&session.status)
        && !session_mod::is_suspended(&session.status)
        && backend::supervisor_state(&session.term_session).await == backend::SupervisorState::Gone
}

/// A warm session keeps its watch identity across restarts. Archive it only
/// when its owner is gone. A failed read leaves it for the next restart.
async fn prepare_managed_sessions(state: &AppState) -> Result<Vec<String>> {
    let mut pending = Vec::new();
    for session in session_mod::list_managed(&state.db).await? {
        let Some(owner_id) = session.managed_by.as_deref() else {
            continue;
        };
        match watch_store::get(&state.db, owner_id).await {
            Ok(Some(_)) => {
                if needs_respawn(&session).await {
                    pending.push(session.id);
                }
            }
            Ok(None) if !session_mod::is_terminal(&session.status) => {
                let Some(branch) = branch_mod::get(&state.db, &session.branch_id).await? else {
                    continue;
                };
                match crate::lifecycle::auto_archive(state, &session, &branch).await {
                    Ok(Some(_)) => {
                        tracing::info!(session = %session.id, "archived session without a watch")
                    }
                    Ok(None) => tracing::info!(session = %session.id, "automatic archive disabled"),
                    Err(error) => {
                        tracing::warn!(session = %session.id, %error, "warm-adopt: archive failed")
                    }
                }
            }
            Ok(None) => {}
            Err(error) => {
                tracing::warn!(session = %session.id, %error, "warm-adopt: could not read owner")
            }
        }
    }
    Ok(pending)
}

pub async fn serve(state: AppState, listener: TcpListener) -> Result<()> {
    // The Opencode credential payload is a boot input. Take it out of the
    // process environment before any task or child process can inherit it;
    // provisioning receives the value explicitly.
    let opencode_credentials = std::env::var(crate::catalog::CREDENTIALS_ENV).ok();
    std::env::remove_var(crate::catalog::CREDENTIALS_ENV);
    // Mint (or reuse) the machine-local token so loom's own same-host
    // subprocesses authenticate even when loopback trust is off. Best-effort:
    // a failure here must not stop the server coming up.
    match crate::auth::ensure_local_token(&state.db).await {
        Ok(_) => tracing::debug!("machine-local token ready"),
        Err(e) => tracing::warn!("could not prepare the machine-local token: {e}"),
    }
    let pending = prepare_startup_adoptions(&state).await?;
    let actual = listener.local_addr()?;
    tracing::info!(addr = %actual, pid = std::process::id(), "loom started");
    println!("loom listening on http://{actual}");
    // Discover each installed harness's models in the background. Serving and
    // launch never wait on this; the picker reads whatever rows already exist.
    weaver_core::spawn_boxed(Box::pin(crate::catalog::run(
        state.db.clone(),
        opencode_credentials,
    )));
    // HTTP must answer SessionStart during adoption. Delay retention and
    // periodic repair so neither can take a session from its startup owner.
    let startup = state.clone();
    weaver_core::spawn_boxed(Box::pin(async move {
        crate::lifecycle::adopt_sessions(&startup, pending).await;
        weaver_core::spawn_boxed(monitor::run(startup.clone()));
        repair_acp_sessions_loop(startup).await;
    }));
    weaver_core::spawn_boxed(Box::pin(reap_expired_github_authorizations(state.clone())));
    weaver_core::spawn_boxed(Box::pin(session_manager::run(
        state.db.clone(),
        state.acp.clone(),
    )));
    weaver_core::spawn_boxed(Box::pin(crate::review_delivery::run(state.clone())));
    // The GitHub poller is always spawned; it self-gates on the `github.poll`
    // setting and on `gh` being available, so it idles cheaply when GitHub
    // integration is off or unavailable.
    weaver_core::spawn_boxed(Box::pin(github::poll(state.clone())));
    weaver_core::spawn_boxed(Box::pin(web::github_rules::run(state.clone())));
    // The Watch engine (timer + dispatcher). Always spawned; it self-gates
    // on the `watch.enabled` master switch, which is on by default, so a
    // default loom runs it. Turning the switch off idles it cheaply.
    weaver_core::spawn_boxed(Box::pin(watch::run(state.clone())));
    weaver_core::spawn_boxed(Box::pin(crate::web::scheduled::run(state.clone())));
    // Retire embedded code-server instances that have gone idle.
    weaver_core::spawn_boxed(Box::pin(crate::ide::reap_loop(state.editor_state())));
    // The Slack Socket Mode client. Always spawned; it self-gates on token
    // presence and the `slack.enabled` switch, so an unconfigured loom idles
    // here cheaply.
    weaver_core::spawn_boxed(Box::pin(crate::slack::run(state.clone())));
    tracing::debug!(
        "background tasks spawned (monitor, ACP repair, startup adoption, authorization reaper, session reconciler, review delivery, github poll, watch, ide reaper, slack)"
    );
    // `into_make_service_with_connect_info` surfaces the peer `SocketAddr` to the
    // auth middleware, which uses it to recognise (and optionally trust) loopback.
    axum::serve(
        listener,
        web::router(state).into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal())
    .await?;
    Ok(())
}

async fn reap_expired_github_authorizations(state: AppState) {
    let mut interval = tokio::time::interval(std::time::Duration::from_secs(60));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        interval.tick().await;
        revalidate_github_authorizations_once(&state).await;
    }
}

/// Revalidate every organization authorization due within the next minute.
/// A non-active result expires the conditional lease and closes owned sessions.
pub async fn revalidate_github_authorizations_once(state: &AppState) {
    let authorizations = match crate::auth::github_organization_authorizations_due(&state.db).await
    {
        Ok(authorizations) => authorizations,
        Err(error) => {
            tracing::warn!(%error, "authorization reaper could not list users due for revalidation");
            return;
        }
    };
    for authorization in authorizations {
        let organizations = crate::auth::configured_github_organizations(&state.db).await;
        let membership = match (state.trigger.app(), organizations.as_ref()) {
            (Some(app), Ok(organizations)) => {
                app.active_organization_membership(organizations, authorization.github_user_id)
                    .await
            }
            (None, _) => Err(anyhow::anyhow!(
                "GitHub App is unavailable for organization revalidation"
            )),
            (_, Err(error)) => Err(anyhow::anyhow!(error.to_string())),
        };
        if let Ok(Some(membership)) = &membership {
            match crate::auth::renew_github_organization_authorization(
                &state.db,
                &authorization,
                &membership.github_login,
                &membership.organization,
            )
            .await
            {
                Ok(true) => continue,
                // A concurrent sign-in or manual conversion supersedes this
                // check and owns the current authorization state.
                Ok(false) => continue,
                Err(error) => tracing::warn!(
                    %error,
                    username = %authorization.username,
                    "authorization reaper could not renew confirmed membership"
                ),
            }
        } else if let Err(error) = &membership {
            tracing::warn!(
                %error,
                username = %authorization.username,
                "authorization reaper could not verify GitHub membership"
            );
        } else {
            tracing::info!(
                username = %authorization.username,
                "authorization reaper found inactive GitHub membership"
            );
        }

        match crate::auth::expire_github_organization_authorization(&state.db, &authorization).await
        {
            Ok(true) => {
                crate::lifecycle::close_sessions_created_by(state, &authorization.username).await;
            }
            Ok(false) => {}
            Err(error) => tracing::warn!(
                %error,
                username = %authorization.username,
                "authorization reaper could not expire failed membership check"
            ),
        }
    }
}

async fn shutdown_signal() {
    use tokio::signal::unix::{signal, SignalKind};

    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    let terminate = async {
        match signal(SignalKind::terminate()) {
            Ok(mut sig) => {
                sig.recv().await;
            }
            Err(e) => {
                tracing::warn!("could not install SIGTERM handler: {e}");
                std::future::pending::<()>().await;
            }
        }
    };

    tokio::select! {
        _ = ctrl_c => {}
        _ = terminate => {}
    }
    tracing::info!("shutdown signal received");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_state_roundtrips_through_json() {
        let state = ServerState {
            pid: 4242,
            addr: "127.0.0.1:7878".to_string(),
            started_at: "2026-05-20T12:00:00.000Z".to_string(),
        };
        let json = serde_json::to_string(&state).unwrap();
        let parsed: ServerState = serde_json::from_str(&json).unwrap();
        assert_eq!(state, parsed);
    }

    /// The boot guard: an empty operator allowlist is refused; a seeded operator
    /// passes. Deleting any env-seeded owner first keeps this independent of the
    /// ambient `LOOM_OWNER_GITHUB`.
    #[tokio::test]
    async fn ensure_bootstrap_operator_requires_a_user() {
        let db = db::connect_in_memory().await.unwrap();
        sqlx::query("DELETE FROM users").execute(&db).await.unwrap();
        assert!(
            ensure_bootstrap_operator(&db).await.is_err(),
            "no operator must refuse boot"
        );
        crate::auth::add_user(
            &db,
            "alice",
            Some("alice"),
            Some(101),
            None,
            crate::auth::UserRole::Admin,
        )
        .await
        .unwrap();
        assert!(
            ensure_bootstrap_operator(&db).await.is_ok(),
            "a seeded operator must allow boot"
        );
    }

    fn write_state(path: &std::path::Path, pid: u32) {
        let state = ServerState {
            pid,
            addr: "127.0.0.1:7878".to_string(),
            started_at: "2026-05-20T12:00:00.000Z".to_string(),
        };
        std::fs::write(path, serde_json::to_string(&state).unwrap()).unwrap();
    }

    #[test]
    fn shutdown_removes_only_our_own_state_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("loom.json");

        // Our own file is removed on shutdown.
        write_state(&path, 1000);
        remove_state_if_ours(&path, 1000);
        assert!(!path.exists(), "a server should remove its own state file");

        // A successor's file (different pid) is left untouched — this is the
        // restart race: the departing server must not wipe the new server's
        // loom.json.
        write_state(&path, 2000);
        remove_state_if_ours(&path, 1000);
        assert!(
            path.exists(),
            "a departing server must not delete a newer server's state file"
        );
        assert_eq!(read_state_at(&path).unwrap().pid, 2000);
    }

    #[test]
    fn shutdown_tolerates_a_missing_or_corrupt_state_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("loom.json");

        // Missing file: nothing to do, no panic.
        remove_state_if_ours(&path, 1000);

        // Corrupt file: left in place rather than blindly deleted.
        std::fs::write(&path, "not json").unwrap();
        remove_state_if_ours(&path, 1000);
        assert!(path.exists(), "an unparseable state file is left untouched");
    }

    fn read_state_at(path: &std::path::Path) -> Option<ServerState> {
        let text = std::fs::read_to_string(path).ok()?;
        serde_json::from_str(&text).ok()
    }
}
