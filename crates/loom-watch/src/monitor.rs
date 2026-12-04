//! Background task: detects when a session's terminal has ended and consumes the
//! event rows the `weaver` CLI writes — `hook` events (Claude lifecycle) and
//! `tag` events (`loom status` writing the `attention` tag) — reflecting
//! them onto the session and the dashboard.
//!
//! The browser terminal (xterm.js over a PTY) is the live-screen surface; this
//! loop no longer pushes a `screen` mirror to clients. It still `capture`s the
//! pane internally to hash for activity (last-activity) and orphan detection.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use serde_json::json;

use crate::session::{self as session_mod, Session, SessionLiveness};
use crate::AppState;
use crate::{backend, events};
use weaver_core::branch as branch_mod;
use weaver_core::config as core_config;
use weaver_core::tags;
use weaver_core::BoxFut;

const TICK: Duration = Duration::from_millis(1500);
const RUNTIME_START_GRACE_SECS: i64 = 60;
const RUNTIME_LOSS_GRACE: Duration = Duration::from_secs(60);
/// A deferred launch's provisioning task owns the row until its agent starts,
/// and a fresh clone can take minutes — far past `RUNTIME_START_GRACE_SECS`.
/// A supervisor-less `launching` row older than this is a launch that died
/// with the server, not one in progress.
const LAUNCHING_GRACE_SECS: i64 = 900;

/// The retention reaper runs at most once every this many monitor ticks
/// (~90s at the 1.5s tick) — archiving is heavyweight next to the per-tick work.
const REAP_EVERY_TICKS: u32 = 60;

/// Neither reap trigger fires while the session's last activity is this recent.
/// Archiving destroys the worktree, so a session that just moved is never
/// reaped — even when its tracking issue has closed.
const REAP_GRACE_SECS: i64 = 900;

pub fn run(state: AppState) -> BoxFut<'static, ()> {
    Box::pin(run_inner(state))
}

async fn run_inner(state: AppState) {
    let mut screen_hash: HashMap<String, u64> = HashMap::new();
    let mut missing_since: HashMap<String, Instant> = HashMap::new();
    // The session ids the monitor has already announced `stale` for, so a
    // session that stays quiet is announced once (edge-detected), not every
    // tick. A session leaves the set the moment its activity advances; it is
    // pruned with `screen_hash` when the session leaves the liveness walk.
    let mut stale_seen: HashSet<String> = HashSet::new();
    // Watermark: process every event written after this id, then advance.
    let mut last_event = events::max_id(&state.db).await.unwrap_or(0);
    // Ticks since the retention reaper last ran (see [`REAP_EVERY_TICKS`]).
    let mut reap_tick: u32 = 0;
    tracing::info!(tick_ms = TICK.as_millis() as u64, "monitor loop started");

    loop {
        tokio::time::sleep(TICK).await;

        // 1. Consume any new event rows and reflect them on the relevant
        //    session / branch.
        match events::since(&state.db, last_event).await {
            Ok(new_events) => {
                for ev in new_events {
                    last_event = last_event.max(ev.id);
                    match ev.kind.as_str() {
                        // A `tag` write — `loom status` (the agent's
                        // `attention`), a watch's `triage`, or any free-form
                        // key — or an `artifact_written` from `loom artifact
                        // write`: recorded daemon-less by the CLI, so it never
                        // touched the bus. Re-broadcast so live dashboards refresh
                        // the badge, pill, or artifact list; nothing else to do.
                        "tag" | "artifact_written" => {
                            state.bus.publish(ev.clone());
                            continue;
                        }
                        "hook" => {}
                        _ => continue,
                    }
                    let kind = ev
                        .data
                        .get("event")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    if kind.is_empty() {
                        continue;
                    }
                    last_event = apply_hook(&state, &ev.branch_id, &kind)
                        .await
                        .unwrap_or(last_event);
                }
            }
            Err(e) => tracing::warn!("monitor: reading new events failed: {e}"),
        }

        // 2. Check runtime liveness and stillness for active sessions.
        let sessions = match session_mod::list_active_liveness(&state.db).await {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!("monitor: listing sessions failed: {e}");
                continue;
            }
        };
        let mut alive: HashSet<String> = HashSet::new();
        tracing::debug!(sessions = sessions.len(), "monitor tick: session walk");

        // Edge-detect no-activity staleness once per walk, gated on the
        // watch master switch (no consumer ⇒ no point emitting). The
        // threshold and `now` are read once and shared across the walk.
        let stale_enabled = core_config::get_bool(
            &state.db,
            "watch.enabled",
            core_config::DEFAULT_WATCH_ENABLED,
        )
        .await;
        let stale_after = core_config::get(&state.db, "watch.stale_after_secs")
            .await
            .and_then(|v| v.trim().parse::<i64>().ok())
            .unwrap_or(core_config::DEFAULT_WATCH_STALE_AFTER_SECS);
        let now = Utc::now();

        for session in &sessions {
            alive.insert(session.id.clone());
            // Deliberate dormancy is neither stale nor orphaned: its missing
            // runtime is the point, and watch staleness must not nag a
            // session the operator parked on purpose.
            if session_mod::is_suspended(&session.status) {
                missing_since.remove(&session.id);
                continue;
            }

            // Staleness: emit `stale` exactly on the not-stale → stale edge.
            if stale_enabled {
                last_event = detect_stale(
                    &state,
                    session,
                    stale_after,
                    now,
                    &mut stale_seen,
                    last_event,
                )
                .await;
            }
            if session.status == "launching" {
                // The provisioning task owns this row while it runs; the
                // supervisor only exists once the agent starts. Within the
                // grace, leave it alone; past it, the launch died with its
                // task (a server restart mid-provision) and there is no
                // runtime to adopt — settle it as an error instead of
                // marking it orphaned.
                if launching_in_flight(&session.created_at, now) {
                    continue;
                }
                // A live task outranks the grace: the in-process launch
                // registry proves the provisioning is merely slow (a long
                // clone, a slow handshake) rather than dead. It empties on
                // restart, which is exactly when rows really do get
                // stranded.
                if state.live_launches.contains(&session.id).await {
                    tracing::debug!(id = %session.id, "launch past grace is still provisioning in-process; leaving it alone");
                    continue;
                }
                // Fenced on `launching` alone: a task that finished, or an
                // operator action, in the meantime wins.
                match session_mod::settle_abandoned_launch(&state.db, &session.id).await {
                    Ok(true) => {}
                    Ok(false) => continue,
                    Err(error) => {
                        tracing::warn!(id = %session.id, %error, "could not settle an abandoned launch");
                        continue;
                    }
                }
                tracing::info!(id = %session.id, "launch did not complete; marked error");
                // The request half minted a session token before responding;
                // nothing ever consumed it, so revoke it alongside the settle.
                crate::auth::revoke_session_tokens(&state.db, &session.id)
                    .await
                    .ok();
                let note = "Launch did not complete — the server likely restarted mid-provisioning. Relaunch this session or remove it."
                    .to_string();
                tags::set(
                    &state.db,
                    &session.branch_id,
                    tags::ATTENTION_KEY,
                    "blocked",
                    &note,
                    "loom",
                )
                .await
                .ok();
                events::record_tag(
                    &state.db,
                    &state.bus,
                    &session.branch_id,
                    tags::ATTENTION_KEY,
                    "blocked",
                    &note,
                    "loom",
                )
                .await
                .ok();
                let _ = events::record(
                    &state.db,
                    &state.bus,
                    &session.branch_id,
                    "status",
                    json!({ "status": "error", "reason": "launch did not complete" }),
                )
                .await;
                continue;
            }
            if runtime_starting(&session.created_at, now) {
                missing_since.remove(&session.id);
                continue;
            }
            let reachable = backend::has_session(&session.term_session).await;
            // Wake, adopt, and suspend own the runtime while a transition is
            // in progress. A new probe after the transition gets a fresh grace
            // window even if the previous runtime was already unresponsive.
            let can_mark_orphaned =
                session.status != "orphaned" && session.lifecycle_transition.is_none();
            let runtime_lost = if can_mark_orphaned {
                observe_runtime(&mut missing_since, &session.id, reachable, Instant::now())
            } else {
                missing_since.remove(&session.id);
                false
            };
            if !reachable {
                if !runtime_lost {
                    continue;
                }
                match session_mod::mark_orphaned(&state.db, &session.id).await {
                    Ok(true) => {
                        tracing::info!(
                            id = %session.id,
                            term_session = %session.term_session,
                            "terminal session ended; marked orphaned"
                        );
                        let _ = events::record(
                            &state.db,
                            &state.bus,
                            &session.branch_id,
                            "status",
                            json!({ "status": "orphaned", "reason": "terminal session ended" }),
                        )
                        .await;
                        last_event = events::max_id(&state.db).await.unwrap_or(last_event);
                    }
                    Ok(false) => tracing::debug!(
                        id = %session.id,
                        snapshot_status = %session.status,
                        "session no longer eligible for orphan transition"
                    ),
                    Err(e) => tracing::warn!(
                        id = %session.id,
                        error = %e,
                        "could not mark ended terminal session orphaned"
                    ),
                }
                continue;
            }

            // An ACP (relay) session has no vt100 screen to hash — the acp task
            // stamps its own activity from the adapter's frame stream. Skip the
            // capture.
            if session.protocol == "acp" {
                continue;
            }
            // Hash the pane to detect activity and bump `last_activity_at`.
            // Inferred working→idle demotion is gone: liveness is all we can
            // know, and the agent reports the rest via `loom status`.
            let screen = match backend::capture(&session.term_session, 0).await {
                Ok(screen) => screen,
                Err(error) => {
                    tracing::debug!(id = %session.id, %error, "terminal activity sample failed");
                    continue;
                }
            };
            let h = hash(&normalize_screen(&screen));
            // The first successful capture after startup establishes a baseline.
            if screen_hash
                .insert(session.id.clone(), h)
                .is_some_and(|previous| previous != h)
            {
                tracing::debug!(id = %session.id, "activity detected; touching session");
                let _ = session_mod::touch(&state.db, &session.id).await;
            }
        }

        screen_hash.retain(|k, _| alive.contains(k));
        stale_seen.retain(|k| alive.contains(k));
        missing_since.retain(|k, _| alive.contains(k));

        // 3. Retention: suspend long-idle ordinary sessions (freeing their
        //    runtime's memory), then reap archived-tier TTLs — on a slower
        //    cadence than the tick.
        reap_tick += 1;
        if reap_tick >= REAP_EVERY_TICKS {
            reap_tick = 0;
            // Take over any transition whose owner died mid-teardown. Recovery
            // also runs at startup; on this cadence a session stops needing a
            // server restart to be archivable again.
            crate::lifecycle::reconcile_interrupted_transitions(&state).await;
            // Retention needs the launch policy; keep those full-row reads on
            // the maintenance cadence rather than every liveness tick.
            let sessions = match session_mod::list(&state.db).await {
                Ok(sessions) => sessions,
                Err(error) => {
                    tracing::warn!(%error, "monitor: listing sessions for retention failed");
                    continue;
                }
            };
            let slack_idle_archive_secs = core_config::get(&state.db, "slack.idle_archive_secs")
                .await
                .and_then(|value| value.trim().parse::<i64>().ok())
                .unwrap_or(core_config::DEFAULT_SLACK_IDLE_ARCHIVE_SECS);
            // Reap before suspending: a session already past its archive TTL
            // gets the one teardown that matters (the archive) rather than a
            // redundant runtime kill followed by a second status event for
            // the same row on the same tick. Both passes re-read the row
            // before acting, so a row the reaper archives here is skipped
            // by the suspend pass's fresh read.
            reap_sessions(&state, &sessions, slack_idle_archive_secs, now).await;
            let idle_suspend_secs = core_config::get(&state.db, "session.idle_suspend_secs")
                .await
                .and_then(|value| value.trim().parse::<i64>().ok())
                .unwrap_or(core_config::DEFAULT_SESSION_IDLE_SUSPEND_SECS);
            suspend_sessions(&state, &sessions, idle_suspend_secs, now).await;
        }
    }
}

/// The pure suspend verdict for one session: a running, unmanaged, stable
/// session with no live ACP turn, idle past the configured threshold. Shares
/// the reaper's safety guards — a session that just moved is never suspended,
/// even when the operator sets a sub-grace threshold.
fn suspend_decision(session: &Session, idle_suspend_secs: i64, now: DateTime<Utc>) -> bool {
    idle_suspend_secs > 0
        && session.status == "running"
        && session.managed_by.is_none()
        && session.lifecycle_transition.is_none()
        && session.acp_inflight.is_none()
        && idle_secs(
            session.last_activity_at.as_deref(),
            &session.created_at,
            now,
        ) >= idle_suspend_secs.max(REAP_GRACE_SECS)
}

/// One suspend pass: stop the runtime of every session [`suspend_decision`]
/// convicts via the shared suspend path (runtime kill + the `status` event
/// that lands on SSE). Errors are logged, never fatal to a tick.
async fn suspend_sessions(
    state: &AppState,
    sessions: &[Session],
    idle_suspend_secs: i64,
    now: DateTime<Utc>,
) {
    if idle_suspend_secs <= 0 {
        return;
    }
    for session in sessions {
        if !suspend_decision(session, idle_suspend_secs, now) {
            continue;
        }
        // The snapshot can predate this same tick's walk, which touches any
        // session whose pane changed — re-convict on a fresh row so a session
        // that just started working is never suspended out from under it.
        let fresh = match session_mod::get(&state.db, &session.id).await {
            Ok(Some(fresh)) => fresh,
            Ok(None) => continue,
            Err(e) => {
                tracing::warn!(id = %session.id, error = %e, "suspend pass: session re-read failed");
                continue;
            }
        };
        if !suspend_decision(&fresh, idle_suspend_secs, now) {
            tracing::debug!(id = %session.id, "suspend pass: session became active again; skipping");
            continue;
        }
        let branch = match branch_mod::get(&state.db, &session.branch_id).await {
            Ok(Some(b)) => b,
            Ok(None) => {
                tracing::warn!(id = %session.id, branch = %session.branch_id,
                    "suspend pass: session's branch row is missing");
                continue;
            }
            Err(e) => {
                tracing::warn!(id = %session.id, error = %e, "suspend pass: branch lookup failed");
                continue;
            }
        };
        tracing::info!(id = %session.id, branch = %branch.branch,
            idle_secs = idle_secs(session.last_activity_at.as_deref(), &session.created_at, now),
            "suspending idle session");
        match crate::lifecycle::auto_suspend(state, session, &branch, |fresh| {
            suspend_decision(fresh, idle_suspend_secs, now)
        })
        .await
        {
            Ok(Some(warnings)) => {
                if warnings.is_empty() {
                    tracing::info!(id = %session.id, "suspend pass: idle session suspended");
                } else {
                    // The row reached `suspended`, but a warned-about stop
                    // means the memory saving may not have actually happened.
                    tracing::warn!(
                        id = %session.id,
                        warnings = ?warnings,
                        "suspend pass: idle session suspended with an unconfirmed runtime stop"
                    );
                }
            }
            Ok(None) => tracing::info!(
                id = %session.id,
                "suspend pass: automatic suspend skipped (opt-out tag or session state changed)"
            ),
            Err(e) => {
                tracing::warn!(id = %session.id, error = %e, "suspend pass: suspend failed")
            }
        }
    }
}

/// Why the retention reaper archives a session — [`reap_decision`]'s verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReapReason {
    /// The tracking issue an automation session was launched for has closed.
    IssueClosed,
    /// A completed scheduled agent has remained visible for five minutes.
    ScheduledDone,
    /// The session sat idle past its origin's configured TTL.
    IdleTtl,
}

/// Whether the reaper may consider `session` at all. Warm (watch-managed)
/// sessions are exempt infrastructure and archived rows are already gone from
/// the active fleet; every other stable session may carry an idle TTL.
fn reap_candidate(session: &Session) -> bool {
    session.managed_by.is_none()
        && session.status != "archived"
        && session.lifecycle_transition.is_none()
}

fn retention_issue_id(session: &Session) -> Option<i64> {
    if session.class != "automation" {
        return None;
    }
    session.tracking_issue_id
}

/// The pure reaper verdict for one session. `issue_closed` is the pre-fetched
/// status of the session's tracking issue (false when it has none), and
/// `idle_archive_secs <= 0` disables the TTL trigger. Both triggers share a
/// safety guard: no live ACP turn (`acp_inflight`; a terminal session's only
/// liveness signal is `last_activity_at` itself) and at least
/// [`REAP_GRACE_SECS`] of stillness for ordinary sessions. Completed scheduled
/// sessions use their shorter archive delay. Archiving destroys the worktree, so a
/// session that just moved is never reaped.
fn reap_decision(
    session: &Session,
    issue_closed: bool,
    idle_archive_secs: i64,
    now: DateTime<Utc>,
) -> Option<ReapReason> {
    if !reap_candidate(session) || session.acp_inflight.is_some() {
        return None;
    }
    let idle = idle_secs(
        session.last_activity_at.as_deref(),
        &session.created_at,
        now,
    );
    if session.origin == "watch" {
        return (matches!(session.status.as_str(), "done" | "error")
            && idle >= weaver_core::schedule::ARCHIVE_DELAY_SECS)
            .then_some(ReapReason::ScheduledDone);
    }
    if idle < REAP_GRACE_SECS {
        return None;
    }
    if issue_closed {
        return Some(ReapReason::IssueClosed);
    }
    if idle_archive_secs > 0 && idle >= idle_archive_secs {
        return Some(ReapReason::IdleTtl);
    }
    None
}

/// One reaper pass: archive every session [`reap_decision`] convicts via the
/// shared archive path (worktree teardown + transcript capture + the `status`
/// event that lands on SSE). Errors are logged, never fatal to a tick.
async fn reap_sessions(
    state: &AppState,
    sessions: &[Session],
    slack_idle_archive_secs: i64,
    now: DateTime<Utc>,
) {
    for session in sessions {
        if !reap_candidate(session) {
            continue;
        }
        let issue_closed = match retention_issue_id(session) {
            Some(issue_id) => match weaver_core::issue::get(&state.db, issue_id).await {
                Ok(issue) => issue.is_some_and(|i| i.status == "closed"),
                Err(e) => {
                    tracing::warn!(id = %session.id, issue = issue_id, error = %e,
                        "reaper: tracking issue lookup failed");
                    false
                }
            },
            None => false,
        };
        let ttl = if session.origin == "slack" {
            slack_idle_archive_secs
        } else {
            session.policy_idle_archive_secs.unwrap_or(0)
        };
        let Some(reason) = reap_decision(session, issue_closed, ttl, now) else {
            continue;
        };
        if reason == ReapReason::ScheduledDone {
            match crate::runs::list_for_session(&state.db, &session.id).await {
                Ok(runs)
                    if runs
                        .iter()
                        .any(|run| run.source == "watch" && run.status == "completed") => {}
                Ok(_) => continue,
                Err(error) => {
                    tracing::warn!(id = %session.id, %error, "reaper: scheduled result lookup failed");
                    continue;
                }
            }
        }
        let branch = match branch_mod::get(&state.db, &session.branch_id).await {
            Ok(Some(b)) => b,
            Ok(None) => {
                tracing::warn!(id = %session.id, branch = %session.branch_id,
                    "reaper: session's branch row is missing");
                continue;
            }
            Err(e) => {
                tracing::warn!(id = %session.id, error = %e, "reaper: branch lookup failed");
                continue;
            }
        };
        tracing::info!(id = %session.id, branch = %branch.branch, ?reason,
            "reaping session");
        match crate::lifecycle::auto_archive(state, session, &branch).await {
            Ok(Some(_)) => {}
            Ok(None) => tracing::info!(
                id = %session.id,
                "reaper: automatic archive disabled by session tag"
            ),
            Err(e) => {
                tracing::warn!(id = %session.id, error = %e, "reaper: archive failed")
            }
        }
    }
}

/// The time a session was last active: its `last_activity_at`, or its
/// `created_at` for a session that has never been touched. `None` when neither
/// timestamp parses (a corrupt row treated as "no anchor" rather than panicking).
fn activity_anchor(last_activity_at: Option<&str>, created_at: &str) -> Option<DateTime<Utc>> {
    last_activity_at.or(Some(created_at)).and_then(parse_iso)
}

/// Whether `session` has been idle for at least `after` seconds as of `now`.
///
/// A non-positive threshold means "stale immediately" — useful for tests and a
/// deliberate operator setting. A session with no recorded `last_activity_at`
/// (never touched) falls back to its `created_at`, so a session that was created
/// and never moved still goes stale.
pub fn is_stale(session: &SessionLiveness, after: i64, now: DateTime<Utc>) -> bool {
    let Some(anchor) = activity_anchor(session.last_activity_at.as_deref(), &session.created_at)
    else {
        return false;
    };
    (now - anchor).num_seconds() >= after
}

/// Emit a one-shot `stale` event on the not-stale → stale transition for one
/// session, edge-detected against `seen`. Returns the (possibly advanced) event
/// watermark so the monitor's own emission isn't reprocessed.
///
/// * Crosses into stale and not yet announced → record a branch-scoped `stale`
///   event (so a reactive trigger can resolve its repo) and remember the id.
/// * No longer stale (activity resumed) → forget the id, re-arming the edge.
///
/// Branch-scoped rather than system-scoped: the event carries the session's
/// branch so the dispatcher (`event_repo`) can repo-filter it.
pub async fn detect_stale(
    state: &AppState,
    session: &SessionLiveness,
    after: i64,
    now: DateTime<Utc>,
    seen: &mut HashSet<String>,
    last_event: i64,
) -> i64 {
    if is_stale(session, after, now) {
        if seen.insert(session.id.clone()) {
            let idle_secs = idle_secs(
                session.last_activity_at.as_deref(),
                &session.created_at,
                now,
            );
            tracing::info!(id = %session.id, idle_secs, "session marked stale");
            if events::record(
                &state.db,
                &state.bus,
                &session.branch_id,
                "stale",
                json!({ "session": session.id, "idle_secs": idle_secs }),
            )
            .await
            .is_ok()
            {
                return events::max_id(&state.db).await.unwrap_or(last_event);
            }
        }
    } else {
        // Activity resumed (or never crossed): re-arm the edge.
        if seen.remove(&session.id) {
            tracing::info!(id = %session.id, "session activity resumed; no longer stale");
        }
    }
    last_event
}

/// Seconds since the session's last activity (or creation), clamped at 0.
fn idle_secs(last_activity_at: Option<&str>, created_at: &str, now: DateTime<Utc>) -> i64 {
    activity_anchor(last_activity_at, created_at)
        .map(|t| (now - t).num_seconds().max(0))
        .unwrap_or(0)
}

/// Parse an ISO-8601 timestamp (the `weaver_core::db::now_iso` format) to UTC.
fn parse_iso(ts: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(ts)
        .ok()
        .map(|dt| dt.with_timezone(&Utc))
}

// A probe timeout and a lost supervisor both read as unreachable. Require
// sustained failure before labelling a live session detached under load.
fn observe_runtime(
    missing_since: &mut HashMap<String, Instant>,
    session_id: &str,
    reachable: bool,
    now: Instant,
) -> bool {
    if reachable {
        missing_since.remove(session_id);
        return false;
    }
    let first_failure = missing_since.entry(session_id.to_string()).or_insert(now);
    now.duration_since(*first_failure) >= RUNTIME_LOSS_GRACE
}

fn runtime_starting(created_at: &str, now: DateTime<Utc>) -> bool {
    parse_iso(created_at)
        .is_some_and(|created_at| (now - created_at).num_seconds() < RUNTIME_START_GRACE_SECS)
}

fn launching_in_flight(created_at: &str, now: DateTime<Utc>) -> bool {
    parse_iso(created_at)
        .is_some_and(|created_at| (now - created_at).num_seconds() < LAUNCHING_GRACE_SECS)
}

/// Reflect a Claude lifecycle hook (`working` / `waiting` / `idle`) onto the
/// active session and its branch, broadcasting only what actually changed.
/// Returns the new event watermark (it records its own bus events). `None` when
/// there is no active session for the branch.
///
/// Mapping rationale: the work hooks drive only liveness and a soothing idle
/// signal. A `working` / `waiting` / `idle` hook means the agent process is
/// alive → `running` (this also lifts a recovered `orphaned` session back to
/// `running`).
/// `session-start` is returned early below — it is recorded for the primer
/// injection (in the `loom hook` CLI) but the launch path owns the initial
/// status, so it carries no liveness or tag signal here. Beyond liveness:
///
/// * `working` (a prompt was submitted — the user is engaged) clears the calm
///   `idle` mark *and* the agent's `attention` tag back to calm: an engaged
///   agent is neither resting nor waiting on the user.
/// * `waiting` (a `Notification` lull) and `idle` (a turn ended) stamp the quiet
///   [`tags::IDLE_KEY`] mark — the soothing "resting, no one needed" state.
///   Crucially this is **not** loud, so a finished-but-fine agent no longer
///   reads as needing the user. They leave the agent's own `attention` tag
///   untouched (a loud self-report still wins the badge), and the status watch
///   may later replace this idle mark with a real loud status — or clear it —
///   once it judges the session genuinely needs a human.
///
/// We don't try to mechanically tell "truly idle" from "waiting on a sub-agent
/// or shell": the finished-turn hook is a good-enough idle signal, and the
/// status watch upgrades it when warranted.
async fn apply_hook(state: &AppState, branch_id: &str, kind: &str) -> Option<i64> {
    // Only the work-cycle hooks carry a status/tag signal here; `session-start`
    // and any unknown kind return early (they neither prove liveness nor mark a
    // tag).
    crate::status::lifecycle_mutations(kind)?;
    let session = session_mod::active_for_branch(&state.db, branch_id)
        .await
        .ok()??;

    // Belt-and-braces: an ACP session's working/idle edges come from the protocol
    // (the acp task drives them via `record_acp_lifecycle`), so a work-cycle hook
    // a user's own `.claude/settings.local.json` might still fire must NOT move an
    // ACP session's status or idle mark. Terminal sessions promote as before.
    if session.protocol == "acp" {
        return None;
    }
    crate::status::promote_lifecycle(&state.db, &state.bus, &session, kind).await
}

fn hash(s: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    s.hash(&mut hasher);
    hasher.finish()
}

/// Normalize a captured pane for stillness hashing so that a *resize* — which
/// changes the captured row count and pads/re-wraps lines — does not read as a
/// content change. With browser-driven `window-size latest`, an attached
/// client's size drives the captured geometry; without this normalization every
/// fit/resize/tab-open/tab-close would flip the hash, reset `still_ticks`, and
/// prevent a genuinely-idle non-hook agent from ever being marked idle. We strip
/// trailing whitespace per line and drop trailing blank rows.
fn normalize_screen(s: &str) -> String {
    let mut lines: Vec<&str> = s.lines().map(|l| l.trim_end()).collect();
    while matches!(lines.last(), Some(&"")) {
        lines.pop();
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::{
        is_stale, normalize_screen, observe_runtime, runtime_starting, Session, SessionLiveness,
    };
    use chrono::{Duration, Utc};
    use std::collections::HashMap;
    use std::time::{Duration as StdDuration, Instant};
    use weaver_core::tags;

    /// A bare `Session` with the given `last_activity_at`; only the timestamps
    /// matter for staleness.
    fn session_with_activity(last_activity_at: Option<&str>, created_at: &str) -> Session {
        Session {
            id: "s1".to_string(),
            branch_id: "b1".to_string(),
            work_dir: String::new(),
            term_session: String::new(),
            agent_kind: "shell".to_string(),
            model: String::new(),
            effort: String::new(),
            status: "running".to_string(),
            lifecycle_transition: None,
            lifecycle_step: None,
            lifecycle_transition_started_at: None,
            lifecycle_transition_owner_pid: None,
            github_repo: None,
            last_activity_at: last_activity_at.map(str::to_string),
            created_at: created_at.to_string(),
            parent_branch_id: None,
            managed_by: None,
            created_by: None,
            park: None,
            sort_order: None,
            protocol: "terminal".to_string(),
            acp_session_id: None,
            acp_ack_seq: 0,
            acp_driver_epoch: 0,
            acp_inflight: None,
            current_mode: None,
            origin: "user".to_string(),
            class: "interactive".to_string(),
            turn_count: 0,
            tracking_issue_id: None,
            profile: "default".to_string(),
            launch_mode: "auto".to_string(),
            profile_revision: 1,
            profile_lifetime: 1,
            policy_strict: false,
            policy_env_clear: false,
            policy_ambient_allowlist: "[]".to_string(),
            policy_idle_archive_secs: None,
            policy_turn_budget: 0,
            policy_prelude: "weaver".to_string(),
            policy_restricted: false,
            policy_github_repositories: "[]".to_string(),
            policy_allowed_tools: "[]".to_string(),
            policy_mcp_access: r#"{"selection":{"mode":"none","groups":[]},"capability_sets":[]}"#
                .to_string(),
            launch_snapshot: String::new(),
            creator_kind: "user".to_string(),
            creator_subject: "owner".to_string(),
            parent_session_id: None,
            automation_run_id: None,
            mutation_revision: 1,
            notes: String::new(),
        }
    }

    #[test]
    fn is_stale_crosses_the_threshold() {
        let now = Utc::now();
        let iso = |t: chrono::DateTime<Utc>| t.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string();

        // Active 10 minutes ago, threshold 30 minutes → not stale.
        let recent = session_with_activity(Some(&iso(now - Duration::minutes(10))), &iso(now));
        assert!(!is_stale(&SessionLiveness::from(&recent), 1800, now));

        // Active 40 minutes ago, threshold 30 minutes → stale.
        let old = session_with_activity(Some(&iso(now - Duration::minutes(40))), &iso(now));
        assert!(is_stale(&SessionLiveness::from(&old), 1800, now));

        // No recorded activity falls back to created_at.
        let never = session_with_activity(None, &iso(now - Duration::minutes(40)));
        assert!(is_stale(&SessionLiveness::from(&never), 1800, now));

        // A zero threshold means "stale immediately" (the test/operator knob).
        assert!(is_stale(&SessionLiveness::from(&recent), 0, now));

        // An unparseable timestamp is treated as not stale rather than panicking.
        let bad = session_with_activity(Some("not-a-time"), "also-bad");
        assert!(!is_stale(&SessionLiveness::from(&bad), 0, now));
    }

    #[test]
    fn orphan_detection_waits_for_runtime_startup() {
        let now = Utc::now();
        let iso = |time: chrono::DateTime<Utc>| time.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string();

        let starting = session_with_activity(None, &iso(now - Duration::seconds(59)));
        assert!(runtime_starting(&starting.created_at, now));

        let missing = session_with_activity(None, &iso(now - Duration::seconds(60)));
        assert!(!runtime_starting(&missing.created_at, now));
    }

    #[test]
    fn transient_probe_failures_do_not_orphan_a_session() {
        let start = Instant::now();
        let mut missing = HashMap::new();
        let mut probe = |reachable, seconds| {
            observe_runtime(
                &mut missing,
                "session",
                reachable,
                start + StdDuration::from_secs(seconds),
            )
        };

        assert!(!probe(false, 0));
        assert!(!probe(false, 59));
        assert!(!probe(true, 60));
        assert!(!probe(false, 61));
        assert!(!probe(false, 120));
        assert!(probe(false, 121));
    }

    #[test]
    fn a_launching_row_keeps_its_grace_then_reads_as_dead() {
        use super::launching_in_flight;
        let now = Utc::now();
        let iso = |time: chrono::DateTime<Utc>| time.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string();

        // A provisioning task mid-clone — minutes in, still within the grace.
        let provisioning = session_with_activity(None, &iso(now - Duration::minutes(3)));
        assert!(launching_in_flight(&provisioning.created_at, now));

        // A launch that died with the server: past the grace, nothing will
        // ever settle the row.
        let abandoned = session_with_activity(None, &iso(now - Duration::minutes(16)));
        assert!(!launching_in_flight(&abandoned.created_at, now));
    }

    #[test]
    fn suspend_decision_gates_the_idle_suspend_pass() {
        use super::{suspend_decision, REAP_GRACE_SECS};
        let now = Utc::now();
        let iso = |offset_secs: i64| {
            (now - Duration::seconds(offset_secs))
                .format("%Y-%m-%dT%H:%M:%S%.3fZ")
                .to_string()
        };

        // Off by default: no threshold, no suspension, however long the idle.
        let dormant = session_with_activity(Some(&iso(10 * 24 * 3600)), &iso(10 * 24 * 3600));
        assert!(!suspend_decision(&dormant, 0, now));

        // Running, ordinary, and idle past the threshold: the verdict is yes.
        let idle = session_with_activity(Some(&iso(2 * 3600)), &iso(2 * 3600));
        assert!(suspend_decision(&idle, 3600, now));

        // The reaper's grace floor applies even to a tiny threshold: a
        // session is never suspended within fifteen minutes of activity.
        let recent = session_with_activity(Some(&iso(600)), &iso(600));
        assert!(!suspend_decision(&recent, 60, now));
        assert_eq!(REAP_GRACE_SECS, 900);
        let past_grace = session_with_activity(Some(&iso(1000)), &iso(1000));
        assert!(suspend_decision(&past_grace, 60, now));

        // Only a live ordinary session is a candidate: dormancy, loss, and
        // not-yet-started rows keep their own states and remedies.
        for status in ["suspended", "orphaned", "created", "done", "error"] {
            let mut moved_on = session_with_activity(Some(&iso(2 * 3600)), &iso(2 * 3600));
            moved_on.status = status.to_string();
            assert!(
                !suspend_decision(&moved_on, 3600, now),
                "a {status} session is never a suspend candidate"
            );
        }

        // Mid-turn, mid-transition, and watch-managed sessions are all exempt.
        let mut mid_turn = session_with_activity(Some(&iso(2 * 3600)), &iso(2 * 3600));
        mid_turn.protocol = "acp".to_string();
        mid_turn.acp_inflight = Some("{}".to_string());
        assert!(!suspend_decision(&mid_turn, 3600, now));

        let mut transitioning = session_with_activity(Some(&iso(2 * 3600)), &iso(2 * 3600));
        transitioning.lifecycle_transition = Some("suspending".to_string());
        assert!(!suspend_decision(&transitioning, 3600, now));

        let mut managed = session_with_activity(Some(&iso(2 * 3600)), &iso(2 * 3600));
        managed.managed_by = Some("watch".to_string());
        assert!(!suspend_decision(&managed, 3600, now));
    }

    #[test]
    fn reap_decision_triggers_and_guards() {
        use super::{reap_decision, retention_issue_id, ReapReason, REAP_GRACE_SECS};
        let now = Utc::now();
        let iso = |t: chrono::DateTime<Utc>| t.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string();
        let long_ago = iso(now - Duration::hours(9));
        let ttl = 28800; // the 8h default

        let mut idle = session_with_activity(Some(&long_ago), &long_ago);
        idle.class = "automation".to_string();

        // Past the TTL → IdleTtl; a closed tracking issue wins even with the
        // TTL disabled; neither trigger without a closed issue and TTL off.
        assert_eq!(
            reap_decision(&idle, false, ttl, now),
            Some(ReapReason::IdleTtl)
        );
        assert_eq!(
            reap_decision(&idle, true, 0, now),
            Some(ReapReason::IssueClosed)
        );
        assert_eq!(reap_decision(&idle, false, 0, now), None);

        // Slack conversations remain interactive sessions, but their
        // origin-specific TTL makes them retention candidates. A closed issue
        // is not a Slack retention signal.
        let mut slack = idle.clone();
        slack.class = "interactive".to_string();
        slack.origin = "slack".to_string();
        assert_eq!(
            reap_decision(&slack, false, ttl, now),
            Some(ReapReason::IdleTtl)
        );
        slack.tracking_issue_id = Some(42);
        assert_eq!(retention_issue_id(&slack), None);
        assert_eq!(reap_decision(&slack, false, 0, now), None);

        // Past the grace window but under the TTL: kept on the TTL axis, but a
        // closed tracking issue still reaps it.
        let mid = iso(now - Duration::seconds(REAP_GRACE_SECS + 60));
        let mut settled = session_with_activity(Some(&mid), &mid);
        settled.class = "automation".to_string();
        assert_eq!(reap_decision(&settled, false, ttl, now), None);
        assert_eq!(
            reap_decision(&settled, true, ttl, now),
            Some(ReapReason::IssueClosed)
        );

        // The shared guard: recent activity or a live ACP turn blocks BOTH
        // triggers — archive destroys the worktree.
        let fresh_at = iso(now - Duration::minutes(5));
        let mut fresh = session_with_activity(Some(&fresh_at), &fresh_at);
        fresh.class = "automation".to_string();
        assert_eq!(reap_decision(&fresh, true, ttl, now), None);
        let mut inflight = idle.clone();
        inflight.acp_inflight = Some("{}".to_string());
        assert_eq!(reap_decision(&inflight, true, ttl, now), None);

        // Ordinary interactive sessions use the same TTL path. A closed issue
        // is never passed for them by `reap_sessions`, but their age alone is
        // enough once their resolved policy has the ten-day default.
        let mut interactive = idle.clone();
        interactive.class = "interactive".to_string();
        assert_eq!(
            reap_decision(&interactive, false, ttl, now),
            Some(ReapReason::IdleTtl)
        );

        // Not a candidate: warm (watch-managed), already archived, or in the
        // middle of another lifecycle transition.
        let mut warm = idle.clone();
        warm.managed_by = Some("w1".to_string());
        assert_eq!(reap_decision(&warm, true, ttl, now), None);
        let mut archived = idle.clone();
        archived.status = "archived".to_string();
        assert_eq!(reap_decision(&archived, true, ttl, now), None);
        let mut transitioning = idle.clone();
        transitioning.lifecycle_transition = Some("archiving".to_string());
        assert_eq!(reap_decision(&transitioning, true, ttl, now), None);
    }

    #[test]
    fn scheduled_retention_waits_five_minutes_and_requires_a_stopped_turn() {
        use super::{reap_decision, ReapReason};
        let now = Utc::now();
        let finished_at = weaver_core::schedule::iso(now - chrono::Duration::seconds(299));
        let mut session = session_with_activity(Some(&finished_at), &finished_at);
        session.origin = "watch".into();
        session.status = "done".into();
        assert_eq!(reap_decision(&session, false, 0, now), None);
        let later = now + chrono::Duration::seconds(1);
        assert_eq!(
            reap_decision(&session, false, 0, later),
            Some(ReapReason::ScheduledDone)
        );
        session.acp_inflight = Some("{}".into());
        assert_eq!(reap_decision(&session, false, 0, later), None);
        session.acp_inflight = None;
        session.status = "running".into();
        assert_eq!(reap_decision(&session, true, 1, later), None);
    }

    #[test]
    fn suspend_decision_triggers_and_guards() {
        use super::{suspend_decision, REAP_GRACE_SECS};
        let now = Utc::now();
        let iso = |t: chrono::DateTime<Utc>| t.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string();
        let suspend_after = 3600; // a 1h threshold; the shipped default is 0 (off)

        let long_ago = iso(now - Duration::hours(2));
        let idle = session_with_activity(Some(&long_ago), &long_ago);

        // A running session idle past the threshold suspends.
        assert!(suspend_decision(&idle, suspend_after, now));

        // A disabled threshold (0) never suspends.
        assert!(!suspend_decision(&idle, 0, now));

        // The shared guards: recent activity or a live ACP turn blocks the
        // suspension — and even below the configured threshold, the grace
        // window applies, so a sub-grace setting suspends no sooner than
        // REAP_GRACE_SECS.
        let fresh_at = iso(now - Duration::minutes(5));
        let fresh = session_with_activity(Some(&fresh_at), &fresh_at);
        assert!(!suspend_decision(&fresh, suspend_after, now));
        let mut inflight = idle.clone();
        inflight.acp_inflight = Some("{}".to_string());
        assert!(!suspend_decision(&inflight, suspend_after, now));
        let under_grace = iso(now - Duration::seconds(REAP_GRACE_SECS - 60));
        let just_shy = session_with_activity(Some(&under_grace), &under_grace);
        assert!(
            !suspend_decision(&just_shy, 60, now),
            "a sub-grace threshold still waits out the grace window"
        );
        let over_grace = iso(now - Duration::seconds(REAP_GRACE_SECS + 60));
        let just_past = session_with_activity(Some(&over_grace), &over_grace);
        assert!(suspend_decision(&just_past, 60, now));

        // Only a running session is a suspend candidate: warm (watch-managed)
        // sessions are exempt infrastructure, a suspended session is already
        // dormant, terminal ones are gone, and another transition's session is
        // left to that transition.
        let mut warm = idle.clone();
        warm.managed_by = Some("w1".to_string());
        assert!(!suspend_decision(&warm, suspend_after, now));
        let mut suspended = idle.clone();
        suspended.status = "suspended".to_string();
        assert!(!suspend_decision(&suspended, suspend_after, now));
        let mut orphaned = idle.clone();
        orphaned.status = "orphaned".to_string();
        assert!(!suspend_decision(&orphaned, suspend_after, now));
        let mut transitioning = idle.clone();
        transitioning.lifecycle_transition = Some("archiving".to_string());
        assert!(!suspend_decision(&transitioning, suspend_after, now));
    }

    #[test]
    fn normalize_ignores_resize_padding() {
        // Same content, different captured geometry (extra blank rows + trailing
        // padding from a wider/taller client) must hash identically.
        let narrow = "bash-5.2$ ls\nfile.txt\nbash-5.2$";
        let wide = "bash-5.2$ ls   \nfile.txt        \nbash-5.2$\n\n\n";
        assert_eq!(normalize_screen(narrow), normalize_screen(wide));
    }

    #[test]
    fn normalize_keeps_real_changes() {
        let before = "bash-5.2$ ls\nfile.txt";
        let after = "bash-5.2$ ls\nfile.txt\nother.txt";
        assert_ne!(normalize_screen(before), normalize_screen(after));
    }

    // -- apply_hook / lifecycle promotion ----------------------------------

    use crate::session::{self as session_mod, NewSession};
    use crate::AppState;
    use weaver_core::branch as branch_mod;

    fn test_state(db: crate::db::Db) -> AppState {
        AppState {
            ctx: crate::Ctx {
                db: db.clone(),
                bus: crate::events::EventBus::new(),
                addr: "127.0.0.1:0".to_string(),
            },
            ide: std::sync::Arc::new(crate::ide::IdeManager::new(crate::ide::ide_home())),
            trigger: crate::github_trigger::GithubTrigger::production(db),
            acp: crate::acp::AcpRegistry::new(),
            launch_gate: crate::launch_gate::RepoLaunchGate::default(),
            live_launches: Default::default(),
        }
    }

    async fn seed_session(
        db: &crate::db::Db,
        id: &str,
        branch_name: &str,
        protocol: &str,
    ) -> String {
        let branch = branch_mod::upsert(db, "/r", branch_name, "main")
            .await
            .unwrap();
        session_mod::insert(
            db,
            &NewSession {
                id: id.to_string(),
                branch_id: branch.id.clone(),
                work_dir: "/w".to_string(),
                term_session: format!("weaver-{id}"),
                agent_kind: "claude".to_string(),
                model: String::new(),
                effort: String::new(),
                // Orphaned is non-terminal, so `active_for_branch` resolves it and a
                // lifecycle edge would lift it to `running` — a visible signal.
                status: "orphaned".to_string(),
                github_repo: None,
                parent_branch_id: None,
                managed_by: None,
                created_by: None,
                protocol: protocol.to_string(),
                origin: "user".to_string(),
                class: "interactive".to_string(),
                tracking_issue_id: None,
            },
        )
        .await
        .unwrap();
        branch.id
    }

    /// The work-cycle hook path promotes a terminal session (status lift + idle
    /// mark) but is a no-op for an ACP session — whose turn edges the protocol
    /// owns — even though both would resolve to the same active session.
    #[tokio::test]
    async fn apply_hook_ignores_acp_but_promotes_terminal() {
        let db = crate::db::connect_in_memory().await.unwrap();
        let state = test_state(db.clone());
        let term_branch = seed_session(&db, "term1", "weaver/term", "terminal").await;
        let acp_branch = seed_session(&db, "acp1", "weaver/acp", "acp").await;

        // An `idle` edge on the terminal session: lifted to running, idle stamped.
        super::apply_hook(&state, &term_branch, "idle").await;
        let ts = session_mod::get(&db, "term1").await.unwrap().unwrap();
        assert_eq!(ts.status, "running", "terminal session lifted to running");
        assert_eq!(
            tags::get(&db, &term_branch, tags::IDLE_KEY)
                .await
                .unwrap()
                .map(|t| t.value)
                .as_deref(),
            Some(tags::IDLE_VALUE),
            "terminal session's idle mark stamped"
        );

        // The same edge on the ACP session: ignored entirely.
        super::apply_hook(&state, &acp_branch, "idle").await;
        let as_ = session_mod::get(&db, "acp1").await.unwrap().unwrap();
        assert_eq!(
            as_.status, "orphaned",
            "acp session status untouched by hook"
        );
        assert!(
            tags::get(&db, &acp_branch, tags::IDLE_KEY)
                .await
                .unwrap()
                .is_none(),
            "acp session's idle mark NOT stamped by the hook path"
        );

        // The direct acp lifecycle entry DOES promote it (the acp task's path).
        crate::status::record_acp_lifecycle(&db, &state.bus, "acp1", "idle").await;
        let as2 = session_mod::get(&db, "acp1").await.unwrap().unwrap();
        assert_eq!(
            as2.status, "running",
            "record_acp_lifecycle lifts the acp session"
        );
        assert_eq!(
            tags::get(&db, &acp_branch, tags::IDLE_KEY)
                .await
                .unwrap()
                .map(|t| t.value)
                .as_deref(),
            Some(tags::IDLE_VALUE),
            "record_acp_lifecycle stamps the idle mark directly"
        );
    }
}
