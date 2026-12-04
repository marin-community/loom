//! Session lifecycle operations — archive, adopt, recovery, suspend/wake, and
//! warm-session creation.
//!
//! The callers that drive a session are mostly *not* requests — the monitor's
//! reaper, the GitHub merge path, the restart-time adopt sweep, the watch
//! engine — so the transitions live here rather than in the web layer.
//!
//! Errors are plain [`anyhow::Error`]. A refusal the *caller* could have
//! avoided carries a [`Refusal`] inside it, so the REST adapter can recover
//! the right status; anything else is a genuine 500.

use std::path::PathBuf;

use anyhow::{anyhow, Result};
use tokio::sync::oneshot;

/// Why a lifecycle operation refused, when the reason is the caller's to fix.
///
/// These transitions are driven from requests *and* from background work, so
/// they cannot speak in HTTP types. Attaching one of these to the error lets the
/// REST adapter recover the status while the reaper and the watch engine go on
/// logging a message like any other failure.
#[derive(Debug)]
pub enum Refusal {
    /// The session is not in a state that permits this — 409.
    Conflict(String),
    /// The request itself is not admissible — 400.
    Invalid(String),
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Conflict(m) | Self::Invalid(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for Refusal {}

use serde_json::{json, Value};

use crate::db::Db;
use crate::runtime::{
    configure_session_github_auth, layer_launch_environment, set_env, stamp_github_auth_mode,
};
use crate::session::{self as session_mod, NewSession, Session};
use crate::AppState;
use crate::{agent, backend, custom_agents, db, events, git, repo};
use weaver_api::{LaunchOverrides, LaunchSelection};
use weaver_core::branch as branch_mod;
use weaver_core::branch::{Branch, TitleProvenance};
use weaver_core::tags;
use weaver_core::watch::Watch;

pub async fn delete_session_row(st: &AppState, session_id: &str) -> Result<()> {
    if let Some(revision) = session_mod::delete(&st.db, session_id).await? {
        crate::session_layout::publish_invalidation(&st.db, &st.bus, revision).await;
    }
    Ok(())
}

/// Rebuild a session's launch environment and restore its Loom-owned GitHub
/// credential mode. User-configurable layers cannot supply GitHub credentials;
/// Loom overlays the session creator's stored PAT before selecting direct or
/// brokered App access. Loom's session token is rotated later.
pub async fn resume_environment(
    st: &AppState,
    session: &Session,
    repo_root: &std::path::Path,
) -> Vec<(String, String)> {
    let mut env = crate::runtime::launch_environment(
        &st.db,
        repo_root,
        &session.profile,
        session.policy_strict,
        session.policy_restricted,
    )
    .await;
    if session.policy_env_clear {
        let allowlist = serde_json::from_str::<Vec<String>>(&session.policy_ambient_allowlist)
            .unwrap_or_default();
        env = crate::profile::cleared_environment(env, &allowlist);
    }
    let github_repositories =
        serde_json::from_str::<Vec<String>>(&session.policy_github_repositories)
            .unwrap_or_default();
    let github_app = crate::runtime::app_for_allowlist(&github_repositories, st.trigger.app());
    configure_session_github_auth(
        &st.db,
        &mut env,
        session.created_by.as_deref(),
        &session.class,
        session.policy_restricted,
        github_app,
    )
    .await;
    env
}

pub async fn rotate_session_token(
    db: &Db,
    session: &Session,
    env: &mut Vec<(String, String)>,
) -> Result<()> {
    crate::auth::revoke_session_tokens(db, &session.id).await?;
    let token = crate::auth::create_session_token(
        db,
        crate::auth::session_token_owner(&session.creator_kind, session.created_by.as_deref()),
        &session.id,
        &session.branch_id,
    )
    .await?;
    set_env(env, "LOOM_TOKEN", token);
    set_env(env, "LOOM_SESSION_ID", session.id.clone());
    Ok(())
}

/// What an archive did beyond the root row: the teardown warnings and how
/// many descendants rode along.
#[derive(Debug, Clone, Default)]
pub struct ArchiveOutcome {
    pub warnings: Vec<String>,
    pub children_archived: usize,
}

impl ArchiveOutcome {
    /// Fold another outcome into this one — the root's teardown plus the
    /// sweep that followed it.
    fn merge(self, other: Self) -> Self {
        Self {
            warnings: [self.warnings, other.warnings].concat(),
            children_archived: self.children_archived + other.children_archived,
        }
    }
}

/// Resolve the caller's explicit children choice, defaulting to the
/// `session.archive_children` setting when the caller stayed silent. This is
/// the only place in the codebase that reads that setting.
async fn resolves_children(db: &Db, requested: Option<bool>) -> Result<bool> {
    match requested {
        Some(explicit) => Ok(explicit),
        None => Ok(crate::config::get_bool(db, "session.archive_children", false).await),
    }
}

/// The root's live descendants, snapshotted before it archives: a legacy
/// link names its parent by branch, and an archived row no longer holds the
/// branch. A read failure means no children are swept, reported as a warning
/// rather than a failed request.
async fn snapshot_descendants(st: &AppState, root_id: &str) -> (Vec<String>, Vec<String>) {
    match session_mod::live_descendant_ids(&st.db, root_id).await {
        Ok(ids) => (ids, Vec::new()),
        Err(error) => (
            Vec::new(),
            vec![format!("could not list the session's children: {error}")],
        ),
    }
}

/// One delegation-tree sweep over `descendants`: each live descendant in tree
/// order through the normal archive path, a refusal, failure, or unreadable
/// row becoming a warning on the returned outcome — the root's archive is
/// never failed by the sweep. When `respect_opt_out` is set, a child carrying
/// the `auto-archive: disabled` tag is skipped together with its whole
/// subtree. `list_warning` carries any failure from the pre-archive snapshot.
async fn sweep_children(
    st: &AppState,
    descendants: &[String],
    respect_opt_out: bool,
    list_warning: Vec<String>,
) -> ArchiveOutcome {
    let mut outcome = ArchiveOutcome {
        warnings: list_warning,
        children_archived: 0,
    };
    // The pre-order walk lists a child before its subtree, so an opted-out
    // child's descendants can be collected and skipped as they come up.
    let mut skipped: std::collections::HashSet<String> = Default::default();
    for child_id in descendants {
        if skipped.contains(child_id) {
            continue;
        }
        let child = match session_mod::get(&st.db, child_id).await {
            Ok(Some(found)) => found,
            Ok(None) => {
                outcome.warnings.push(format!(
                    "child session {child_id} was skipped: its session or branch row is missing"
                ));
                continue;
            }
            Err(error) => {
                outcome.warnings.push(format!(
                    "child session {child_id} was skipped: it could not be read: {error}"
                ));
                continue;
            }
        };
        if child.status == "archived" {
            continue;
        }
        match archive_one_detached(st, &child.id, respect_opt_out).await {
            Ok(Some(child_warnings)) => {
                outcome.children_archived += 1;
                outcome.warnings.extend(child_warnings);
            }
            Ok(None) => {
                // The opt-out was seen under the lock; take the subtree too.
                match session_mod::live_descendant_ids(&st.db, &child.id).await {
                    Ok(subtree) => {
                        skipped.extend(subtree);
                    }
                    Err(error) => outcome.warnings.push(format!(
                        "child session {} was skipped by its opt-out; its subtree could not be listed: {error}",
                        child.id
                    )),
                }
            }
            Err(error) => outcome
                .warnings
                .push(format!("child session {child_id} did not archive: {error}")),
        }
    }
    outcome
}

/// Archive from a retention/integration path unless this branch carries the
/// explicit `auto-archive: disabled` opt-out. The root's check and teardown
/// share the lifecycle lock, so setting the label before an automatic
/// operation acquires the lock reliably prevents that operation; manual
/// [`archive`] ignores it. When the setting says so, the root's live
/// descendants ride along — each honoring its own opt-out under the same
/// lock as its teardown, a skipped child taking its subtree.
pub async fn auto_archive(
    st: &AppState,
    session: &Session,
    _branch: &Branch,
) -> Result<Option<ArchiveOutcome>> {
    let sweep_wanted = resolves_children(&st.db, None).await?;
    let (descendants, list_warning) = if sweep_wanted {
        snapshot_descendants(st, &session.id).await
    } else {
        (Vec::new(), Vec::new())
    };
    let root_warnings = {
        let _lifecycle = crate::runtime::LIFECYCLE_LOCK.lock().await;
        let Some((current_session, current_branch)) =
            session_mod::with_branch(&st.db, &session.id).await?
        else {
            return Err(anyhow!("session not found"));
        };
        if tags::auto_archive_disabled(&st.db, &current_branch.id).await? {
            tracing::info!(
                session = %current_session.id,
                branch = %current_branch.id,
                "automatic archive skipped by auto-archive: disabled tag"
            );
            return Ok(None);
        }
        archive_locked(st, &current_session, &current_branch).await?
    };
    let root = ArchiveOutcome {
        warnings: root_warnings,
        children_archived: 0,
    };
    if !sweep_wanted {
        return Ok(Some(root));
    }
    Ok(Some(root.merge(
        sweep_children(st, &descendants, true, list_warning).await,
    )))
}

/// Manual archive entry point: the root, then its live descendants when the
/// caller asked or the `session.archive_children` setting says so — the
/// per-child opt-out is ignored. The whole operation, snapshot and sweep
/// included, runs detached so a dropped request cannot lose the children after
/// the root has already gone down.
pub async fn archive(
    st: &AppState,
    session: &Session,
    _branch: &Branch,
    children: Option<bool>,
) -> Result<ArchiveOutcome> {
    let st = st.clone();
    let session_id = session.id.clone();
    let (result_tx, result_rx) = oneshot::channel();
    weaver_core::spawn_boxed(Box::pin(async move {
        let result = async {
            let sweep_wanted = resolves_children(&st.db, children).await?;
            let (descendants, list_warning) = if sweep_wanted {
                snapshot_descendants(&st, &session_id).await
            } else {
                (Vec::new(), Vec::new())
            };
            // Manual archives never pass `respect_opt_out`, so the row is
            // always torn down.
            let root = ArchiveOutcome {
                warnings: archive_one_detached(&st, &session_id, false)
                    .await?
                    .unwrap_or_default(),
                children_archived: 0,
            };
            if !sweep_wanted {
                return Ok(root);
            }
            Ok(root.merge(sweep_children(&st, &descendants, false, list_warning).await))
        }
        .await;
        let _ = result_tx.send(result);
    }));
    result_rx
        .await
        .map_err(|_| anyhow!("archive task stopped before reporting its result"))?
}

/// Tear down exactly one session behind the lifecycle lock, in a server-owned
/// task because dropping an HTTP request future must not cancel teardown after
/// its durable transition has been recorded. When `respect_opt_out` is set and
/// the row carries the `auto-archive: disabled` tag — read under the same lock
/// as the teardown, so a tag set while this call waits on the lock is honored —
/// returns `None` without tearing anything down.
async fn archive_one_detached(
    st: &AppState,
    session_id: &str,
    respect_opt_out: bool,
) -> Result<Option<Vec<String>>> {
    let st = st.clone();
    let session_id = session_id.to_string();
    let (result_tx, result_rx) = oneshot::channel();
    weaver_core::spawn_boxed(Box::pin(async move {
        let result = async {
            let _lifecycle = crate::runtime::LIFECYCLE_LOCK.lock().await;
            let Some((current_session, current_branch)) =
                session_mod::with_branch(&st.db, &session_id).await?
            else {
                return Err(anyhow!("session not found"));
            };
            if respect_opt_out && tags::auto_archive_disabled(&st.db, &current_branch.id).await? {
                tracing::info!(
                    session = %current_session.id,
                    "automatic archive skipped by auto-archive: disabled tag"
                );
                return Ok(None);
            }
            archive_locked(&st, &current_session, &current_branch)
                .await
                .map(Some)
        }
        .await;
        let _ = result_tx.send(result);
    }));
    result_rx
        .await
        .map_err(|_| anyhow!("archive task stopped before reporting its result"))?
}

/// Close every active session owned by `username` after their access is
/// revoked. Failures are logged; organization-derived users are retried by the
/// periodic authorization reaper while their lease remains expired.
pub async fn close_sessions_created_by(st: &AppState, username: &str) {
    let sessions = match session_mod::list(&st.db).await {
        Ok(sessions) => sessions,
        Err(error) => {
            tracing::warn!(%error, username, "could not list sessions while closing user access");
            return;
        }
    };
    for session in sessions {
        if session.created_by.as_deref() != Some(username)
            || session_mod::is_terminal(&session.status)
        {
            continue;
        }
        let Some(branch) = (match branch_mod::get(&st.db, &session.branch_id).await {
            Ok(branch) => branch,
            Err(error) => {
                tracing::warn!(%error, username, session = %session.id, "could not load branch while closing user access");
                continue;
            }
        }) else {
            tracing::warn!(username, session = %session.id, "session had no branch while closing user access");
            continue;
        };
        // Revocation closes everything the user launched; child opt-outs are
        // intentionally not honored here.
        match archive(st, &session, &branch, None).await {
            Ok(outcome) if outcome.warnings.is_empty() => {
                tracing::info!(username, session = %session.id, "closed session after authorization expired");
            }
            Ok(outcome) => {
                tracing::warn!(username, session = %session.id, ?outcome.warnings, "closed session with warnings after authorization expired");
            }
            Err(error) => {
                tracing::warn!(%error, username, session = %session.id, "could not close session after authorization expired");
            }
        }
    }
}

pub fn require_no_transition(session: &Session) -> Result<()> {
    if let Some(transition) = session.lifecycle_transition.as_deref() {
        return Err(anyhow!(Refusal::Conflict(format!(
            "session is already {transition}; wait for that transition to finish"
        ))));
    }
    Ok(())
}

/// How long the external half of an archive gets before the row is committed
/// anyway. Well under [`TRANSITION_STALE_SECS`], so a slow teardown finishes as
/// itself rather than being taken over as abandoned.
const TEARDOWN_DEADLINE: std::time::Duration = std::time::Duration::from_secs(90);

/// How long a transition may sit before another operation may take it over.
/// Transitions are seconds of work: a marker older than this belongs to a
/// process that died mid-teardown — a killed server, or a session container
/// that hosted the operation tearing down its own supervisor.
pub const TRANSITION_STALE_SECS: i64 = 300;

/// Whether `session`'s transition marker can still be finished by its owner.
///
/// A marker this process owns is never stale — its operation is bounded, so it
/// either completes or releases the marker itself. A marker from another
/// process is stale once that process is gone, or once it has outlived
/// [`TRANSITION_STALE_SECS`]: pids are reused, and an owner in another pid
/// namespace (a session container) is invisible from here, so age is the only
/// evidence that survives.
fn transition_is_stale(
    started_at: Option<&str>,
    owner_pid: Option<i64>,
    my_pid: i64,
    owner_alive: bool,
    now: chrono::DateTime<chrono::Utc>,
) -> bool {
    if owner_pid == Some(my_pid) {
        return false;
    }
    if !owner_alive {
        return true;
    }
    started_at
        .and_then(|ts| chrono::DateTime::parse_from_rfc3339(ts).ok())
        .is_none_or(|started| {
            (now - started.with_timezone(&chrono::Utc)).num_seconds() >= TRANSITION_STALE_SECS
        })
}

/// Whether the process that owns a transition still exists. Only meaningful for
/// pids in this namespace; a pid from a container that has since been removed
/// reads as gone.
fn owner_pid_alive(pid: Option<i64>) -> bool {
    pid.is_some_and(|pid| std::path::Path::new(&format!("/proc/{pid}")).exists())
}

/// Whether this session's transition marker is abandoned and may be taken over.
///
/// This judges the marker alone, so it is safe without
/// [`crate::runtime::LIFECYCLE_LOCK`]: a marker stamped by this process may
/// still belong to live work.
pub fn transition_abandoned(session: &Session) -> bool {
    session.lifecycle_transition.is_some()
        && transition_is_stale(
            session.lifecycle_transition_started_at.as_deref(),
            session.lifecycle_transition_owner_pid,
            i64::from(std::process::id()),
            owner_pid_alive(session.lifecycle_transition_owner_pid),
            chrono::Utc::now(),
        )
}

/// Whether this session's marker is abandoned, as judged by a caller holding
/// [`crate::runtime::LIFECYCLE_LOCK`].
///
/// Every operation that publishes a transition holds that lock for the marker's
/// whole life, so a marker this process stamped and still finds while holding
/// the lock has no live owner: a cancelled request or a panicked operation drops
/// its future, and with it the lock, without clearing the marker it published. A
/// marker from another process keeps the [`transition_abandoned`] rule, so an
/// overlapping server generation still drains its own in-flight teardown.
pub fn transition_abandoned_locked(session: &Session) -> bool {
    transition_abandoned(session)
        || (session.lifecycle_transition.is_some()
            && session.lifecycle_transition_owner_pid == Some(i64::from(std::process::id())))
}

/// Release an abandoned transition marker so a new operation can run, and return
/// the refreshed row. A live transition is left alone — the caller's
/// [`require_no_transition`] refuses against it as usual.
///
/// Without this, one operation that dies between publishing its marker and
/// committing its status locks the session out of both archive and adopt until
/// the server restarts.
pub async fn release_abandoned_transition(db: &Db, session: &Session) -> Result<Session> {
    release_transition_marker(db, session, transition_abandoned(session)).await
}

/// [`release_abandoned_transition`] for a caller holding
/// [`crate::runtime::LIFECYCLE_LOCK`]: a marker this process stamped is
/// abandoned even when the pid is still alive.
pub async fn release_abandoned_transition_locked(db: &Db, session: &Session) -> Result<Session> {
    release_transition_marker(db, session, transition_abandoned_locked(session)).await
}

async fn release_transition_marker(db: &Db, session: &Session, abandoned: bool) -> Result<Session> {
    if !abandoned {
        return Ok(session.clone());
    }
    let transition = session
        .lifecycle_transition
        .clone()
        .unwrap_or_else(|| "unknown".to_string());
    tracing::warn!(
        session = %session.id,
        transition = %transition,
        owner_pid = ?session.lifecycle_transition_owner_pid,
        started_at = ?session.lifecycle_transition_started_at,
        "releasing an abandoned lifecycle transition"
    );
    session_mod::clear_interrupted_transition(db, &session.id, &transition).await?;
    session_mod::get(db, &session.id)
        .await?
        .ok_or_else(|| anyhow!("session not found"))
}

/// The external half of archiving: stop the agent, drop its credentials, and
/// remove its worktree. Every step is best-effort and reported as a warning —
/// only losing ownership of the transition (another operation took the session)
/// aborts the archive.
async fn archive_teardown(
    st: &AppState,
    session: &Session,
    branch: &Branch,
) -> Result<Vec<String>> {
    let mut warnings: Vec<String> = Vec::new();

    // Capture the conversation transcript before teardown — it lives outside
    // the worktree, but capturing first keeps it complete. Best-effort only.
    let (_, log_warnings) = crate::chatlog::capture(&st.db, session, branch).await;
    warnings.extend(log_warnings);
    tracing::debug!(session = %session.id, "captured conversation transcript before teardown");

    // Cancellation is the durable boundary: an automation request that
    // finishes provisioning after this point cannot promote itself.
    crate::runs::cancel_for_session_with_summary(&st.db, &session.id, "session archived").await?;
    transition_step(st, session, branch, "archiving", "Stopping agent").await?;
    // A kill that times out escalates to removing the runtime, and a failure
    // past that is a warning: a session nobody can stop must still archive.
    if let Err(error) = backend::kill_session_and_wait(&session.term_session).await {
        tracing::warn!(session = %session.id, %error, "archive could not confirm the agent stopped");
        warnings.push(format!("stop agent: {error}"));
    }
    // The killed relay makes its ACP task exit; remove any handle that has not
    // observed that edge yet. For a terminal session this is a no-op.
    if session.protocol == "acp" {
        st.acp.stop(&session.id);
    }
    crate::auth::revoke_session_tokens(&st.db, &session.id).await?;
    crate::shell::kill_debug_all(&session.id).await;
    st.ide.kill(&session.id);
    transition_step(st, session, branch, "archiving", "Removing worktree").await?;
    let repo_root = PathBuf::from(&branch.repo_root);
    let work_dir = PathBuf::from(&session.work_dir);
    tracing::debug!(session = %session.id, "killed terminal, debug shells, and ide sessions");
    if work_dir.exists() {
        tracing::debug!(session = %session.id, work_dir = %work_dir.display(), "removing worktree");
        if let Err(e) = git::worktree_remove(&repo_root, &work_dir).await {
            warnings.push(format!("worktree remove: {e}"));
            tokio::fs::remove_dir_all(&work_dir).await.ok();
        }
    }
    Ok(warnings)
}

/// The durable half of archiving, after the row reaches `archived`: close the
/// channel, return every issue the branch held to the backlog (preserving
/// source-branch provenance and issue status, as full session deletion does),
/// and clear the loud and `idle` tags so the row stops showing as flagged.
/// Every step is idempotent, so the archived-row no-op re-runs it to repair a
/// crash or a failed step between the status commit and here.
async fn finalize_archive(st: &AppState, session: &Session, branch: &Branch) -> Result<()> {
    crate::channels::archive_session_channel(&st.db, &session.id).await?;
    weaver_core::issue::unclaim_branch(&st.db, &branch.repo_root, &branch.branch).await?;
    for tag in tags::list(&st.db, &branch.id).await? {
        if tags::is_loud_value(&tag.value) || tag.key == tags::IDLE_KEY {
            tags::clear(&st.db, &branch.id, &tag.key).await?;
            events::record_tag(&st.db, &st.bus, &branch.id, &tag.key, "", "", "manual")
                .await
                .ok();
        }
    }
    Ok(())
}

/// Shared teardown after the caller has acquired the runtime lifecycle lock and
/// refreshed the session row.
pub async fn archive_locked(
    st: &AppState,
    session: &Session,
    branch: &Branch,
) -> Result<Vec<String>> {
    tracing::info!(session = %session.id, branch = %branch.id, "archiving session");
    // A person archiving a session is asking for it to go away; an abandoned
    // marker from a dead operation must not be able to refuse that forever.
    let refreshed = release_abandoned_transition_locked(&st.db, session).await?;
    let session = &refreshed;
    if session.status == "archived" {
        // A row is reached twice when a fleet batch sweeps a child through its
        // parent and again through its own request, or when a user retries
        // after a warned teardown. Nothing left to tear down is a no-op;
        // leftovers re-run the teardown.
        // An archived row owns nothing, though: its branch slot is free, and a
        // replacement session on the branch owns the worktree path, the issue
        // claims, and the tags. Repair only when no replacement has taken it.
        if session_mod::active_for_branch(&st.db, &branch.id)
            .await?
            .is_some()
        {
            return Ok(Vec::new());
        }
        let work_dir = PathBuf::from(&session.work_dir);
        if !work_dir.exists() && !backend::has_session(&session.term_session).await {
            // The finalize below can also be skipped by a crash or a failed
            // step after the status committed; re-running it here repairs
            // that, without repeating the status event.
            finalize_archive(st, session, branch).await?;
            return Ok(Vec::new());
        }
    }
    require_no_transition(session)?;
    if !session_mod::begin_transition(&st.db, &session.id, "archiving", "Capturing conversation")
        .await?
    {
        return Err(anyhow!(Refusal::Conflict(
            "another lifecycle transition already owns this session".to_string()
        )));
    }
    record_transition(st, branch, "archiving", "Capturing conversation").await;

    let result: Result<Vec<String>> = async {
        let mut warnings: Vec<String> = Vec::new();
        match tokio::time::timeout(TEARDOWN_DEADLINE, archive_teardown(st, session, branch)).await {
            Ok(teardown) => warnings.extend(teardown?),
            Err(_) => {
                // Every teardown step is bounded on its own, so reaching this is
                // an unknown external stall. Archiving is how a person gets rid
                // of a session, so the row still reaches `archived` and the
                // leftovers are reported rather than hidden.
                tracing::warn!(
                    session = %session.id,
                    "archive teardown exceeded {TEARDOWN_DEADLINE:?}; archiving anyway"
                );
                warnings.push(format!(
                    "teardown did not finish within {}s — the terminal or worktree may survive",
                    TEARDOWN_DEADLINE.as_secs()
                ));
            }
        }
        transition_step(st, session, branch, "archiving", "Finalizing archive").await?;
        if !session_mod::complete_transition(&st.db, &session.id, "archiving", "archived").await? {
            return Err(anyhow!("archive lost ownership of its lifecycle transition"));
        }
        finalize_archive(st, session, branch).await?;
        events::record(
            &st.db,
            &st.bus,
            &branch.id,
            "status",
            json!({ "status": "archived", "reason": "session archived" }),
        )
        .await
        .ok();
        if warnings.is_empty() {
            tracing::info!(session = %session.id, branch = %branch.id, "session archived");
        } else {
            tracing::warn!(branch = %branch.id, warnings = warnings.len(), "session archived with warnings");
        }
        Ok(warnings)
    }
    .await;

    if result.is_err() {
        // The stable status was intentionally left at the last completed state.
        // Release only our own marker; a later monitor/retry can reconcile any
        // external teardown that completed before the error.
        match session_mod::clear_transition(&st.db, &session.id, "archiving").await {
            Ok(true) => {}
            Ok(false) => {
                tracing::warn!(session = %session.id, "archive error cleanup no longer owned its transition")
            }
            Err(cleanup) => {
                tracing::warn!(session = %session.id, %cleanup, "archive error cleanup could not clear its transition")
            }
        }
    }
    result
}

/// Suspend from the monitor's idle path unless this branch carries the
/// explicit `auto-suspend: disabled` opt-out. The check and teardown share the
/// lifecycle lock, so setting the label before the reaper acquires the lock
/// reliably prevents the suspension; manual [`suspend`] ignores it.
/// The idle monitor's suspend hop: `revalidate` carries the monitor's full
/// verdict (status, transition, turn, watch management, and the idle threshold
/// with its grace floor) and is re-run against the row *under the lifecycle
/// lock* — the snapshot the monitor convicted can be a tick stale, and a
/// session that moved or was adopted by a watch in between must not be
/// suspended out from under either.
pub async fn auto_suspend<F>(
    st: &AppState,
    session: &Session,
    _branch: &Branch,
    revalidate: F,
) -> Result<Option<Vec<String>>>
where
    F: Fn(&Session) -> bool,
{
    let _lifecycle = crate::runtime::LIFECYCLE_LOCK.lock().await;
    let Some((current_session, current_branch)) =
        session_mod::with_branch(&st.db, &session.id).await?
    else {
        return Err(anyhow!("session not found"));
    };
    if !revalidate(&current_session) {
        tracing::info!(
            session = %current_session.id,
            "automatic suspend skipped: the session changed under the verdict"
        );
        return Ok(None);
    }
    // The reaper convicted a snapshot that can be a tick stale; the auto policy
    // covers running sessions only. A session that crashed into `orphaned`
    // since keeps its own remedy (Adopt) rather than being re-labeled
    // suspended under it.
    if current_session.status != "running" {
        tracing::info!(
            session = %current_session.id,
            status = %current_session.status,
            "automatic suspend skipped: session is no longer running"
        );
        return Ok(None);
    }
    if tags::auto_suspend_disabled(&st.db, &current_branch.id).await? {
        tracing::info!(
            session = %current_session.id,
            branch = %current_branch.id,
            "automatic suspend skipped by auto-suspend: disabled tag"
        );
        return Ok(None);
    }
    suspend_locked(
        st,
        &current_session,
        &current_branch,
        "session suspended (idle)",
    )
    .await
    .map(Some)
}

/// Manual suspend entry point. Refresh after acquiring the lifecycle lock so a
/// request queued behind another transition acts on the completed state rather
/// than the stale row it resolved before waiting. The operation runs in a
/// server-owned task, like archive, because dropping an HTTP request future
/// must not cancel a teardown after its durable transition has been recorded.
pub async fn suspend(st: &AppState, session: &Session, _branch: &Branch) -> Result<Vec<String>> {
    let st = st.clone();
    let session_id = session.id.clone();
    let (result_tx, result_rx) = oneshot::channel();
    weaver_core::spawn_boxed(Box::pin(async move {
        let result = async {
            let _lifecycle = crate::runtime::LIFECYCLE_LOCK.lock().await;
            let Some((current_session, current_branch)) =
                session_mod::with_branch(&st.db, &session_id).await?
            else {
                return Err(anyhow!("session not found"));
            };
            suspend_locked(&st, &current_session, &current_branch, "session suspended").await
        }
        .await;
        let _ = result_tx.send(result);
    }));
    result_rx
        .await
        .map_err(|_| anyhow!("suspend task stopped before reporting its result"))?
}

/// The external half of suspending: stop the runtime (agent supervisor, debug
/// shells, IDE sessions) and free its memory, while the conversation, worktree,
/// branch, and session row all stay in place. Best-effort like archive's
/// teardown — only losing ownership of the transition aborts.
async fn suspend_teardown(st: &AppState, session: &Session) -> Result<Vec<String>> {
    let mut warnings: Vec<String> = Vec::new();
    // The Loom-side ACP driver goes first so no new turn starts while the
    // supervisor underneath it is being killed.
    if session.protocol == "acp" {
        st.acp.stop(&session.id);
        let latest = session_mod::get(&st.db, &session.id)
            .await?
            .ok_or_else(|| anyhow!("session not found"))?;
        let abandoned_turn = session_mod::acp_inflight_turn(&latest);
        settle_abandoned_acp_turn(st, &session.id, abandoned_turn).await?;
    }
    if let Err(error) = backend::kill_session_and_wait(&session.term_session).await {
        tracing::warn!(session = %session.id, %error, "suspend could not confirm the agent stopped");
        warnings.push(format!("stop agent: {error}"));
    }
    crate::shell::kill_debug_all(&session.id).await;
    st.ide.kill(&session.id);
    Ok(warnings)
}

/// Suspend a session: stop its runtime to free memory, keeping everything a
/// wake needs. Idempotent — an already-suspended session succeeds as a no-op.
/// `reason` lands in the `status` event so the dashboard can distinguish an
/// idle suspension from a manual one.
pub async fn suspend_locked(
    st: &AppState,
    session: &Session,
    branch: &Branch,
    reason: &str,
) -> Result<Vec<String>> {
    let refreshed = release_abandoned_transition_locked(&st.db, session).await?;
    let session = &refreshed;
    require_no_transition(session)?;
    if session_mod::is_suspended(&session.status) {
        return Ok(Vec::new());
    }
    if session_mod::is_terminal(&session.status) {
        return Err(anyhow!(Refusal::Conflict(format!(
            "session is {} — suspend requires a session that can still run",
            session.status
        ))));
    }
    // Dormancy is for a live runtime. A `created` session has none yet, and an
    // `orphaned` one has lost it — suspending either would trade a surfaced
    // fault (and its Adopt remedy) for calm dormancy that hides it.
    if session.status == "created" {
        return Err(anyhow!(Refusal::Conflict(
            "session is created — it has no runtime to suspend yet".to_string()
        )));
    }
    if session.status == "orphaned" {
        return Err(anyhow!(Refusal::Conflict(
            "session is orphaned — adopt it to bring its runtime back first".to_string()
        )));
    }
    if session.protocol == "acp" && session.acp_inflight.is_some() {
        return Err(anyhow!(Refusal::Conflict(
            "session is mid-turn; let the turn finish before suspending".to_string()
        )));
    }
    if !session_mod::begin_transition(
        &st.db,
        &session.id,
        "suspending",
        "Stopping session runtime",
    )
    .await?
    {
        return Err(anyhow!(Refusal::Conflict(
            "another lifecycle transition already owns this session".to_string()
        )));
    }
    record_transition(st, branch, "suspending", "Stopping session runtime").await;

    let result: Result<Vec<String>> = async {
        let mut warnings = Vec::new();
        // Re-check under the claimed marker: a turn that started between the
        // mid-turn refusal above and the CAS must not be torn down mid-flight.
        // The error path below releases the marker on our way out.
        if session.protocol == "acp"
            && session_mod::get(&st.db, &session.id)
                .await?
                .is_some_and(|latest| latest.acp_inflight.is_some())
        {
            return Err(anyhow!(Refusal::Conflict(
                "session is mid-turn; let the turn finish before suspending".to_string()
            )));
        }
        transition_step(st, session, branch, "suspending", "Stopping agent").await?;
        warnings.extend(suspend_teardown(st, session).await?);
        transition_step(st, session, branch, "suspending", "Freeing memory").await?;
        if !session_mod::complete_transition(&st.db, &session.id, "suspending", "suspended").await?
        {
            return Err(anyhow!(
                "suspend lost ownership of its lifecycle transition"
            ));
        }
        events::record(
            &st.db,
            &st.bus,
            &branch.id,
            "status",
            json!({ "status": "suspended", "reason": reason }),
        )
        .await
        .ok();
        tracing::info!(session = %session.id, branch = %branch.id, "session suspended");
        Ok(warnings)
    }
    .await;

    if result.is_err() {
        match session_mod::clear_transition(&st.db, &session.id, "suspending").await {
            Ok(true) => {}
            Ok(false) => {
                tracing::warn!(session = %session.id, "suspend error cleanup no longer owned its transition")
            }
            Err(cleanup) => {
                tracing::warn!(session = %session.id, %cleanup, "suspend error cleanup could not clear its transition")
            }
        }
    }
    result
}

/// Wake a suspended session: restart its runtime and resume the agent, the
/// same respawn machinery adoption uses. Idempotent — a session that is not
/// suspended is returned unchanged, so every ingress path can call it before
/// driving a session. Returns the refreshed session row.
///
/// The locked body runs in a server-owned task, like archive, suspend, and
/// adopt: a client disconnecting mid-wake must not cancel a respawn whose
/// `waking` marker is already published.
pub async fn wake(st: &AppState, session: &Session) -> Result<Session> {
    // Re-read rather than trust the caller's snapshot: a row handed over just
    // before a suspend's CAS would otherwise pass through as awake.
    let mut session = session_mod::get(&st.db, &session.id)
        .await?
        .unwrap_or_else(|| session.clone());
    // Release a marker whose owner died before finishing — before any
    // waiting, so a provably abandoned `waking`/`adopting` stamp never
    // costs the caller the settle window (or the reconciler's pass) to
    // clear. Idempotent with the same release inside the locked half.
    session = release_abandoned_transition(&st.db, &session).await?;
    if !session_mod::is_suspended(&session.status) {
        // A stop transition owns this row: reporting success here would be a
        // lie the committing suspend contradicts moments later. The caller
        // can retry once the transition settles.
        if let Some(transition) = session.lifecycle_transition.as_deref() {
            if session_mod::TURN_FENCE_STOP_TRANSITIONS.contains(&transition) {
                return Err(anyhow!(Refusal::Conflict(format!(
                    "session is {transition} — try again once it settles"
                ))));
            }
        }
        // Already running — a manual wake on a row that recovered by other
        // means (a reconcile settle, a reattach) is still a success, and
        // the stale "delivery waiting" triage an earlier failure raised is as
        // stale here as it is in the helper's own awake-on-arrival path.
        if session.status == "running" && session.lifecycle_transition.is_none() {
            clear_stale_triage(st, &session).await;
        }
        return Ok(session.clone());
    }
    if let Some(transition) = session.lifecycle_transition.as_deref() {
        // Any transition on a suspended row refuses — a concurrent revival,
        // a suspend committing, a handoff mid-swap. The caller retries once
        // it settles; whichever operation owns the marker is doing the work.
        return Err(anyhow!(Refusal::Conflict(format!(
            "session is {transition} — try again once it settles"
        ))));
    }
    let task_st = st.clone();
    let session_id = session.id.clone();
    let profile_name = session.profile.clone();
    let (result_tx, result_rx) = oneshot::channel();
    weaver_core::spawn_boxed(Box::pin(async move {
        let result = async {
            // Lock order shared with adopt/archive: source session, global
            // lifecycle mutation, then profile lifetime/admission.
            let _source_permit = task_st.launch_gate.acquire_session(&session_id).await;
            let _lifecycle = crate::runtime::LIFECYCLE_LOCK.lock().await;
            let _profile_permit = task_st.launch_gate.acquire_profile(&profile_name).await;
            let Some((current_session, current_branch)) =
                session_mod::with_branch(&task_st.db, &session_id).await?
            else {
                return Err(anyhow!("session not found"));
            };
            wake_locked(&task_st, current_session, current_branch).await
        }
        .await;
        let _ = result_tx.send(result);
    }));
    let woken = result_rx
        .await
        .map_err(|_| anyhow!("wake task stopped before reporting its result"))??;
    // Every successful wake — manual, ingress-driven, or the channel
    // helper's — clears a triage tag an earlier failed wake raised: the
    // delivery it was complaining about is now landing. The clear is
    // guarded on the row actually being drivable: a pass-through Ok (the
    // row left dormancy on its own while we waited on the locks, or came
    // back `orphaned` from an abandoned marker) woke nothing, so its
    // failure signal must stand.
    if woken.status == "running" && woken.lifecycle_transition.is_none() {
        clear_stale_triage(st, &woken).await;
    }
    Ok(woken)
}

/// The locked half of [`wake`]: refresh under the lock, run the adoption-shaped
/// respawn, and return the woken row. Called only from wake's server-owned
/// task, with the lifecycle lock already held.
async fn wake_locked(
    st: &AppState,
    current_session: Session,
    current_branch: Branch,
) -> Result<Session> {
    let refreshed = release_abandoned_transition_locked(&st.db, &current_session).await?;
    let session = &refreshed;
    let branch = &current_branch;
    if !session_mod::is_suspended(&session.status) {
        return Ok(session.clone());
    }
    require_no_transition(session)?;
    let profile = require_session_profile_lifetime(&st.db, session).await?;
    require_resume_capacity(&st.db, session, &profile).await?;
    let custom_agent = stamped_custom_agent(session)?;
    require_branch_slot_free(st, session, branch).await?;
    // Waking is operator activity: refresh the idle anchor so a session whose
    // dormancy predates the wake is not re-suspended the moment it returns.
    // Before the transition is claimed, so a failed write aborts the wake
    // cleanly instead of stranding a published `waking` marker.
    session_mod::touch(&st.db, &session.id).await?;
    if !session_mod::begin_transition(&st.db, &session.id, "waking", "Restarting session runtime")
        .await?
    {
        return Err(anyhow!(Refusal::Conflict(
            "another lifecycle transition already owns this session".to_string()
        )));
    }
    record_transition(st, branch, "waking", "Restarting session runtime").await;

    // The same respawn dispatch adoption performs, from a suspended row
    // instead of an orphaned one. Both helpers set the stable status and
    // record their own `status` event; the transition marker is released the
    // same way adopt releases its own.
    let result: Result<()> = async {
        transition_step(st, session, branch, "waking", "Resuming agent").await?;
        if session.protocol == "acp" {
            if st.acp.is_live(&session.id) {
                // The ACP analogue of the live-terminal branch below: the
                // runtime never actually stopped (a suspend whose driver stop
                // could only be warned about, or an attach that raced this
                // wake), so the wake's goal is already met — settle the row
                // back to running rather than refusing and stranding a live
                // session behind a `suspended` label.
                tracing::warn!(
                    session = %session.id,
                    "wake found a live ACP driver; settling the suspended row back to running"
                );
                session_mod::set_status(&st.db, &session.id, "running").await?;
                events::record(
                    &st.db,
                    &st.bus,
                    &branch.id,
                    "status",
                    json!({ "status": "running", "reason": "session woken (ACP driver still live)" }),
                )
                .await
                .ok();
                return Ok(());
            }
            return adopt_acp(st, session, branch, "session woken", custom_agent.as_ref()).await;
        }
        if backend::has_session(&session.term_session).await {
            // The runtime never actually stopped — reachable when a suspend's
            // kill could only be warned about (a session nobody can stop still
            // suspends). The wake's goal is already met, so settle the row
            // back to running rather than refusing and stranding a live
            // session behind a `suspended` label.
            tracing::warn!(
                session = %session.id,
                "wake found a live terminal; settling the suspended row back to running"
            );
            session_mod::set_status(&st.db, &session.id, "running").await?;
            events::record(
                &st.db,
                &st.bus,
                &branch.id,
                "status",
                json!({ "status": "running", "reason": "session woken (terminal still live)" }),
            )
            .await
            .ok();
            return Ok(());
        }
        let work_dir = PathBuf::from(&session.work_dir);
        if !work_dir.exists() {
            return Err(anyhow!(Refusal::Invalid(format!(
                "worktree {} no longer exists on disk — recover the session instead",
                session.work_dir
            ))));
        }
        // The post-flip conversion, exactly as adoption does it: a terminal
        // session whose builtin runtime now declares acp wakes *into* acp.
        let runtime = session.agent_kind.clone();
        let declares_acp = session.launch_snapshot.trim().is_empty()
            && matches!(
                agent::metadata_for(&st.db, &runtime).await?,
                Some(meta) if meta.builtin && meta.protocol == "acp"
            );
        if declares_acp {
            return adopt_terminal_into_acp(st, session, branch, &runtime).await;
        }
        resume_agent(st, session, branch, "session woken", custom_agent.as_ref()).await
    }
    .await;
    let cleared = session_mod::clear_transition(&st.db, &session.id, "waking").await;
    match (result, cleared) {
        (Ok(()), Ok(true)) => {}
        (Ok(()), Ok(false)) => {
            return Err(anyhow!("wake lost ownership of its lifecycle transition"))
        }
        (Ok(()), Err(error)) => return Err(error),
        (Err(error), Ok(false)) => {
            // The row is still `suspended` — the cheap state that can be
            // retried — so the failure is reported and the session left
            // wakeable rather than stranded as a half-woken orphan.
            tracing::warn!(session = %session.id, "wake error cleanup no longer owned its transition");
            return Err(error);
        }
        (Err(error), Err(cleanup)) => {
            tracing::warn!(session = %session.id, %cleanup, "wake error cleanup could not clear its transition");
            return Err(error);
        }
        (Err(error), _) => return Err(error),
    }
    session_mod::get(&st.db, &session.id)
        .await?
        .ok_or_else(|| anyhow!("session not found"))
}

/// Resolve a session to one that may be driven *right now*, for delivery
/// paths that paste directly (a Slack reply, a GitHub trigger, a review) and
/// so bypass the ordinary ingress guards: wake a dormant row — this event is
/// a wake signal — and refuse a row mid-lifecycle-transition, whose runtime is
/// being torn down or swapped underneath the driver. Pasting into a dying
/// supervisor would ack the delivery and silently lose it.
pub async fn wake_or_drivable(st: &AppState, session: &Session) -> Result<Session> {
    let fresh = session_mod::get(&st.db, &session.id)
        .await?
        .ok_or_else(|| anyhow!("session {} disappeared", session.id))?;
    // Any in-progress lifecycle transition refuses — its runtime is being
    // torn down or swapped underneath, and pasting into it would ack the
    // delivery and lose it. The caller (a trigger, a Slack reply, a
    // review) treats the refusal as a retryable miss; the seconds-long
    // revival races of old are now just that retry.
    if let Some(transition) = fresh.lifecycle_transition.as_deref() {
        return Err(anyhow!(Refusal::Conflict(format!(
            "session is {transition} — retry once it settles"
        ))));
    }
    if !session_mod::is_suspended(&fresh.status) {
        // A running pass-through is this seam's success, and the stale
        // triage an earlier failed wake raised is as stale here as in
        // `wake` itself: this row may have come back through a path that
        // never ran `wake()` — a reconcile settling an interrupted
        // `waking` marker, say.
        if fresh.status == "running" && fresh.lifecycle_transition.is_none() {
            clear_stale_triage(st, &fresh).await;
        }
        return Ok(fresh);
    }
    // The uniform terminal rule: a dormant terminal row is never a
    // programmatic ingress's to revive — no queue, no auto-wake. Every
    // such ingress (a trigger, a Slack reply, a review) refuses with the
    // remedy; the manual Wake action is the only way back.
    if fresh.protocol != "acp" {
        return Err(anyhow!(Refusal::Conflict(format!(
            "session {} is suspended — wake it first",
            fresh.id
        ))));
    }
    wake(st, &fresh).await
}

/// Wake a dormant session for a channel- or delivery-side event, detached
/// from any request, and raise the branch's triage tag when the wake
/// refuses. One attempt — no retries, no settle waits: the delivery the
/// caller queued is durable (the inbox lane), the tag names the remedy,
/// and the next ingress or the operator retries with the reason in hand.
/// A concurrent revival needs no help: the tag this may raise underneath
/// it necessarily precedes the winner's marker release, and the winner's
/// own `wake` tail clears it.
pub async fn wake_dormant_session(st: &AppState, session_id: &str, why: &str, surface: bool) {
    let Ok(Some(session)) = session_mod::get(&st.db, session_id).await else {
        tracing::warn!(session = %session_id, %why,
            "reading the dormant session failed; the delivery stays queued");
        return;
    };
    // Awake on arrival (or otherwise not ours to wake — created, orphaned,
    // archiving): the queued delivery lands on its own for a genuinely
    // running row, and only then is an earlier failure's triage stale.
    if !session_mod::is_suspended(&session.status) {
        if session.status == "running" && session.lifecycle_transition.is_none() {
            clear_stale_triage(st, &session).await;
        }
        return;
    }
    // The uniform terminal rule, enforced at the last seam too: a dormant
    // terminal row is only ever woken by the manual Wake action.
    if session.protocol != "acp" {
        tracing::warn!(session = %session_id,
            "dormant terminal sessions are not woken programmatically");
        return;
    }
    if let Err(error) = wake(st, &session).await {
        tracing::warn!(session = %session_id, %why, %error,
            "waking the dormant session failed; the delivery stays queued");
        if surface {
            raise_attention(st, &session, &format!("{why} (waking it failed: {error})")).await;
        }
    }
}

/// Clear a triage tag a failed wake raised earlier, if the session is now
/// awake and the tag is ours (the delivery path stamps its note
/// "delivery waiting…"):
/// a wake that eventually succeeded makes it stale. The clear is a
/// compare-and-clear — a watch's own outside assessment written in between
/// survives.
async fn clear_stale_triage(st: &AppState, session: &session_mod::Session) {
    let key = weaver_core::tags::TRIAGE_KEY;
    match weaver_core::tags::clear_if(
        &st.db,
        &session.branch_id,
        key,
        "attention",
        "delivery waiting",
    )
    .await
    {
        Ok(true) => {
            let _ = events::record(
                &st.db,
                &st.bus,
                &session.branch_id,
                "tag",
                json!({ "key": key, "value": "", "note": "wake recovered", "by": "system" }),
            )
            .await;
        }
        Ok(false) => {}
        Err(error) => {
            tracing::warn!(
                session = %session.id,
                %error,
                "could not clear the stale wake triage"
            );
        }
    }
}

/// Mark a branch as needing the operator — on the triage axis, which is the
/// outside assessment of a session and never clobbers the agent's own
/// attention self-report. The stamp is owned: an assessment the delivery
/// path did not write (a watch's triage, say) is never overwritten here,
/// and therefore never swept away by the recovery's compare-and-clear,
/// which matches the same note prefix.
pub async fn raise_attention(st: &AppState, session: &session_mod::Session, why: &str) {
    let note = format!("delivery waiting — {why}");
    let key = weaver_core::tags::TRIAGE_KEY;
    // Owned stamping, matching the recovery's compare-and-clear: an
    // assessment the wake path did not write (a watch's triage, say) is
    // never overwritten here, and therefore never swept away by the clear.
    match weaver_core::tags::set_owned(
        &st.db,
        &session.branch_id,
        key,
        "attention",
        &note,
        "delivery waiting",
        "system",
    )
    .await
    {
        Ok(true) => {}
        Ok(false) => {
            tracing::debug!(
                session = %session.id,
                "triage already carries a stronger assessment; leaving it"
            );
            return;
        }
        Err(error) => {
            tracing::warn!(session = %session.id, %error, "could not raise triage after a failed wake");
            return;
        }
    }
    let _ = events::record(
        &st.db,
        &st.bus,
        &session.branch_id,
        "tag",
        json!({ "key": key, "value": "attention", "note": note, "by": "system" }),
    )
    .await;
}

/// Finish every lifecycle transition whose owner can no longer finish it.
///
/// A process can exit between publishing a transition and committing its stable
/// status — a killed server, a rolling restart, or an operation running inside
/// the very session container it tears down. The marker it leaves behind refuses
/// both archive and adopt, so this runs at startup *and* on the monitor's
/// retention cadence: a session must never need a server restart to become
/// operable again.
pub async fn reconcile_interrupted_transitions(state: &AppState) {
    let sessions = match session_mod::list(&state.db).await {
        Ok(sessions) => sessions,
        Err(error) => {
            tracing::warn!(%error, "transition recovery: listing sessions failed");
            return;
        }
    };
    for session in sessions {
        let Some(transition) = session.lifecycle_transition.as_deref() else {
            continue;
        };
        if !transition_abandoned(&session) {
            tracing::debug!(session = %session.id, transition, owner_pid = ?session.lifecycle_transition_owner_pid, "transition recovery: operation is still owned by a live server");
            continue;
        }
        let Ok(Some(branch)) = branch_mod::get(&state.db, &session.branch_id).await else {
            tracing::warn!(session = %session.id, transition, "transition recovery: branch missing");
            continue;
        };
        match transition {
            "archiving" => {
                // Teardown is idempotent. Release the marker owned by the dead
                // process and run the normal archive path to completion.
                match session_mod::clear_interrupted_transition(&state.db, &session.id, "archiving")
                    .await
                {
                    Ok(true) => {}
                    Ok(false) => {
                        tracing::warn!(session = %session.id, "transition recovery: archive marker changed before release");
                        continue;
                    }
                    Err(error) => {
                        tracing::warn!(session = %session.id, %error, "transition recovery: could not release archive marker");
                        continue;
                    }
                }
                // The interrupted request's provenance is lost with it; the
                // rerun follows the setting and does not honor child opt-outs.
                if let Err(error) = archive(state, &session, &branch, None).await {
                    tracing::warn!(session = %session.id, %error, "transition recovery: archive failed");
                }
            }
            "adopting" => {
                if backend::has_session(&session.term_session).await {
                    let status = agent::initial_status(&state.db, &session.agent_kind).await;
                    if let Err(error) = session_mod::complete_interrupted_transition(
                        &state.db,
                        &session.id,
                        "adopting",
                        status,
                    )
                    .await
                    {
                        tracing::warn!(session = %session.id, %error, "transition recovery: could not commit live adoption");
                    } else if let Err(error) =
                        crate::channels::reopen_session_channel(&state.db, &session.id).await
                    {
                        tracing::warn!(session = %session.id, %error, "transition recovery: could not reopen session channel");
                    }
                } else if std::path::Path::new(&session.work_dir).exists() {
                    match session_mod::clear_interrupted_transition(
                        &state.db,
                        &session.id,
                        "adopting",
                    )
                    .await
                    {
                        Ok(true) => {}
                        Ok(false) => {
                            tracing::warn!(session = %session.id, "transition recovery: adoption marker changed before release");
                            continue;
                        }
                        Err(error) => {
                            tracing::warn!(session = %session.id, %error, "transition recovery: could not release adoption marker");
                            continue;
                        }
                    }
                    if let Err(error) = adopt(state, &session, &branch).await {
                        tracing::warn!(session = %session.id, %error, "transition recovery: adoption failed");
                    } else if let Err(error) =
                        crate::channels::reopen_session_channel(&state.db, &session.id).await
                    {
                        tracing::warn!(session = %session.id, %error, "transition recovery: could not reopen session channel");
                    }
                } else if session.status == "created" {
                    // Recovery had not rebuilt its worktree yet (or adoption
                    // lost it externally). The branch/history still make this
                    // a fully recoverable archived session.
                    if let Err(error) = session_mod::complete_interrupted_transition(
                        &state.db,
                        &session.id,
                        "adopting",
                        "archived",
                    )
                    .await
                    {
                        tracing::warn!(session = %session.id, %error, "transition recovery: could not restore archived state");
                    }
                } else if let Err(error) =
                    session_mod::clear_interrupted_transition(&state.db, &session.id, "adopting")
                        .await
                {
                    tracing::warn!(session = %session.id, %error, "transition recovery: could not release failed adoption");
                }
            }
            "suspending" => {
                // The kill either happened or never will. A surviving
                // supervisor means the owner died before teardown — release
                // the marker and leave the live state alone. A missing one
                // means the session got what it asked for: complete to
                // `suspended` rather than leaving an undriveable marker.
                if backend::has_session(&session.term_session).await {
                    if let Err(error) = session_mod::clear_interrupted_transition(
                        &state.db,
                        &session.id,
                        "suspending",
                    )
                    .await
                    {
                        tracing::warn!(session = %session.id, %error, "transition recovery: could not release suspend marker");
                    }
                } else {
                    // Mirror suspend's settle: an abandoned inflight claim
                    // must not outlive the dormancy its suspend was
                    // committing — a stale claim makes the running row look
                    // mid-turn, refusing suspend and skipping auto-suspend.
                    let abandoned_turn = session_mod::get(&state.db, &session.id)
                        .await
                        .ok()
                        .flatten()
                        .and_then(|latest| session_mod::acp_inflight_turn(&latest));
                    if let Err(error) =
                        settle_abandoned_acp_turn(state, &session.id, abandoned_turn).await
                    {
                        tracing::warn!(session = %session.id, %error, "transition recovery: could not settle the abandoned turn");
                    }
                    if let Err(error) = session_mod::complete_interrupted_transition(
                        &state.db,
                        &session.id,
                        "suspending",
                        "suspended",
                    )
                    .await
                    {
                        tracing::warn!(session = %session.id, %error, "transition recovery: could not commit the interrupted suspension");
                    }
                }
            }
            "waking" => {
                // The respawn either took or never started. A surviving
                // supervisor means the session is live again; a missing one
                // stays suspended — still cheap to wake.
                let status = if backend::has_session(&session.term_session).await {
                    "running"
                } else {
                    "suspended"
                };
                if let Err(error) = session_mod::complete_interrupted_transition(
                    &state.db,
                    &session.id,
                    "waking",
                    status,
                )
                .await
                {
                    tracing::warn!(session = %session.id, %error, "transition recovery: could not settle the interrupted wake");
                }
            }
            "handoff" => {
                // A handoff keeps its source supervisor alive until the row is
                // claimed as `handoff`, then replaces it. After an owner dies,
                // a surviving supervisor is driveable again; a missing one is
                // a recoverable error. Either way, release the durable pause so
                // the operator can retry instead of leaving the session stuck.
                let status = if backend::has_session(&session.term_session).await {
                    if session.status == "handoff" {
                        "running"
                    } else {
                        &session.status
                    }
                } else if session.status == "handoff" {
                    "error"
                } else {
                    &session.status
                };
                if let Err(error) = session_mod::complete_interrupted_transition(
                    &state.db,
                    &session.id,
                    "handoff",
                    status,
                )
                .await
                {
                    tracing::warn!(session = %session.id, %error, "transition recovery: could not release interrupted handoff");
                }
            }
            "finishing" => {
                // The durable watch occurrence retains ownership and retries stop.
                if let Err(error) =
                    session_mod::clear_interrupted_transition(&state.db, &session.id, "finishing")
                        .await
                {
                    tracing::warn!(session = %session.id, %error, "transition recovery: could not release scheduled completion");
                }
            }
            other => {
                tracing::warn!(session = %session.id, transition = other, "transition recovery: unknown transition left intact");
            }
        }
    }
}

pub async fn record_transition(st: &AppState, branch: &Branch, kind: &str, step: &str) {
    events::record(
        &st.db,
        &st.bus,
        &branch.id,
        "status",
        json!({ "status": kind, "transition": kind, "step": step }),
    )
    .await
    .ok();
}

pub async fn transition_step(
    st: &AppState,
    session: &Session,
    branch: &Branch,
    kind: &str,
    step: &str,
) -> Result<()> {
    if !session_mod::update_transition_step(&st.db, &session.id, kind, step).await? {
        return Err(anyhow!("{kind} lost ownership of its lifecycle transition"));
    }
    record_transition(st, branch, kind, step).await;
    Ok(())
}

/// Bring up an engine-managed (warm) session for a watch, reusing the same
/// branch/worktree/terminal launch machinery as an ordinary session — the only
/// differences are that it forks a dedicated `weaver/watch-<name>` branch
/// and the row is stamped `managed_by = watch.id` so the fleet listing and
/// every survey hide it.
///
/// A warm session is the watcher's own long-lived agent, persisted across
/// rounds via the same terminal/worktree resumed on adopt. The engine calls
/// this once, on first need ([`crate::watch::ensure_warm_session`]); thereafter
/// it reuses the stored session id.
pub async fn create_warm_session(
    st: &AppState,
    watch: &Watch,
    repo_root: &std::path::Path,
) -> Result<Session> {
    tracing::info!(watch = %watch.id, repo = %repo_root.display(), "creating warm session for watch");
    let repo_root = repo_root
        .canonicalize()
        .unwrap_or_else(|_| repo_root.to_path_buf());
    let selected_profile = match watch.profile.trim() {
        "" => crate::profile::DEFAULT_PROFILE,
        name => name,
    };
    let _profile_permit = st.launch_gate.acquire_profile(selected_profile).await;
    let _resolver_permit = st.launch_gate.acquire_resolver().await;
    let selection = LaunchSelection {
        profile: selected_profile.to_string(),
        overrides: LaunchOverrides {
            model: (!watch.model.trim().is_empty()).then(|| watch.model.trim().to_string()),
            effort: (!watch.effort.trim().is_empty()).then(|| watch.effort.trim().to_string()),
            ..Default::default()
        },
    };
    let resolved = crate::launch::resolve(
        &st.db,
        &selection,
        &crate::launch::ResolveOptions {
            default_class: Some("automation".to_string()),
            ..Default::default()
        },
    )
    .await?;
    if !resolved.view.valid {
        return Err(anyhow!(Refusal::Conflict(
            resolved.view.errors.first().cloned().unwrap_or_else(|| {
                "warm session launch is not currently admissible".to_string()
            })
        )));
    }
    let profile_environment = crate::profile::env_pairs(&st.db, &resolved.profile.name)
        .await
        .map_err(|error| anyhow!(Refusal::Invalid(error.to_string())))?;
    let current_profile = crate::profile::get(&st.db, &resolved.profile.name)
        .await?
        .ok_or_else(|| {
            anyhow!(Refusal::Conflict(
                "watch profile changed during warm launch".to_string()
            ))
        })?;
    if current_profile.revision != resolved.view.profile_revision
        || current_profile.lifetime != resolved.view.profile_lifetime
    {
        return Err(anyhow!(Refusal::Conflict(
            "watch profile changed during warm launch; retry against a fresh resolution"
                .to_string(),
        )));
    }
    let launch_snapshot =
        crate::launch::serialize_snapshot(&resolved.view, resolved.custom_agent.as_ref())
            .map_err(|error| anyhow!(Refusal::Invalid(error.to_string())))?;
    let custom_agent = resolved.custom_agent.clone();
    let launch_profile = resolved.profile;
    let agent = resolved.view.agent;
    let model = resolved.view.model;
    let effort = resolved.view.effort;
    let fast = resolved.view.fast;
    let protocol = resolved.view.protocol;
    let mode = resolved.view.mode;
    let class = resolved.view.class;
    let stamped_allowed_tools = serde_json::to_string(&resolved.runtime_permissions)
        .map_err(|error| anyhow!(Refusal::Invalid(error.to_string())))?;
    let stamped_mcp_access = serde_json::to_string(&resolved.mcp_policy)
        .map_err(|error| anyhow!(Refusal::Invalid(error.to_string())))?;
    let github_repositories = launch_profile
        .github_repositories()
        .map_err(|error| anyhow!(Refusal::Invalid(error.to_string())))?;

    // The registry reads are done; release the resolver before queueing on
    // the repo gate. A warm-session launch that sat on the resolver gate
    // while waiting for another provisioning's repo permit would deadlock
    // it: that task holds the repo permit and needs the resolver gate for
    // its own registry-reading windows.
    drop(_resolver_permit);
    let launch_permit = st.launch_gate.acquire(&repo_root).await;
    let repo_root_str = repo_root.display().to_string();
    let base = git::default_base(&repo_root).await?;

    // A stable, collision-resistant branch slug per watch; if an old warm
    // branch lingers (a prior warm session was archived), suffix to a fresh one.
    let base_slug = format!("watch-{}", branch_mod::slugify(&watch.name));
    let mut slug = base_slug.clone();
    let mut suffix = 2;
    loop {
        let branch_name = format!("weaver/{slug}");
        let dir = repo_root.join(".worktrees").join(&slug);
        if !git::branch_exists(&repo_root, &branch_name).await && !dir.exists() {
            break;
        }
        slug = format!("{base_slug}-{suffix}");
        suffix += 1;
    }
    let branch_name = format!("weaver/{slug}");
    let work_dir = repo_root.join(".worktrees").join(&slug);
    tokio::fs::create_dir_all(repo_root.join(".worktrees")).await?;
    git::ensure_excluded(&repo_root, ".worktrees/").await.ok();
    tracing::info!(watch = %watch.id, branch = %branch_name, work_dir = %work_dir.display(), "provisioning worktree for warm session");
    git::worktree_add(&repo_root, &work_dir, &branch_name, &base)
        .await
        .map_err(|e| anyhow!(Refusal::Invalid(e.to_string())))?;
    // Warm launches skip provisioning, so seed the agent slot here; failures only log.
    loom_ctx::scratch::ensure_agent_scratch(&work_dir).await;

    let branch = branch_mod::upsert(&st.db, &repo_root_str, &branch_name, &base).await?;
    branch_mod::set_title(
        &st.db,
        &branch.id,
        &format!("watch {}", watch.name),
        TitleProvenance::Derived,
    )
    .await?;
    tracing::debug!(watch = %watch.id, branch = %branch.id, "upserted warm session branch row");

    let session_id = branch_mod::new_id();
    let run_dir = db::run_dir(&session_id);
    tokio::fs::create_dir_all(&run_dir).await?;
    tracing::debug!(watch = %watch.id, session = %session_id, "allocated warm session id and run dir");

    let goal_file = match watch
        .params()
        .get("prompt")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        Some(prompt) => {
            let f = run_dir.join("goal.txt");
            tokio::fs::write(&f, prompt).await?;
            Some(f)
        }
        None => None,
    };

    let term_session = format!("weaver-{session_id}");

    let mut extra_env = layer_launch_environment(
        &st.db,
        &repo_root,
        &launch_profile.name,
        profile_environment,
        launch_profile.strict,
        launch_profile.restricted,
    )
    .await;
    if launch_profile.env_clear {
        let allowlist = launch_profile
            .ambient_names()
            .map_err(|error| anyhow!(Refusal::Invalid(error.to_string())))?;
        extra_env = crate::profile::cleared_environment(extra_env, &allowlist);
    }

    // Persist before exposing the scoped credential to the child. Token lookup
    // deliberately requires a live bound session, so an eager agent cannot hit
    // a transient authentication failure during startup.
    let status = agent::initial_status(&st.db, &agent).await;
    let session = crate::session_layout::insert_session(
        &st.db,
        &st.bus,
        &NewSession {
            id: session_id.clone(),
            branch_id: branch.id.clone(),
            work_dir: work_dir.display().to_string(),
            term_session: term_session.clone(),
            agent_kind: agent.clone(),
            model: model.clone(),
            effort: effort.clone(),
            status: status.to_string(),
            github_repo: None,
            parent_branch_id: None,
            managed_by: Some(watch.id.clone()),
            created_by: None,
            protocol: protocol.clone(),
            origin: "watch".to_string(),
            class: class.clone(),
            tracking_issue_id: None,
        },
        &session_mod::SessionLaunchPolicy {
            profile: launch_profile.name.clone(),
            launch_mode: mode.clone(),
            profile_revision: launch_profile.revision,
            profile_lifetime: launch_profile.lifetime,
            strict: launch_profile.strict,
            env_clear: launch_profile.env_clear,
            ambient_allowlist: launch_profile.ambient_allowlist.clone(),
            idle_archive_secs: resolved.view.policy.idle_archive_secs,
            turn_budget: resolved.view.policy.turn_budget.unwrap_or(0),
            prelude: launch_profile.prelude.clone(),
            restricted: launch_profile.restricted,
            github_repositories: launch_profile.github_repositories.clone(),
            allowed_tools: stamped_allowed_tools.clone(),
            mcp_access: stamped_mcp_access,
            launch_snapshot,
            creator_kind: "system".to_string(),
            creator_subject: format!("watch:{}", watch.id),
            parent_session_id: None,
            automation_run_id: None,
        },
    )
    .await?;
    let session_token =
        crate::auth::create_session_token(&st.db, None, &session_id, &branch.id).await?;
    let github_app = crate::runtime::app_for_allowlist(&github_repositories, st.trigger.app());
    stamp_github_auth_mode(&mut extra_env, github_app, launch_profile.restricted, false).await;
    set_env(&mut extra_env, "LOOM_TOKEN", session_token);
    set_env(&mut extra_env, "LOOM_SESSION_ID", session_id.clone());
    tracing::info!(watch = %watch.id, session = %session_id, agent = %agent, protocol = %protocol, work_dir = %work_dir.display(), "launching warm session agent");
    let launch_result = if protocol == "acp" {
        match agent::build_acp_launch(
            &st.db,
            &agent::AcpLaunchSpec {
                session_id: &session.id,
                branch_id: &branch.id,
                runtime: &agent,
                work_dir: &work_dir,
                server_addr: &st.addr,
                model: &model,
                effort: &effort,
                fast: &fast,
                goal_file: goal_file.as_deref(),
                primer_file: None,
                extra_env: &extra_env,
                env_clear: launch_profile.env_clear,
                mode: &mode,
                mode_from_live: false,
                prelude: &launch_profile.prelude,
                restricted: launch_profile.restricted,
                allowed_tools: &stamped_allowed_tools,
                mcp_access: &session.policy_mcp_access,
                custom: custom_agent.as_ref(),
            },
            agent::AcpOpen::Fresh,
        )
        .await
        {
            Ok(launch) => crate::acp::start(&st.acp_ctx(), &session.id, launch).await,
            Err(error) => Err(error),
        }
    } else {
        agent::launch(
            &st.db,
            &agent::LaunchSpec {
                branch_id: &branch.id,
                runtime: &agent,
                work_dir: &work_dir,
                term_session: &term_session,
                goal_file: goal_file.as_deref(),
                primer_file: None,
                prelude: &launch_profile.prelude,
                server_addr: &st.addr,
                model: &model,
                effort: &effort,
                extra_env: &extra_env,
                env_clear: launch_profile.env_clear,
                custom: custom_agent.as_ref(),
            },
            agent::LaunchMode::Fresh,
        )
        .await
    };
    if let Err(error) = launch_result {
        crate::auth::revoke_session_tokens(&st.db, &session_id)
            .await
            .ok();
        st.acp.stop(&session_id);
        backend::kill_session(&term_session).await.ok();
        delete_session_row(st, &session_id).await.ok();
        return Err(anyhow!(Refusal::Invalid(error.to_string(),)));
    }
    tracing::info!(watch = %watch.id, session = %session_id, "warm session agent launched");
    drop(launch_permit);

    repo::record_use(&st.db, &repo_root_str).await.ok();
    tracing::info!(
        watch = %watch.id,
        session = %session.id,
        "warm session created"
    );
    Ok(session)
}

/// Guard for [`adopt`] and [`recover`]: 409 when a *different* session on the
/// same branch is still active. Archived no longer occupies the branch slot, so
/// the slot may have been re-let since this session left the fleet — resuming it
/// then would collide on the worktree path and the one-active-session-per-branch
/// index.
pub async fn require_branch_slot_free(
    st: &AppState,
    session: &Session,
    branch: &Branch,
) -> Result<()> {
    if let Some(other) = session_mod::active_for_branch(&st.db, &branch.id).await? {
        if other.id != session.id {
            return Err(anyhow!(Refusal::Conflict(format!(
                "branch '{}' already has an active session ({})",
                branch.branch, other.id
            ))));
        }
    }
    Ok(())
}

/// Prove that a respawn still targets the profile lifetime accepted by this
/// session. A same-lifetime edit, credential rotation, or retirement remains
/// valid; a recreate under the same name does not.
pub async fn require_session_profile_lifetime(
    db: &Db,
    session: &Session,
) -> Result<crate::profile::Profile> {
    let profile = crate::profile::get_including_retired(db, &session.profile)
        .await?
        .ok_or_else(|| {
            anyhow!(Refusal::Conflict(format!(
                "session '{}' profile lifetime is no longer available",
                session.profile
            )))
        })?;
    if session.profile_lifetime == 0 || profile.lifetime != session.profile_lifetime {
        return Err(anyhow!(Refusal::Conflict(format!(
            "session '{}' belongs to an unavailable profile lifetime; create a canonical replacement instead of reusing same-name credentials",
            session.id
        ))));
    }
    Ok(profile)
}

fn snapshot_fast(session: &Session) -> String {
    crate::launch::deserialize_snapshot(&session.launch_snapshot)
        .map(|snapshot| snapshot.view.fast)
        .unwrap_or_default()
}

pub fn stamped_custom_agent(session: &Session) -> Result<Option<custom_agents::CustomAgent>> {
    if agent::builtin_agent_type(&session.agent_kind).is_some() {
        return Ok(None);
    }
    if session.launch_snapshot.trim().is_empty() {
        return Err(anyhow!(Refusal::Conflict(format!(
            "session '{}' has no captured custom-agent definition; create a canonical replacement instead of consulting the mutable registry",
            session.id
        ))));
    }
    let snapshot =
        crate::launch::deserialize_snapshot(&session.launch_snapshot).map_err(|error| {
            anyhow!(Refusal::Conflict(format!(
                "session '{}' has an unreadable launch snapshot: {error}",
                session.id
            )))
        })?;
    let custom = snapshot.custom_agent.ok_or_else(|| {
        anyhow!(Refusal::Conflict(format!(
            "session '{}' has no captured custom-agent definition; create a canonical replacement instead of consulting the mutable registry",
            session.id
        )))
    })?;
    if custom.name != session.agent_kind {
        return Err(anyhow!(Refusal::Conflict(format!(
            "session '{}' captured custom agent '{}' but is stamped as '{}'",
            session.id, custom.name, session.agent_kind
        ))));
    }
    Ok(Some(custom))
}

pub async fn require_resume_capacity(
    db: &Db,
    session: &Session,
    profile: &crate::profile::Profile,
) -> Result<()> {
    if profile.max_concurrent <= 0 {
        return Ok(());
    }
    let active = crate::profile::active_count(db, &profile.name).await?;
    let keeps_existing_slot = crate::profile::status_consumes_capacity(&session.status);
    if !keeps_existing_slot && active >= profile.max_concurrent {
        return Err(anyhow!(Refusal::Conflict(format!(
            "profile '{}' has reached its max_concurrent limit ({})",
            profile.name, profile.max_concurrent
        ))));
    }
    Ok(())
}

/// Recreate an orphaned session's terminal and resume its agent. The worktree is
/// expected to still be on disk (an orphaned session only lost its terminal); a
/// missing worktree is an error here — recovering a *torn-down* (archived)
/// session, which rebuilds the worktree first, goes through [`recover`].
///
/// The `adopting` marker is published inside a server-owned task, like archive,
/// suspend, wake, and handoff: a client disconnecting mid-adopt must not cancel
/// a respawn whose marker is already stamped, because this process owns that
/// marker and no reconciliation can tell it apart from live work.
pub async fn adopt(st: &AppState, session: &Session, _branch: &Branch) -> Result<()> {
    let st = st.clone();
    let session_id = session.id.clone();
    let (result_tx, result_rx) = oneshot::channel();
    weaver_core::spawn_boxed(Box::pin(async move {
        let result = adopt_locked(&st, &session_id).await;
        let _ = result_tx.send(result);
    }));
    result_rx
        .await
        .map_err(|_| anyhow!("adopt task stopped before reporting its result"))?
}

async fn adopt_locked(st: &AppState, session_id: &str) -> Result<()> {
    // Lock order shared with handoff/archive/delete: source session, global
    // lifecycle mutation, then profile lifetime/admission. Profile CRUD never
    // waits on a session/lifecycle lock, so this order cannot form a cycle.
    let _source_permit = st.launch_gate.acquire_session(session_id).await;
    let _lifecycle = crate::runtime::LIFECYCLE_LOCK.lock().await;
    let Some((current_session, _current_branch)) =
        session_mod::with_branch(&st.db, session_id).await?
    else {
        return Err(anyhow!("session not found"));
    };
    let session = &current_session;
    let _profile_permit = st.launch_gate.acquire_profile(&session.profile).await;
    let Some((current_session, current_branch)) =
        session_mod::with_branch(&st.db, session_id).await?
    else {
        return Err(anyhow!("session not found"));
    };
    let refreshed = release_abandoned_transition_locked(&st.db, &current_session).await?;
    let session = &refreshed;
    let branch = &current_branch;
    require_no_transition(session)?;
    if session.status == "archived" {
        return Err(anyhow!(Refusal::Conflict(
            "session is archived — recover it to rebuild the worktree".to_string()
        )));
    }
    if session.status == "done" {
        return Err(anyhow!(Refusal::Conflict(
            "session is done and cannot be adopted".to_string()
        )));
    }
    // Dormancy belongs to wake: adopt is for a runtime that was lost, and a
    // dormant row's missing runtime is the point. Routing dormancy through
    // adoption would bypass wake's guards (and its live-driver settle).
    if session_mod::is_suspended(&session.status) {
        return Err(anyhow!(Refusal::Conflict(
            "session is suspended — `sessions.wake` is its inverse; adopt is for orphaned runtimes"
                .to_string()
        )));
    }
    // A session that is already driveable (orphaned status but a live ACP
    // driver) is settled here rather than routed through `adopt_acp`, which
    // would 409 on it. Settle before claiming a transition — the
    // reconciliation is fenced on the row being unowned.
    if session.protocol == "acp"
        && session.status == "orphaned"
        && settle_reattached_session(st, &session.id, &branch.id).await
    {
        tracing::info!(session = %session.id, branch = %branch.id,
            "adopt reconciled an orphaned row against its live ACP driver");
        return Ok(());
    }
    let profile = require_session_profile_lifetime(&st.db, session).await?;
    require_resume_capacity(&st.db, session, &profile).await?;
    let custom_agent = stamped_custom_agent(session)?;
    require_branch_slot_free(st, session, branch).await?;
    // Adoption is operator activity: refresh the idle anchor so an old session
    // brought back is not suspended as stale on the next monitor tick. Before
    // the transition is claimed, so a failed write aborts the adoption
    // cleanly instead of stranding a published `adopting` marker.
    session_mod::touch(&st.db, &session.id).await?;
    if !session_mod::begin_transition(&st.db, &session.id, "adopting", "Preparing adoption").await?
    {
        return Err(anyhow!(Refusal::Conflict(
            "another lifecycle transition already owns this session".to_string()
        )));
    }
    record_transition(st, branch, "adopting", "Preparing adoption").await;

    let result: Result<()> = async {
        transition_step(st, session, branch, "adopting", "Resuming agent").await?;
        if session.protocol == "acp" {
            return adopt_acp(
            st,
            session,
            branch,
            "session adopted",
            custom_agent.as_ref(),
        )
        .await;
        }
        tracing::info!(session = %session.id, branch = %branch.id, "adopting orphaned session");
        if backend::has_session(&session.term_session).await {
            return Err(anyhow!(Refusal::Conflict(
                "session already has a running terminal process".to_string(),
            )));
        }
        let work_dir = PathBuf::from(&session.work_dir);
        if !work_dir.exists() {
            return Err(anyhow!(Refusal::Invalid(format!(
                "worktree {} no longer exists on disk — cannot adopt",
                session.work_dir
            ))));
        }
        tracing::debug!(session = %session.id, work_dir = %work_dir.display(), "adopt preflight checks passed");
        // The post-flip conversion: a terminal session whose builtin runtime now
        // declares acp is adopted *into* acp rather than back onto a PTY.
        let runtime = session.agent_kind.clone();
        let declares_acp = session.launch_snapshot.trim().is_empty()
            && matches!(
                agent::metadata_for(&st.db, &runtime).await?,
                Some(meta) if meta.builtin && meta.protocol == "acp"
            );
        if declares_acp {
            return adopt_terminal_into_acp(st, session, branch, &runtime).await;
        }
        resume_agent(
            st,
            session,
            branch,
            "session adopted",
            custom_agent.as_ref(),
        )
        .await
    }
    .await;
    let cleared = session_mod::clear_transition(&st.db, &session.id, "adopting").await;
    match (result, cleared) {
        (Ok(()), Ok(true)) => Ok(()),
        (Ok(()), Ok(false)) => Err(anyhow!("adoption lost ownership of its transition")),
        (Ok(()), Err(error)) => Err(error),
        (Err(error), Ok(true)) => Err(error),
        (Err(error), Ok(false)) => {
            tracing::warn!(session = %session.id, "adoption error cleanup no longer owned its transition");
            Err(error)
        }
        (Err(error), Err(cleanup)) => {
            tracing::warn!(session = %session.id, %cleanup, "adoption error cleanup could not clear its transition");
            Err(error)
        }
    }
}

/// Convert an orphaned terminal session to ACP on adopt: respawn as a relay +
/// adapter, reopening claude's own on-disk conversation via `session/load` when
/// one is recorded for the worktree (else a fresh session re-oriented from the
/// goal file). The chat journal starts empty either way — a load replay is
/// suppressed, and the terminal era lives in the captured transcript — but the
/// agent-side context survives in full. The acp task's handshake stamps the row
/// (`protocol='acp'` + the adapter session id) once the reopen acks.
pub async fn adopt_terminal_into_acp(
    st: &AppState,
    session: &Session,
    branch: &Branch,
    runtime: &str,
) -> Result<()> {
    tracing::info!(session = %session.id, branch = %branch.id, runtime = %runtime,
        "adopting terminal session into acp");
    let work_dir = PathBuf::from(&session.work_dir);
    let repo_root = PathBuf::from(&branch.repo_root);
    let mut extra_env = resume_environment(st, session, &repo_root).await;
    rotate_session_token(&st.db, session, &mut extra_env).await?;
    let run_dir = db::run_dir(&session.id);
    let primer_file = stamped_primer_file(&run_dir, &session.policy_prelude);
    let goal_file = {
        let f = run_dir.join("goal.txt");
        f.exists().then_some(f)
    };
    // A fresh relay: no spool cursor, no in-flight turn.
    session_mod::set_ack_seq(&st.db, &session.id, 0).await.ok();
    session_mod::set_inflight(&st.db, &session.id, None)
        .await
        .ok();
    let open = if runtime == "claude" {
        match agent::claude_projects_dir()
            .and_then(|d| agent::latest_claude_session_id(&d, &work_dir))
        {
            Some(id) => {
                tracing::info!(session = %session.id, claude_session = %id,
                    "reopening claude's on-disk conversation");
                agent::AcpOpen::Load(id)
            }
            None => agent::AcpOpen::Fresh,
        }
    } else {
        agent::AcpOpen::Fresh
    };
    let fast = snapshot_fast(session);
    let launch = agent::build_acp_launch(
        &st.db,
        &agent::AcpLaunchSpec {
            session_id: &session.id,
            branch_id: &branch.id,
            runtime,
            work_dir: &work_dir,
            server_addr: &st.addr,
            model: &session.model,
            effort: &session.effort,
            fast: &fast,
            goal_file: goal_file.as_deref(),
            primer_file: primer_file.as_deref(),
            extra_env: &extra_env,
            env_clear: session.policy_env_clear,
            // Terminal rows carry no mode; on adoption they take the acp default.
            mode: agent::DEFAULT_ACP_MODE,
            mode_from_live: false,
            prelude: &session.policy_prelude,
            restricted: session.policy_restricted,
            allowed_tools: &session.policy_allowed_tools,
            mcp_access: &session.policy_mcp_access,
            custom: None,
        },
        open,
    )
    .await
    .map_err(|e| anyhow!(e.to_string()))?;
    crate::acp::start(&st.acp_ctx(), &session.id, launch)
        .await
        .map_err(|e| anyhow!(e.to_string()))?;
    session_mod::set_status(&st.db, &session.id, "running").await?;
    events::record(
        &st.db,
        &st.bus,
        &branch.id,
        "status",
        json!({ "status": "running", "reason": "session adopted into acp" }),
    )
    .await
    .ok();
    Ok(())
}

/// Restore an orphaned session that has a live ACP driver.
pub async fn settle_reattached_session(st: &AppState, session_id: &str, branch_id: &str) -> bool {
    if !st.acp.is_live(session_id) {
        return false;
    }
    match session_mod::clear_orphaned_after_reattach(&st.db, session_id).await {
        Ok(false) => false,
        Ok(true) => {
            crate::status::clear_acp_failure(&st.db, &st.bus, branch_id).await;
            if let Err(error) = events::record(
                &st.db,
                &st.bus,
                branch_id,
                "status",
                json!({ "status": "running", "reason": "ACP runtime reattached" }),
            )
            .await
            {
                tracing::warn!(session = %session_id, %error,
                    "could not record the restored session status");
            }
            true
        }
        Err(error) => {
            tracing::warn!(session = %session_id, %error,
                "reattached the ACP runtime but could not restore the session status");
            false
        }
    }
}

/// Whether the adapter itself advertised this mode id, per the metadata the
/// live session persisted. An advertised id is replayed verbatim on respawn:
/// the adapter is the authority on its own vocabulary, and a mode it added
/// (an Opencode primary agent, say) must survive without Loom listing it.
async fn adapter_advertises_mode(st: &AppState, session: &Session, mode: &str) -> bool {
    let Ok(Some(raw)) = session_mod::get_acp_metadata(&st.db, &session.id).await else {
        return false;
    };
    let Ok(metadata) = serde_json::from_str::<Value>(&raw) else {
        return false;
    };
    metadata
        .get("modes")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .any(|entry| entry.get("id").and_then(Value::as_str) == Some(mode))
}

/// Adopt an ACP session: respawn its relay + adapter and reopen the conversation.
/// When the relay supervisor is still alive but loom has no task for it (a crashed
/// task), re-attach ([`crate::acp::attach`]). When the relay is gone, respawn
/// it and reopen via `session/load` (the adapter advertised `loadSession` and we
/// have its id), falling back to a fresh session re-oriented from the goal file.
pub async fn adopt_acp(
    st: &AppState,
    session: &Session,
    branch: &Branch,
    reason: &str,
    custom_agent: Option<&custom_agents::CustomAgent>,
) -> Result<()> {
    tracing::info!(session = %session.id, branch = %branch.id, "adopting acp session");
    if st.acp.is_live(&session.id) {
        return Err(anyhow!(Refusal::Conflict(
            "session already has a live ACP task".to_string()
        )));
    }
    let work_dir = PathBuf::from(&session.work_dir);
    if !work_dir.exists() {
        return Err(anyhow!(Refusal::Conflict(format!(
            "worktree {} no longer exists on disk — cannot adopt",
            session.work_dir
        ))));
    }

    if backend::has_session(&session.term_session).await {
        // The relay outlived a crashed task — re-attach from the persisted cursor.
        tracing::info!(session = %session.id, "acp relay alive; re-attaching");
        crate::acp::attach(&st.acp_ctx(), &session.id)
            .await
            .map_err(|e| anyhow!(e.to_string()))?;
    } else {
        // The relay is gone — respawn the adapter and reopen the conversation.
        let repo_root = PathBuf::from(&branch.repo_root);
        let mut extra_env = resume_environment(st, session, &repo_root).await;
        rotate_session_token(&st.db, session, &mut extra_env).await?;
        let runtime = session.agent_kind.clone();
        let (primer_file, goal_file) = resume_prompt_files(st, session, branch).await;
        let persisted_mode = session.current_mode.clone().filter(|m| !m.is_empty());
        let mode_from_live = match &persisted_mode {
            Some(mode) => adapter_advertises_mode(st, session, mode).await,
            None => false,
        };
        let mode = persisted_mode.unwrap_or_else(|| agent::DEFAULT_ACP_MODE.to_string());
        // A respawned relay has a fresh spool (seq 1..) and no in-flight turn —
        // reset the persisted cursor + inflight so a later attach replays cleanly.
        session_mod::set_ack_seq(&st.db, &session.id, 0).await.ok();
        session_mod::set_inflight(&st.db, &session.id, None)
            .await
            .ok();
        // Reopen via session/load where the adapter advertised it and we have
        // an id; otherwise a fresh session re-oriented from the goal file.
        let open = match session.acp_session_id.as_deref().filter(|s| !s.is_empty()) {
            Some(id) => agent::AcpOpen::Load(id.to_string()),
            None => agent::AcpOpen::Fresh,
        };
        let fast = snapshot_fast(session);
        let launch = agent::build_acp_launch(
            &st.db,
            &agent::AcpLaunchSpec {
                session_id: &session.id,
                branch_id: &branch.id,
                runtime: &runtime,
                work_dir: &work_dir,
                server_addr: &st.addr,
                model: &session.model,
                effort: &session.effort,
                fast: &fast,
                goal_file: goal_file.as_deref(),
                primer_file: primer_file.as_deref(),
                extra_env: &extra_env,
                env_clear: session.policy_env_clear,
                mode: &mode,
                mode_from_live,
                prelude: &session.policy_prelude,
                restricted: session.policy_restricted,
                allowed_tools: &session.policy_allowed_tools,
                mcp_access: &session.policy_mcp_access,
                custom: custom_agent,
            },
            open,
        )
        .await
        .map_err(|e| anyhow!(e.to_string()))?;
        crate::acp::start(&st.acp_ctx(), &session.id, launch)
            .await
            .map_err(|e| anyhow!(e.to_string()))?;
    }

    // A re-adopted ACP session is live again — mark it running.
    let status = agent::initial_status(&st.db, &session.agent_kind).await;
    session_mod::set_status(&st.db, &session.id, status).await?;
    crate::status::clear_acp_failure(&st.db, &st.bus, &branch.id).await;
    events::record(
        &st.db,
        &st.bus,
        &branch.id,
        "status",
        json!({ "status": status, "reason": reason }),
    )
    .await
    .ok();
    tracing::info!(session = %session.id, branch = %branch.id, "acp session adopted");
    Ok(())
}

async fn mark_failed_acp_recovery_orphaned(st: &AppState, session_id: &str, branch_id: &str) {
    match session_mod::mark_orphaned(&st.db, session_id).await {
        Ok(true) => {
            events::record(
                &st.db,
                &st.bus,
                branch_id,
                "status",
                json!({ "status": "orphaned", "reason": "session runtime recovery failed" }),
            )
            .await
            .ok();
        }
        Ok(false) => {}
        Err(error) => {
            tracing::warn!(
                session = %session_id,
                %error,
                "failed ACP recovery could not mark the session orphaned"
            );
        }
    }
}

async fn settle_abandoned_acp_turn(
    st: &AppState,
    session_id: &str,
    abandoned_turn: Option<i64>,
) -> Result<()> {
    if let Some(turn) = abandoned_turn {
        crate::chat::close_abandoned_turn(&st.db, session_id, turn).await?;
    }
    // The clear form of the fenced write: settle paths may always clean up.
    session_mod::set_inflight(&st.db, session_id, None)
        .await
        .map(|_| ())
}

/// Restart the provider behind a live ACP session without touching its worktree,
/// branch, or canonical journal.
///
/// A provider can remain alive while every new `session/prompt` fails. Ordinary
/// adoption cannot repair that state because both the Loom-side task and relay
/// still exist. Recovery deliberately retires both, closes any abandoned turn,
/// and lets [`adopt_acp`] reopen the provider session through `session/load`.
pub async fn recover_acp_runtime(st: &AppState, session: &Session) -> Result<()> {
    let _source_permit = st.launch_gate.acquire_session(&session.id).await;
    let _lifecycle = crate::runtime::LIFECYCLE_LOCK.lock().await;
    let Some((current_session, _current_branch)) =
        session_mod::with_branch(&st.db, &session.id).await?
    else {
        return Err(anyhow!("session not found"));
    };
    let refreshed = release_abandoned_transition_locked(&st.db, &current_session).await?;
    let session = &refreshed;
    require_no_transition(session)?;
    if session.protocol != "acp" {
        return Err(anyhow!(Refusal::Conflict(
            "runtime recovery is available only for ACP sessions".to_string()
        )));
    }
    if !matches!(session.status.as_str(), "running" | "orphaned") {
        return Err(anyhow!(Refusal::Conflict(format!(
            "session is '{}' — runtime recovery requires a live or orphaned ACP session",
            session.status
        ))));
    }

    let _profile_permit = st.launch_gate.acquire_profile(&session.profile).await;
    let Some((current_session, current_branch)) =
        session_mod::with_branch(&st.db, &session.id).await?
    else {
        return Err(anyhow!("session not found"));
    };
    let session = &current_session;
    let branch = &current_branch;
    require_no_transition(session)?;
    if session.protocol != "acp" || !matches!(session.status.as_str(), "running" | "orphaned") {
        return Err(anyhow!(Refusal::Conflict(
            "session changed before runtime recovery could start".to_string()
        )));
    }
    let profile = require_session_profile_lifetime(&st.db, session).await?;
    require_resume_capacity(&st.db, session, &profile).await?;
    require_branch_slot_free(st, session, branch).await?;
    let custom_agent = stamped_custom_agent(session)?;

    tracing::info!(
        session = %session.id,
        branch = %branch.id,
        "recovering ACP runtime"
    );

    // Fence new route lookups before teardown. A task that was stuck inside its
    // adapter may never observe the command channel closing, so the relay kill
    // below remains the authoritative stop.
    st.acp.stop(&session.id);
    let latest = session_mod::get(&st.db, &session.id)
        .await?
        .ok_or_else(|| anyhow!("session not found"))?;
    let abandoned_turn = session_mod::acp_inflight_turn(&latest);

    if let Err(error) = backend::kill_session_and_wait(&session.term_session).await {
        // A failed kill may leave the original provider usable. Restore its
        // Loom-side driver with its original in-flight state rather than turn a
        // recoverable provider into a guaranteed zombie.
        if backend::has_session(&session.term_session).await {
            if let Err(attach) = crate::acp::attach(&st.acp_ctx(), &session.id).await {
                mark_failed_acp_recovery_orphaned(st, &session.id, &branch.id).await;
                return Err(anyhow!(
                    "ACP runtime teardown failed ({error}); the surviving provider could not be reattached ({attach})"
                ));
            }
        } else {
            let cleanup = settle_abandoned_acp_turn(st, &session.id, abandoned_turn).await;
            mark_failed_acp_recovery_orphaned(st, &session.id, &branch.id).await;
            if let Err(cleanup) = cleanup {
                return Err(anyhow!(
                    "ACP runtime teardown failed ({error}); abandoned-turn cleanup also failed ({cleanup})"
                ));
            }
        }
        return Err(anyhow!("ACP runtime teardown failed: {error}"));
    }

    let cleanup = settle_abandoned_acp_turn(st, &session.id, abandoned_turn).await;
    if let Err(error) = cleanup {
        mark_failed_acp_recovery_orphaned(st, &session.id, &branch.id).await;
        return Err(error.context("cleaning up the abandoned ACP turn during runtime recovery"));
    }

    if let Err(error) = adopt_acp(
        st,
        session,
        branch,
        "session runtime recovered",
        custom_agent.as_ref(),
    )
    .await
    {
        mark_failed_acp_recovery_orphaned(st, &session.id, &branch.id).await;
        return Err(error);
    }

    tracing::info!(
        session = %session.id,
        branch = %branch.id,
        "ACP runtime recovered"
    );
    Ok(())
}

pub fn stamped_primer_file(run_dir: &std::path::Path, prelude: &str) -> Option<PathBuf> {
    if prelude != "weaver" {
        return None;
    }
    let file = run_dir.join("primer.txt");
    file.exists().then_some(file)
}

/// Resolve the persisted primer/goal files used to resume either backend. Refresh
/// the positional goal from the authoritative branch artifact first: an ACP
/// adapter that cannot load its old provider session falls back to this prompt in
/// exactly the same way as a native terminal resume.
pub async fn resume_prompt_files(
    st: &AppState,
    session: &Session,
    branch: &Branch,
) -> (Option<PathBuf>, Option<PathBuf>) {
    let run_dir = db::run_dir(&session.id);
    let primer_file = stamped_primer_file(&run_dir, &session.policy_prelude);
    let goal_file = {
        let f = run_dir.join("goal.txt");
        if f.exists() {
            match branch_mod::current_goal(&st.db, branch).await {
                Ok(goal) => {
                    if let Err(e) = tokio::fs::write(&f, &goal).await {
                        tracing::warn!(error = %e, "failed to refresh goal.txt on resume");
                    }
                }
                Err(e) => tracing::warn!(error = %e, "failed to read goal for resume refresh"),
            }
            tracing::debug!(session = %session.id, "refreshed goal file for resume");
            Some(f)
        } else {
            None
        }
    };
    (primer_file, goal_file)
}

/// Re-launch a session's agent in a worktree that already exists on disk: the
/// shared tail of [`adopt`] (orphaned → resume) and [`recover`] (archived →
/// rebuild the worktree, then resume). `reason` is the status event's reason
/// string. Setup is never re-run here — the worktree is already provisioned; this
/// only resumes the agent (Claude via `--continue`, so it reloads its prior
/// conversation from the same cwd).
pub async fn resume_agent(
    st: &AppState,
    session: &Session,
    branch: &Branch,
    reason: &str,
    custom_agent: Option<&custom_agents::CustomAgent>,
) -> Result<()> {
    tracing::info!(session = %session.id, branch = %branch.id, reason = %reason, "resuming agent");
    let work_dir = PathBuf::from(&session.work_dir);
    // Restore the persisted positional prompt and any optional system primer.
    let (primer_file, goal_file) = resume_prompt_files(st, session, branch).await;
    // Rebuild the profile and repository tool environment for the resumed session.
    let repo_root = PathBuf::from(&branch.repo_root);
    let mut extra_env = resume_environment(st, session, &repo_root).await;
    rotate_session_token(&st.db, session, &mut extra_env).await?;
    let runtime = session.agent_kind.clone();
    tracing::info!(session = %session.id, branch = %branch.id, runtime = %runtime, work_dir = %work_dir.display(), "relaunching agent terminal for resume");
    agent::launch(
        &st.db,
        &agent::LaunchSpec {
            branch_id: &branch.id,
            runtime: &runtime,
            work_dir: &work_dir,
            term_session: &session.term_session,
            goal_file: goal_file.as_deref(),
            primer_file: primer_file.as_deref(),
            prelude: &session.policy_prelude,
            server_addr: &st.addr,
            model: &session.model,
            effort: &session.effort,
            extra_env: &extra_env,
            env_clear: session.policy_env_clear,
            custom: custom_agent,
        },
        agent::LaunchMode::Adopt,
    )
    .await
    .map_err(|e| anyhow!(e.to_string()))?;
    tracing::debug!(session = %session.id, "agent terminal relaunched, resuming conversation");
    // A resumed agent is already established and live — mark it `running`.
    let status = agent::initial_status(&st.db, &runtime).await;
    session_mod::set_status(&st.db, &session.id, status).await?;
    events::record(
        &st.db,
        &st.bus,
        &branch.id,
        "status",
        json!({ "status": status, "reason": reason }),
    )
    .await
    .ok();
    tracing::info!(session = %session.id, branch = %branch.id, reason = %reason, "session resumed");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{transition_is_stale, TRANSITION_STALE_SECS};
    use chrono::{Duration, Utc};

    #[test]
    fn a_transition_this_process_owns_is_never_stale() {
        let now = Utc::now();
        let started = (now - Duration::seconds(TRANSITION_STALE_SECS * 10)).to_rfc3339();
        // Own work is bounded and completes or releases its own marker, so age
        // alone must never let a second operation run against it.
        assert!(!transition_is_stale(
            Some(&started),
            Some(4242),
            4242,
            true,
            now
        ));
    }

    #[test]
    fn a_transition_whose_owner_is_gone_is_stale_immediately() {
        let now = Utc::now();
        let started = now.to_rfc3339();
        assert!(transition_is_stale(
            Some(&started),
            Some(4242),
            7,
            false,
            now
        ));
    }

    #[test]
    fn a_live_foreign_owner_keeps_its_transition_until_the_deadline() {
        let now = Utc::now();
        let fresh = (now - Duration::seconds(TRANSITION_STALE_SECS - 1)).to_rfc3339();
        // A rolling restart drains the old generation; its in-flight teardown
        // owns the session until it has plainly outlived any real operation.
        assert!(!transition_is_stale(Some(&fresh), Some(4242), 7, true, now));

        let old = (now - Duration::seconds(TRANSITION_STALE_SECS)).to_rfc3339();
        assert!(transition_is_stale(Some(&old), Some(4242), 7, true, now));
    }

    #[test]
    fn an_unreadable_start_time_is_stale_rather_than_permanent() {
        let now = Utc::now();
        assert!(transition_is_stale(None, Some(4242), 7, true, now));
        assert!(transition_is_stale(
            Some("not a timestamp"),
            None,
            7,
            true,
            now
        ));
    }
}
