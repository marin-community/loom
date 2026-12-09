//! Reactive script dispatch and the shared Python round executor.
//!
//! The event loop drains session changes and dynamic one-shot wakes. Cron and
//! interval timing belongs to the durable occurrence queue; its runtime calls
//! [`execute_script_occurrence`] or launches an agent. Both script paths use
//! the same subprocess contract, credential stripping, output audit, and state.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use tokio::sync::Mutex;

use crate::events;
use crate::session as session_mod;
use crate::AppState;
use weaver_core::branch as branch_mod;
use weaver_core::config as core_config;
use weaver_core::watch::{self as watch_store, Watch};

/// How often the engine wakes to drain new events and check the timer. Matches
/// the monitor's cadence closely enough that a reactive event is acted on
/// promptly without the loop being a busy spinner.
const TICK: Duration = Duration::from_millis(1500);

pub use weaver_core::config::get_int;
pub use weaver_core::watch::AGENTIC_MIN_COOLDOWN_SECS;

/// The set of watch ids with a round currently in flight. Shared across the
/// dispatcher and any `fire_now` caller so the **no-overlap** guardrail holds no
/// matter what woke the round. A `Mutex<HashSet>` is enough: the critical
/// sections are tiny (insert/remove of one id) and rounds are not hot.
pub type InFlight = Arc<Mutex<HashSet<String>>>;

/// A fresh, empty in-flight set — one no-overlap domain. The engine loop holds
/// one for the lifetime of the daemon; an operator `fire_now` and tests each get
/// their own.
pub fn new_in_flight() -> InFlight {
    Arc::new(Mutex::new(HashSet::new()))
}

/// A round-scoped guard that removes its watch id from the in-flight set on
/// drop, so a panicking or early-returning round can never wedge the set and
/// block every future round of that watch.
struct InFlightGuard {
    set: InFlight,
    id: String,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        let set = self.set.clone();
        let id = self.id.clone();
        // Drop runs in a sync context; spawn the async removal. The set is only
        // read at the top of `fire`, so a brief delay before the id clears is
        // harmless (it just keeps a finished round "in flight" for an instant).
        weaver_core::spawn_boxed(Box::pin(async move {
            set.lock().await.remove(&id);
        }));
    }
}

// ---------------------------------------------------------------------------
// Builtin seeding
// ---------------------------------------------------------------------------

/// Ensure every builtin program has its watch row on the program's suggested
/// enabled/config defaults. Runs at engine start, keyed by name: a watch
/// the user has since reconfigured or disabled is left exactly as it is (the
/// row exists), and a deleted one comes back on the next boot — builtins are
/// stock; the off switch is the enabled toggle, not deletion.
pub async fn seed_builtins(db: &crate::Db) -> anyhow::Result<()> {
    for b in crate::builtins::BUILTINS {
        if watch_store::get_by_name(db, b.name).await?.is_some() {
            continue;
        }
        let new = watch_store::NewWatch {
            name: b.name.to_string(),
            trigger_spec: b.default_trigger.to_string(),
            scope: b.default_scope.to_string(),
            program: b.program(),
            params: b.default_params.to_string(),
            capabilities: b
                .default_capabilities
                .iter()
                .map(|c| c.to_string())
                .collect(),
            profile: "watch".to_string(),
            enabled: b.default_enabled,
            ..Default::default()
        };
        let w = watch_store::create(db, &new).await?;
        tracing::info!(watch = %w.id, name = %w.name, "seeded builtin watch");
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// The engine loop (timer + dispatcher)
// ---------------------------------------------------------------------------

/// Drain reactive events and dynamic script wakes independently of scheduled
/// occurrence execution.
pub async fn run(state: AppState) {
    if let Err(e) = seed_builtins(&state.db).await {
        tracing::warn!("watch: seeding builtin watches failed: {e}");
    }
    let in_flight = new_in_flight();
    // Independent watermark: process every event written after this id. Init
    // from the current max so a restart self-heals on the next tick rather than
    // replaying history (level-triggered — the round always re-surveys).
    let mut last_event = events::max_id(&state.db).await.unwrap_or(0);
    tracing::info!(tick_ms = TICK.as_millis() as u64, "watch engine started");

    loop {
        tokio::time::sleep(TICK).await;

        // Master switch: when off, idle cheaply but keep the watermark current
        // so flipping it on doesn't replay the backlog accumulated while off.
        if !core_config::get_bool(
            &state.db,
            "watch.enabled",
            core_config::DEFAULT_WATCH_ENABLED,
        )
        .await
        {
            last_event = events::max_id(&state.db).await.unwrap_or(last_event);
            continue;
        }

        // Emit due one-shot script wakes into the event stream.
        tick_timer(&state).await;

        // 2. Dispatcher (consumer): drain new events and fire matching rounds.
        match events::since(&state.db, last_event).await {
            Ok(new_events) => {
                for ev in new_events {
                    last_event = last_event.max(ev.id);
                    dispatch(&state, &in_flight, &ev).await;
                }
            }
            Err(e) => tracing::warn!("watch: reading new events failed: {e}"),
        }
    }
}

/// Emit due dynamic script wakes. Calendar and interval schedules are queued
/// by `weaver_core::occurrence::tick`.
pub async fn tick_timer(state: &AppState) {
    let watches = match watch_store::list_enabled(&state.db).await {
        Ok(o) => o,
        Err(e) => {
            tracing::warn!("watch timer: listing enabled failed: {e}");
            return;
        }
    };
    let now = Utc::now();
    for o in watches {
        if o.agent_spec.is_some() {
            continue;
        }
        // Dynamic one-shot wake for reactive programs: a round
        // asked to re-run at `wake_at`. Record the tick first and only clear the
        // column once it lands — a failed insert then leaves the wake set to retry
        // next pass, rather than silently losing it. The clear still happens in
        // this same (awaited) pass, before the round runs, so it stays one-shot.
        if let Some(wake) = o.wake_at.as_deref().and_then(parse_iso) {
            if wake <= now {
                tracing::debug!(watch = %o.id, name = %o.name, "watch timer: wake due; emitting tick");
                match events::record_system(
                    &state.db,
                    &state.bus,
                    "cron",
                    json!({ "watch": o.id, "wake": true }),
                )
                .await
                {
                    Ok(_) => {
                        if let Err(e) = watch_store::set_wake_at(&state.db, &o.id, None).await {
                            // A failed clear leaves the wake set, so next pass
                            // re-fires it — a benign idempotent re-survey (under
                            // no-overlap), but surface it rather than swallow it.
                            tracing::warn!(watch = %o.id, "watch timer: clearing wake_at failed: {e}");
                        }
                    }
                    Err(e) => {
                        tracing::warn!(watch = %o.id, "watch timer: recording wake tick failed: {e}");
                    }
                }
                continue;
            }
        }
    }
}

/// The triggering context handed to a round: the normalized event that woke it,
/// its level, and the one session/branch/repo it concerns (a reactive event
/// names one branch; a `cron`/`manual` tick names none). It rides in the round
/// config as `trigger`, so a reactive program can act on just the session that
/// changed — `rnd.triggered_sessions()` — instead of re-surveying the whole
/// fleet, which is what keeps a watch like the PR labeller from hitting the
/// GitHub API once per session every tick.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct TriggerCtx {
    event: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    level: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    session: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    branch: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    repo: Option<String>,
}

impl TriggerCtx {
    /// The context for a scheduled (`cron`/`every`) round — no single session.
    fn scheduled() -> Self {
        Self {
            event: "cron".to_string(),
            ..Default::default()
        }
    }

    /// The context for an operator "run now" — no single session.
    pub fn manual() -> Self {
        Self {
            event: "manual".to_string(),
            ..Default::default()
        }
    }

    /// The context for a reactive round woken by `event` — public so a test can
    /// drive [`fire`] directly without routing a stream event through
    /// [`dispatch`].
    pub fn reactive(event: impl Into<String>) -> Self {
        Self {
            event: event.into(),
            ..Default::default()
        }
    }
}

/// Route one new event to the watches it should fire.
///
/// * a `cron` system tick carries `{watch}` → fire that one (scheduled);
/// * a `manual` system tick carries `{watch, dry_run, reason}` → fire it
///   (operator "run now"), bypassing cooldown;
/// * any other event is **normalized** to a trigger-event name (e.g. a `tag`
///   write of the `attention` key → `session.attention`, a `pr_merged` →
///   `pr.merged`): for each enabled watch whose subscription set names it,
///   fire a (level-triggered) re-survey, handing it the triggering session.
///
/// Public so a test (and the engine loop) can route a single event without the
/// full tick cadence; in production only [`run`] calls it.
pub async fn dispatch(state: &AppState, in_flight: &InFlight, ev: &events::Event) {
    match ev.kind.as_str() {
        "cron" => {
            if let Some(o) = resolve_target(state, ev).await {
                // A wake tick (a watch's own self-scheduled recheck) carries
                // `wake:true` and fires under reason "wake", which bypasses
                // cooldown — the delay the round chose IS its self-imposed gap, so
                // a global cooldown must not swallow the recheck and strand the
                // backoff. A plain scheduled tick stays "cron" and is gated.
                let reason = if ev
                    .data
                    .get("wake")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                {
                    "wake"
                } else {
                    "cron"
                };
                tracing::debug!(watch = %o.id, name = %o.name, reason, "dispatching cron tick to watch");
                let _ = fire(
                    state,
                    in_flight,
                    &o,
                    reason,
                    false,
                    &TriggerCtx::scheduled(),
                )
                .await;
            }
        }
        "manual" => {
            if let Some(o) = resolve_target(state, ev).await {
                let dry_run = ev
                    .data
                    .get("dry_run")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let reason = ev
                    .data
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or("manual");
                tracing::info!(watch = %o.id, name = %o.name, reason, dry_run, "dispatching manual run to watch");
                let _ = fire(state, in_flight, &o, reason, dry_run, &TriggerCtx::manual()).await;
            }
        }
        // The engine's own audit rows (and a `cron`/`manual` already handled)
        // must never re-trigger a reactive round, or it would chase its tail.
        "watch" => {}
        ev_kind => {
            // Reactive: normalize the raw stream event into the watch-facing
            // trigger vocabulary. An event that maps to no trigger event (a
            // free-form tag, a `created`/`launching` status) wakes nothing.
            let Some((event, level)) = trigger_event_of(ev, ev_kind) else {
                return;
            };
            let repo = event_repo(state, ev).await;
            let session = triggering_session(state, ev).await;
            tracing::debug!(
                event = %event,
                level = ?level,
                branch = %ev.branch_id,
                session = ?session,
                repo = ?repo,
                "watch dispatch: normalized reactive event"
            );
            let watches = match watch_store::list_enabled(&state.db).await {
                Ok(o) => o,
                Err(e) => {
                    tracing::warn!("watch dispatch: listing enabled failed: {e}");
                    return;
                }
            };
            for o in watches {
                if o.trigger()
                    .matches_event(&event, level.as_deref(), repo.as_deref())
                {
                    let ctx = TriggerCtx {
                        event: event.clone(),
                        level: level.clone(),
                        session: session.clone(),
                        branch: (!events::is_system(&ev.branch_id)).then(|| ev.branch_id.clone()),
                        repo: repo.clone(),
                    };
                    tracing::debug!(
                        watch = %o.id,
                        name = %o.name,
                        event = %event,
                        branch = ?ctx.branch,
                        session = ?ctx.session,
                        "watch trigger matched; dispatching round"
                    );
                    let _ =
                        fire(state, in_flight, &o, &format!("event:{event}"), false, &ctx).await;
                }
            }
        }
    }
}

/// Normalize a raw stream event into its watch-facing **trigger event** name and
/// level, or `None` when the raw event isn't a subscription surface. This is the
/// one place the internal event stream (`status`/`hook`/`tag`/`stale`/`pr_*`) is
/// mapped to the stable, documented vocabulary scripts subscribe to — adding a
/// new trigger event is a line here, not a change every script must learn.
fn trigger_event_of(ev: &events::Event, ev_kind: &str) -> Option<(String, Option<String>)> {
    let str_field = |key: &str| ev.data.get(key).and_then(Value::as_str);
    match ev_kind {
        // A tag write carries `{key, value}`: the agent's `attention` self-report
        // and a watch's `triage` mark are the two trigger surfaces; a cleared tag
        // (empty value) presents level `ok`.
        "tag" => {
            let level = str_field("value")
                .filter(|v| !v.is_empty())
                .map(str::to_string)
                .or_else(|| Some("ok".to_string()));
            match str_field("key")? {
                "attention" => Some(("session.attention".to_string(), level)),
                "triage" => Some(("triage.changed".to_string(), level)),
                _ => None,
            }
        }
        // Status transitions are edge-emitted (only on real change): `running`
        // is the agent starting work; the terminal states are an exit (the level
        // names which).
        "status" => match str_field("status")? {
            "running" => Some(("session.started".to_string(), None)),
            status @ ("done" | "error" | "archived" | "orphaned") => {
                Some(("session.exited".to_string(), Some(status.to_string())))
            }
            _ => None,
        },
        // The `idle` Claude hook is a finished turn — the closest signal to
        // "round complete". `working`/`waiting`/`session-start` drive status and
        // attention instead, so they aren't duplicated here.
        "hook" => match str_field("event")? {
            "idle" => Some(("session.idle".to_string(), None)),
            _ => None,
        },
        "stale" => Some(("session.stale".to_string(), None)),
        "pr_red" => Some(("pr.checks_red".to_string(), None)),
        "pr_green" => Some(("pr.checks_green".to_string(), None)),
        "pr_opened" => Some(("pr.opened".to_string(), None)),
        "pr_merged" => Some(("pr.merged".to_string(), None)),
        "pr_review" => Some((
            "pr.review_changed".to_string(),
            str_field("decision").map(str::to_string),
        )),
        _ => None,
    }
}

/// The named watch carried by a `cron`/`manual` system tick's `{watch}`
/// field, if it still exists and is enabled.
async fn resolve_target(state: &AppState, ev: &events::Event) -> Option<Watch> {
    let key = ev.data.get("watch").and_then(Value::as_str)?;
    let o = watch_store::resolve(&state.db, key).await.ok().flatten()?;
    o.enabled.then_some(o)
}

/// The `repo_root` an event originates from — the originating branch's repo, for
/// the trigger's optional repo filter. System events have no branch, so no repo.
async fn event_repo(state: &AppState, ev: &events::Event) -> Option<String> {
    if events::is_system(&ev.branch_id) {
        return None;
    }
    branch_mod::get(&state.db, &ev.branch_id)
        .await
        .ok()
        .flatten()
        .map(|b| b.repo_root)
}

/// The session a reactive event concerns: the explicit `data.session` when the
/// event carries one (e.g. `stale`), else the active session of the event's
/// branch. `None` for a system event. Handed to the round so it can act on the
/// one session that changed.
async fn triggering_session(state: &AppState, ev: &events::Event) -> Option<String> {
    if let Some(sid) = ev.data.get("session").and_then(Value::as_str) {
        return Some(sid.to_string());
    }
    if events::is_system(&ev.branch_id) {
        return None;
    }
    session_mod::active_for_branch(&state.db, &ev.branch_id)
        .await
        .ok()
        .flatten()
        .map(|s| s.id)
}

// ---------------------------------------------------------------------------
// The round executor + guardrails
// ---------------------------------------------------------------------------

/// Execute one round of `o`. The single code path for every trigger — cron,
/// manual, reactive. Returns the run id, or `None` when a guardrail skipped the
/// round before a run row was opened (no-overlap / cooldown).
///
/// Guardrails, in order:
/// 1. **no-overlap** — a re-fire while a round of the same watch is in
///    flight is dropped (no run row); the in-flight set is the gate.
/// 2. **cooldown** — a fire inside `max(cooldown_secs, default_cooldown_secs)`
///    of the last run is recorded `skipped`. Agentic (`judge`) watches also
///    have a 15-minute floor. A `manual`/`run-now` bypasses it; a mechanical
///    watch's self-scheduled `wake` does too because the wake chose its gap.
/// 3. **timeout** — the program is wrapped in a wall-clock budget; an overrun
///    is recorded `error`.
/// 4. **no-recursion** — the survey ([`run_program`]) excludes watch warm
///    sessions, so a watcher never acts on another watcher.
pub async fn fire(
    state: &AppState,
    in_flight: &InFlight,
    o: &Watch,
    trigger_reason: &str,
    dry_run: bool,
    ctx: &TriggerCtx,
) -> Option<i64> {
    if o.agent_spec.is_some() || o.trigger().is_scheduled() {
        if dry_run && o.agent_spec.is_some() {
            return record_skipped(
                state,
                o,
                trigger_reason,
                &ctx.event,
                "Agent dry run: no session launched",
            )
            .await;
        }
        return match weaver_core::occurrence::enqueue(
            &state.db,
            o,
            &weaver_core::occurrence::EnqueueRequest {
                due: Utc::now(),
                reason: trigger_reason,
                automatic: !trigger_reason.starts_with("run") && trigger_reason != "manual",
                dry_run,
                trigger_context: serde_json::to_value(ctx).expect("trigger context serializes"),
            },
            Utc::now(),
        )
        .await
        {
            Ok(id) => id,
            Err(error) => {
                tracing::warn!(%error, "watch enqueue failed");
                None
            }
        };
    }
    // 1. No-overlap: claim the in-flight slot or drop silently. A dropped round
    //    is intentionally not a run row — it never started.
    {
        let mut set = in_flight.lock().await;
        if !set.insert(o.id.clone()) {
            tracing::debug!(watch = %o.id, "watch: round already in flight; skipping re-fire");
            return None;
        }
    }
    let _guard = InFlightGuard {
        set: in_flight.clone(),
        id: o.id.clone(),
    };

    let now = Utc::now();
    let cooldown = watch_store::round_cooldown(
        o,
        trigger_reason,
        get_int(&state.db, "watch.default_cooldown_secs", 0).await,
    );
    if cooldown > 0 {
        if let Some(last) = o.last_run_at.as_deref().and_then(parse_iso) {
            if (now - last).num_seconds() < cooldown {
                return record_skipped(
                    state,
                    o,
                    trigger_reason,
                    &ctx.event,
                    &format!("cooldown: {cooldown}s gap not elapsed"),
                )
                .await;
            }
        }
    }

    // Open the run row; everything from here closes it via `finish_run`.
    let run_id = match watch_store::start_round(&state.db, o, trigger_reason, &ctx.event).await {
        Ok(Some(id)) => id,
        Ok(None) => return None,
        Err(e) => {
            tracing::warn!(watch = %o.id, "watch: opening run row failed: {e}");
            return None;
        }
    };
    tracing::info!(watch = %o.id, run = run_id, trigger = trigger_reason, "watch run started");

    // 3. Timeout: budget the program run. An overrun is `error`, the schedule
    //    still advances so the next trigger fires.
    let timeout_secs = get_int(&state.db, "watch.default_timeout_secs", 600)
        .await
        .max(1);
    let result = tokio::time::timeout(
        Duration::from_secs(timeout_secs as u64),
        run_program(state, o, dry_run, ctx),
    )
    .await;

    let round = match result {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => RoundResult::failed(format!("round failed: {e}")),
        Err(_) => RoundResult::failed(format!("round exceeded {timeout_secs}s budget")),
    };

    let _ = watch_store::finish_run(&state.db, run_id, &round.record()).await;
    tracing::info!(watch = %o.id, run = run_id, outcome = %round.outcome, "watch run completed");
    let _ = watch_store::set_schedule(&state.db, &o.id, Some(&iso(now)), None).await;

    if let Err(error) = persist_round(state, o, &round, now).await {
        tracing::warn!(watch = %o.id, %error, "watch bookkeeping failed");
    }

    Some(run_id)
}

async fn persist_round(
    state: &AppState,
    o: &Watch,
    round: &RoundResult,
    now: DateTime<Utc>,
) -> anyhow::Result<()> {
    if let Some(new_state) = &round.state {
        watch_store::set_state(&state.db, &o.id, new_state).await?;
    }
    match round.wake {
        Wake::Leave => {}
        Wake::Clear => {
            watch_store::set_wake_at(&state.db, &o.id, None).await?;
        }
        Wake::In(secs) => {
            let wake_at = iso(now + chrono::Duration::seconds(secs.max(1)));
            watch_store::set_wake_at(&state.db, &o.id, Some(&wake_at)).await?;
        }
    }
    Ok(())
}

/// Execute a scheduled script once. Running scripts owned by a dead daemon
/// settle as errors after teardown; replay could duplicate their actions.
pub async fn execute_script_occurrence(
    state: &AppState,
    occurrence: &weaver_core::occurrence::Occurrence,
) -> anyhow::Result<()> {
    recover_script_occurrence(state, occurrence).await?;
    if occurrence.status != weaver_core::occurrence::OccurrenceStatus::Pending {
        return Ok(());
    }
    let watch: Watch = serde_json::from_str(&occurrence.definition)?;
    let ctx: TriggerCtx = serde_json::from_str(&occurrence.trigger_context)?;
    let remaining = (DateTime::parse_from_rfc3339(&occurrence.deadline_at)?.with_timezone(&Utc)
        - Utc::now())
    .to_std()
    .unwrap_or_default();
    if !crate::script_process::claim(&state.db, occurrence).await? {
        return Ok(());
    }
    let result = tokio::time::timeout(remaining, async {
        run_script(
            state,
            &watch,
            occurrence.dry_run,
            resolve_source(&watch.program)?,
            &ctx,
            Some(occurrence),
        )
        .await
    })
    .await;
    let round = match result {
        Ok(Ok(round)) => round,
        Ok(Err(error)) => RoundResult::failed(format!("round failed: {error}")),
        Err(_) => RoundResult::failed("Script exceeded the occurrence deadline".into()),
    };
    crate::script_process::stop(&state.db, &occurrence.id).await?;
    let wake_at = match round.wake {
        Wake::Leave => None,
        Wake::Clear => Some(None),
        Wake::In(secs) => Some(Some(iso(
            Utc::now() + chrono::Duration::seconds(secs.max(1))
        ))),
    };
    crate::script_process::complete(
        &state.db,
        occurrence,
        &round.record(),
        round.state.as_ref(),
        wake_at,
    )
    .await
}

/// Recover interrupted or expired scripts even when the master switch is off.
pub async fn recover_script_occurrence(
    state: &AppState,
    occurrence: &weaver_core::occurrence::Occurrence,
) -> anyhow::Result<()> {
    crate::script_process::cancel_pending(&state.db, occurrence).await?;
    use weaver_core::occurrence::OccurrenceStatus;
    if matches!(
        occurrence.status,
        OccurrenceStatus::Running | OccurrenceStatus::Finishing
    ) {
        let expired = DateTime::parse_from_rfc3339(&occurrence.deadline_at)? <= Utc::now();
        if !expired && crate::script_process::owner_alive(&state.db, &occurrence.id).await? {
            return Ok(());
        }
        crate::script_process::stop(&state.db, &occurrence.id).await?;
        let round = RoundResult::failed(
            if expired {
                "Script exceeded the occurrence deadline"
            } else {
                "Script interrupted by daemon restart; not replayed"
            }
            .into(),
        );
        return crate::script_process::complete(&state.db, occurrence, &round.record(), None, None)
            .await;
    }
    Ok(())
}

/// Record a `skipped` round (cooldown / a guardrail that still merits an audit
/// row, unlike the silent no-overlap drop). Returns the run id.
async fn record_skipped(
    state: &AppState,
    o: &Watch,
    trigger_reason: &str,
    trigger_event: &str,
    summary: &str,
) -> Option<i64> {
    let run_id = watch_store::start_run(&state.db, &o.id, trigger_reason, trigger_event)
        .await
        .ok()?;
    tracing::info!(watch = %o.id, name = %o.name, run = run_id, summary, "watch round skipped");
    let _ = watch_store::finish_run(
        &state.db,
        run_id,
        &watch_store::RunRecord {
            outcome: "skipped",
            summary,
            actions: &Value::Array(vec![]),
            stdout: "",
            stderr: "",
            exit_code: None,
            duration_ms: None,
        },
    )
    .await;
    Some(run_id)
}

// ---------------------------------------------------------------------------
// The program substrate — the subprocess script executor
// ---------------------------------------------------------------------------

/// What a round's result asks the engine to do with the watch's one-shot
/// dynamic wake (`wake_at`). The program controls it via the `wake_in` field of
/// its result JSON.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Wake {
    /// No `wake_in` in the result — leave `wake_at` as it was. Used by every
    /// program that never self-schedules, and by the error/timeout paths so a
    /// transient script failure never drops a pending backoff recheck.
    Leave,
    /// `wake_in: 0` (or negative) — the program is done; clear any pending wake.
    Clear,
    /// `wake_in: N` (> 0) — re-fire this watch in `N` seconds.
    In(i64),
}

/// The result of running a program: the outcome + one-line summary + actions
/// for the audit trail, plus the captured execution log (stdout/stderr tails,
/// the interpreter exit code, and the wall-clock it ran), and the program's
/// lookaside-state write + dynamic-wake request (both engine bookkeeping, not
/// part of the audit record).
struct RoundResult {
    outcome: String,
    summary: String,
    actions: Value,
    stdout: String,
    stderr: String,
    exit_code: Option<i64>,
    duration_ms: Option<i64>,
    /// The new lookaside state to persist (`None` = the program returned none,
    /// leave the stored state untouched).
    state: Option<Value>,
    /// What to do with the dynamic wake timer.
    wake: Wake,
}

impl RoundResult {
    /// A failed round with no captured output — a guardrail (timeout) or a spawn
    /// error that produced no streams. The script's own non-zero exit is a
    /// different path: [`run_script`] returns an `error` result that *does* carry
    /// the streams, so the execution log shows what it printed.
    fn failed(summary: String) -> Self {
        Self {
            outcome: "error".to_string(),
            summary,
            actions: Value::Array(vec![]),
            stdout: String::new(),
            stderr: String::new(),
            exit_code: None,
            duration_ms: None,
            state: None,
            wake: Wake::Leave,
        }
    }

    /// Borrow this result as the [`watch_store::RunRecord`] `finish_run` stores.
    fn record(&self) -> watch_store::RunRecord<'_> {
        watch_store::RunRecord {
            outcome: &self.outcome,
            summary: &self.summary,
            actions: &self.actions,
            stdout: &self.stdout,
            stderr: &self.stderr,
            exit_code: self.exit_code,
            duration_ms: self.duration_ms,
        }
    }
}

/// Resolve the program a watch names into its script source: a builtin
/// embedded from [`crate::builtins`], or a custom program file (an absolute
/// path, conventionally under `~/.weaver/watches/`). A bare relative path
/// or unknown builtin errors.
fn resolve_source(program: &str) -> anyhow::Result<ScriptSource> {
    if let Some(source) = crate::builtins::find(program).map(|b| b.source) {
        return Ok(ScriptSource::Embedded {
            file_name: program_file_name(program),
            source,
        });
    }
    let path = std::path::PathBuf::from(program);
    if path.is_absolute() {
        return Ok(ScriptSource::File(path));
    }
    Err(anyhow::anyhow!(
        "unknown watch program '{program}' — expected 'builtin:<name>' or an absolute path"
    ))
}

/// Run the program the watch names for one round, handing it the triggering
/// context so a reactive program can scope to the session that changed.
async fn run_program(
    state: &AppState,
    o: &Watch,
    dry_run: bool,
    ctx: &TriggerCtx,
) -> anyhow::Result<RoundResult> {
    run_script(state, o, dry_run, resolve_source(&o.program)?, ctx, None).await
}

/// A scratch file name for an embedded builtin: `builtin:pr-label` →
/// `pr-label.py`, so its tracebacks read like the program they came from.
fn program_file_name(program: &str) -> String {
    format!("{}.py", program.strip_prefix("builtin:").unwrap_or(program))
}

/// Where a script program's code comes from: embedded in the binary (a
/// builtin) or a file on disk (a custom program).
enum ScriptSource {
    Embedded {
        file_name: String,
        source: &'static str,
    },
    File(std::path::PathBuf),
}

/// Whether a script opts into PEP 723 inline metadata (`# /// script`). Such a
/// script declares its own dependencies, so the engine prefers `uv run
/// --script` — which resolves them — when `uv` is installed; a plain script
/// runs under `python3` directly.
fn has_pep723(source: &str) -> bool {
    source.lines().any(|l| l.trim() == "# /// script")
}

/// Whether the `uv` CLI is usable. Probed once and cached because absence is
/// normal and shouldn't cost a process spawn every round.
async fn uv_available() -> bool {
    static AVAILABLE: tokio::sync::OnceCell<bool> = tokio::sync::OnceCell::const_new();
    *AVAILABLE
        .get_or_init(|| async {
            tokio::process::Command::new("uv")
                .arg("--version")
                .output()
                .await
                .map(|o| o.status.success())
                .unwrap_or(false)
        })
        .await
}

/// Run a **script program**: an env-stripped subprocess (the lint-review
/// precedent) that reaches the fleet only
/// through the loom REST API. `$WEAVER_API` carries the daemon's own address
/// and `$WEAVER_WATCH` the round config (`{id, name, program, params,
/// scope, capabilities, profile, model, effort, dry_run}`); the vendored `weaver_loom`
/// module rides
/// `PYTHONPATH` so every program can import the API layer with no install
/// step. The contract is to print one JSON object — `{outcome, summary,
/// actions}` — as the final stdout line; a non-zero exit or unparseable
/// stdout errors the round. The wall-clock budget in [`fire`] bounds it, and
/// `kill_on_drop` reaps the subprocess when that budget cancels the future.
///
/// The interpreter is `python3`, or `uv run --script` when the script declares
/// PEP 723 inline metadata and `uv` is installed (so a custom program can
/// declare third-party dependencies; the builtins are stdlib-only).
async fn run_script(
    state: &AppState,
    o: &Watch,
    dry_run: bool,
    src: ScriptSource,
    ctx: &TriggerCtx,
    occurrence: Option<&weaver_core::occurrence::Occurrence>,
) -> anyhow::Result<RoundResult> {
    let config = json!({
        "id": o.id,
        "name": o.name,
        "program": o.program,
        "params": o.params(),
        "scope": serde_json::to_value(o.scope()).unwrap_or(Value::Null),
        "capabilities": o.capabilities(),
        "profile": o.profile,
        "model": o.model,
        "effort": o.effort,
        "dry_run": dry_run,
        "mode": "run",
        "trigger": serde_json::to_value(ctx).unwrap_or(Value::Null),
        "state": o.state(),
        "occurrence": occurrence,
        "timeout_secs": o.run_timeout_secs,
    });

    // A spawn / scratch-setup failure (no interpreter, unreadable file) is a
    // round error with no streams — propagated up; the script's own non-zero
    // exit is recorded below *with* its captured output, so the log shows it.
    let out = spawn_script(state, &src, &config).await?;
    let stdout = cap_stream(&out.stdout);
    let stderr = cap_stream(&out.stderr);
    let duration_ms = Some(out.duration_ms);

    if !out.success {
        // A script crash leaves state and the dynamic wake untouched: a transient
        // failure must not drop a pending backoff recheck.
        return Ok(RoundResult {
            outcome: "error".to_string(),
            summary: format!(
                "script exited with {}: {}",
                out.exit_code.unwrap_or(-1),
                tail(&out.stderr, 400)
            ),
            actions: Value::Array(vec![]),
            stdout,
            stderr,
            exit_code: out.exit_code,
            duration_ms,
            state: None,
            wake: Wake::Leave,
        });
    }

    let result = match parse_round_result(&out.stdout) {
        Some(parsed) => RoundResult {
            outcome: parsed.outcome,
            summary: parsed.summary,
            actions: parsed.actions,
            stdout,
            stderr,
            exit_code: out.exit_code,
            duration_ms,
            state: parsed.state,
            wake: parsed.wake,
        },
        None => RoundResult {
            outcome: "error".to_string(),
            summary: format!(
                "script printed no result JSON object ({{outcome, summary, actions}}); stdout: {}; stderr: {}",
                tail(&out.stdout, 200),
                tail(&out.stderr, 200)
            ),
            actions: Value::Array(vec![]),
            stdout,
            stderr,
            exit_code: out.exit_code,
            duration_ms,
            state: None,
            wake: Wake::Leave,
        },
    };
    Ok(result)
}

/// The captured output of one script spawn: its exit status, stdout/stderr, and
/// the wall-clock it ran. Shared by the round executor and register-mode
/// manifest evaluation.
struct ScriptOutput {
    success: bool,
    exit_code: Option<i64>,
    stdout: String,
    stderr: String,
    duration_ms: i64,
}

/// Name recorded on the credential minted for each watch script spawn.
const ENGINE_TOKEN_NAME: &str = "watch script";
/// Slack past the round budget before a spawn's credential lapses on its own.
const ENGINE_TOKEN_GRACE_SECS: i64 = 60;

/// Calling-agent credentials and lifecycle markers that a watch program must
/// not inherit. Watch scripts receive only their explicit Loom REST capability
/// token; GitHub state reaches builtins through Loom's API snapshots.
const WATCH_SCRIPT_STRIPPED_ENV: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "CLAUDE_CODE_OAUTH_TOKEN",
    "OPENAI_API_KEY",
    "CURSOR_API_KEY",
    "CURSOR_AUTH_TOKEN",
    "OPENCODE_CONFIG_CONTENT",
    "OPENCODE_CREDENTIALS_JSON",
    "CLAUDECODE",
    "CLAUDE_CODE_ENTRYPOINT",
    "CLAUDE_CODE_EXECPATH",
    "CLAUDE_CODE_SESSION_ID",
    "CLAUDE_CODE_SSE_PORT",
    "GH_HOST",
    "GH_TOKEN",
    "GITHUB_TOKEN",
    "WEAVER_BRANCH",
];

/// Spawn a script subprocess and capture its output. An env-stripped process
/// (the lint-review precedent) that reaches
/// the fleet only through the loom REST API: `$WEAVER_API` carries the daemon's
/// own address and `$WEAVER_WATCH` the JSON `config`; the vendored
/// `weaver_loom` module rides `PYTHONPATH` so a program imports the API layer
/// with no install step. The interpreter is `python3`, or `uv run --script` when
/// the script declares PEP 723 inline metadata and `uv` is installed.
///
/// `config.mode` selects what the script does: `run` executes a round (and is
/// expected to print `{outcome, summary, actions}`); `register` asks it to print
/// its subscription manifest instead. `kill_on_drop` reaps the subprocess if the
/// caller's budget cancels the future.
async fn spawn_script(
    state: &AppState,
    src: &ScriptSource,
    config: &Value,
) -> anyhow::Result<ScriptOutput> {
    // One scratch dir per spawn: the vendored module always lands here (for
    // PYTHONPATH), an embedded builtin's source too (so a traceback carries a
    // real file/line). Removed when the spawn ends.
    let scratch = tempfile::tempdir().map_err(|e| anyhow::anyhow!("creating scratch dir: {e}"))?;
    let module = scratch.path().join("weaver_loom.py");
    tokio::fs::write(&module, crate::builtins::PYTHON_MODULE)
        .await
        .map_err(|e| anyhow::anyhow!("writing {}: {e}", module.display()))?;

    let (script_path, source) = match src {
        ScriptSource::Embedded { file_name, source } => {
            let path = scratch.path().join(file_name);
            tokio::fs::write(&path, source)
                .await
                .map_err(|e| anyhow::anyhow!("writing {}: {e}", path.display()))?;
            (path, source.to_string())
        }
        // The source is read only to detect PEP 723 metadata; a missing file
        // surfaces as the spawn error below, with the path in it.
        ScriptSource::File(path) => (
            path.clone(),
            tokio::fs::read_to_string(path).await.unwrap_or_default(),
        ),
    };

    let pythonpath = match std::env::var("PYTHONPATH") {
        Ok(existing) if !existing.is_empty() => {
            format!("{}:{existing}", scratch.path().display())
        }
        _ => scratch.path().display().to_string(),
    };

    let mode = config
        .get("mode")
        .and_then(Value::as_str)
        .unwrap_or("run")
        .to_string();
    let interpreter = if has_pep723(&source) && uv_available().await {
        "uv"
    } else {
        "python3"
    };
    let occurrence_id = config
        .get("occurrence")
        .filter(|value| !value.is_null())
        .and_then(|value| value.get("id"))
        .and_then(Value::as_str);
    let status_path = scratch.path().join("exit-status");
    let mut command = if occurrence_id.is_some() {
        let mut command = tokio::process::Command::new("sh");
        // Keep the recorded group leader alive after interpreter exit, so
        // recovery can verify its identity before stopping descendants.
        command.args(["-c", "read -r gate && [ \"$gate\" = run ] || exit 1; \"$@\" & child=$!; wait \"$child\"; result=$?; printf '%s' \"$result\" > \"$LOOM_SCRIPT_STATUS\"; while :; do sleep 3600; done", "loom-script", interpreter]);
        command
            .env("LOOM_SCRIPT_STATUS", &status_path)
            .process_group(0);
        command
    } else {
        tokio::process::Command::new(interpreter)
    };
    if interpreter == "uv" {
        command.args(["run", "--quiet", "--script"]);
    }
    command
        .arg(&script_path)
        .env("WEAVER_API", api_base(&state.addr))
        .env("WEAVER_WATCH", config.to_string())
        .env("WEAVER_WATCH_MODE", &mode)
        .env("PYTHONPATH", pythonpath)
        .stdin(if occurrence_id.is_some() {
            std::process::Stdio::piped()
        } else {
            std::process::Stdio::null()
        })
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    // The script reaches the daemon over the REST API with a credential minted
    // for this spawn alone. The machine-local token would not do: shared
    // deployments reject it. The expiry backstops a round the budget cancels
    // before the revoke below runs.
    let ttl = if occurrence_id.is_some() {
        config["timeout_secs"]
            .as_i64()
            .unwrap_or(weaver_core::schedule::RUN_TIMEOUT_SECS)
    } else {
        get_int(&state.db, "watch.default_timeout_secs", 600)
            .await
            .max(1)
    } + ENGINE_TOKEN_GRACE_SECS;
    let token = crate::auth::create_engine_token(&state.db, ENGINE_TOKEN_NAME, Some(ttl)).await?;
    command.env("LOOM_TOKEN", &token.value);
    for key in WATCH_SCRIPT_STRIPPED_ENV {
        command.env_remove(key);
    }
    let started = std::time::Instant::now();
    let (out, script_exit) = if let Some(id) = occurrence_id {
        use tokio::io::AsyncWriteExt;
        crate::script_process::token(&state.db, id, &token.id).await?;
        let mut child = command.spawn()?;
        let pid = child
            .id()
            .ok_or_else(|| anyhow::anyhow!("script child has no pid"))?;
        let mut group = crate::script_process::GroupGuard(Some(pid));
        crate::script_process::register(&state.db, id, pid).await?;
        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| anyhow::anyhow!("script gate has no stdin"))?;
        stdin.write_all(b"run\n").await?;
        drop(stdin);
        let output = child.wait_with_output();
        tokio::pin!(output);
        let mut checks = tokio::time::interval(Duration::from_millis(20));
        let code = loop {
            tokio::select! {
                result = &mut output => {
                    let result = result?;
                    anyhow::bail!("script guardian exited early: {}", result.status);
                }
                _ = checks.tick() => {
                    match tokio::fs::read_to_string(&status_path).await {
                        Ok(value) => { if let Ok(code) = value.parse::<i64>() { break code; } }
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                        Err(error) => return Err(error.into()),
                    }
                }
            }
        };
        crate::script_process::stop(&state.db, id).await?;
        group.disarm();
        (output.await, Some(code))
    } else {
        (command.output().await, None)
    };
    crate::auth::revoke_engine_token(&state.db, &token.id).await?;
    let out = out.map_err(|e| {
        anyhow::anyhow!("spawning {interpreter} failed: {e} (is {interpreter} installed?)")
    })?;
    Ok(ScriptOutput {
        success: script_exit.map_or_else(|| out.status.success(), |code| code == 0),
        exit_code: script_exit.or_else(|| out.status.code().map(i64::from)),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        duration_ms: started.elapsed().as_millis() as i64,
    })
}

/// Evaluate a program's **subscription manifest** by running it in register
/// mode: the script prints its `{cron?, every?, on:[...]}` declaration instead
/// of running a round, and that becomes the watch's stored trigger. Returns
/// `None` when the program isn't a manifest-declaring script (a legacy script
/// that prints a round result), so the caller keeps the existing/default
/// trigger. Errors only on a spawn failure or a non-zero register exit.
///
/// This is the reconcile step: the engine calls it when a watch is created or
/// its program changes, so the script — not whoever wired it up — owns which
/// events wake it.
pub async fn evaluate_manifest(
    state: &AppState,
    program: &str,
    params: &Value,
) -> anyhow::Result<Option<watch_store::Trigger>> {
    let src = resolve_source(program)?;
    let config = json!({ "mode": "register", "program": program, "params": params });
    let out = spawn_script(state, &src, &config).await?;
    if !out.success {
        anyhow::bail!(
            "register mode exited with {}: {}",
            out.exit_code.unwrap_or(-1),
            tail(&out.stderr, 400)
        );
    }
    Ok(parse_manifest(&out.stdout))
}

/// The REST base URL a script subprocess targets — the daemon's own bound
/// address. A wildcard bind (`0.0.0.0` / `[::]`) is mapped to loopback, since
/// "every interface" is not a dialable host.
fn api_base(addr: &str) -> String {
    let dialable = addr
        .strip_prefix("0.0.0.0:")
        .or_else(|| addr.strip_prefix("[::]:"))
        .map(|port| format!("127.0.0.1:{port}"))
        .unwrap_or_else(|| addr.to_string());
    format!("http://{dialable}")
}

/// The largest stored stdout/stderr tail per run — enough to read a traceback
/// or a chatty progress log without an unbounded script bloating a row.
const STREAM_CAP: usize = 64_000;

/// Cap a captured stream to its [`STREAM_CAP`] tail for storage.
fn cap_stream(s: &str) -> String {
    tail(s, STREAM_CAP)
}

/// The last JSON object on stdout (the whole thing, or — so a script may log
/// progress lines first — the last line that is one).
fn parse_last_json_object(stdout: &str) -> Option<Value> {
    let trimmed = stdout.trim();
    let as_object = |t: &str| {
        serde_json::from_str::<Value>(t.trim())
            .ok()
            .filter(Value::is_object)
    };
    as_object(trimmed).or_else(|| trimmed.lines().rev().find_map(as_object))
}

/// The fields a script's result JSON contributes to a [`RoundResult`]. Named
/// (not a bare tuple) so the two same-typed `String` slots — `outcome` and
/// `summary` — can't be transposed at a call site.
struct ParsedRound {
    outcome: String,
    summary: String,
    actions: Value,
    /// The lookaside state to persist, if the script returned a `state` object
    /// (`None` = absent, leave the stored state alone).
    state: Option<Value>,
    /// The dynamic-wake request from the script's optional `wake_in`.
    wake: Wake,
}

/// Parse a script's stdout into its [`ParsedRound`]. The fields are read
/// leniently: a missing/unknown `outcome` reads as `ok`, a missing `summary` as
/// empty, a missing/non-array `actions` as none — so a minimal script stays
/// minimal. The optional `state` (an object) and `wake_in` (seconds) drive the
/// engine's lookaside-state and dynamic-wake bookkeeping.
fn parse_round_result(stdout: &str) -> Option<ParsedRound> {
    let obj = parse_last_json_object(stdout)?;
    let obj = obj.as_object()?;
    let outcome = obj
        .get("outcome")
        .and_then(Value::as_str)
        .filter(|o| watch_store::OUTCOMES.contains(o))
        .unwrap_or("ok");
    let summary = obj
        .get("summary")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let actions = obj
        .get("actions")
        .filter(|a| a.is_array())
        .cloned()
        .unwrap_or_else(|| Value::Array(vec![]));
    // Only an object is accepted as state; anything else is ignored (leave).
    let state = obj.get("state").filter(|s| s.is_object()).cloned();
    // `wake_in` absent → leave; <= 0 → clear; > 0 → re-fire in that many seconds.
    let wake = match obj.get("wake_in").and_then(Value::as_i64) {
        None => Wake::Leave,
        Some(secs) if secs > 0 => Wake::In(secs),
        Some(_) => Wake::Clear,
    };
    Some(ParsedRound {
        outcome: outcome.to_string(),
        summary: summary.to_string(),
        actions,
        state,
        wake,
    })
}

/// Parse a script's register-mode stdout into a [`watch_store::Trigger`] subscription
/// manifest, or `None` when it isn't one. A round result (an object carrying
/// `outcome`/`actions`) is *not* a manifest — that is a legacy script that
/// doesn't declare subscriptions, so the caller keeps the existing trigger. An
/// explicit (even empty) `{cron?, every?, on?}` object is accepted.
fn parse_manifest(stdout: &str) -> Option<watch_store::Trigger> {
    let value = parse_last_json_object(stdout)?;
    let obj = value.as_object()?;
    if obj.contains_key("outcome") || obj.contains_key("actions") {
        return None;
    }
    serde_json::from_value::<watch_store::Trigger>(value).ok()
}

/// The last `n` bytes-ish of a process stream (on a char boundary), so an
/// error summary carries the end of a traceback without unbounded length.
fn tail(s: &str, n: usize) -> String {
    let s = s.trim();
    if s.chars().count() <= n {
        return s.to_string();
    }
    let start = s
        .char_indices()
        .rev()
        .nth(n - 1)
        .map(|(i, _)| i)
        .unwrap_or(0);
    format!("…{}", &s[start..])
}

// ---------------------------------------------------------------------------
// The in-process entry point for the operator CLI (T8 will call this)
// ---------------------------------------------------------------------------

/// Fire `key` (a watch id or name) now, returning the run id. Used by the
/// operator's `loom watch run` (a later task) and by tests to drive a round
/// without waiting on the timer.
///
/// It **runs the round directly** rather than injecting a `manual` event: the
/// caller gets the run id synchronously and a result it can inspect, the round
/// bypasses cooldown (a deliberate "run now"), and there is no dependence on the
/// dispatcher's tick cadence. The no-overlap and timeout guardrails still apply.
/// An injected `manual` event would also work (the dispatcher handles it) but
/// would be fire-and-forget; the direct path is cleaner for an operator command.
pub async fn fire_now(
    state: &AppState,
    key: &str,
    dry_run: bool,
    reason: &str,
) -> anyhow::Result<i64> {
    let o = watch_store::resolve(&state.db, key)
        .await?
        .ok_or_else(|| anyhow::anyhow!("no watch '{key}'"))?;
    // A fresh, request-scoped in-flight set: a direct operator run is its own
    // no-overlap domain (the engine loop guards its own concurrent fires).
    let in_flight = new_in_flight();
    let reason = if reason.is_empty() { "manual" } else { reason };
    tracing::info!(watch = %o.id, name = %o.name, reason, dry_run, "operator fired watch now");
    fire(
        state,
        &in_flight,
        &o,
        reason,
        dry_run,
        &TriggerCtx::manual(),
    )
    .await
    .ok_or_else(|| anyhow::anyhow!("round skipped before it could open a run row"))
}

// ---------------------------------------------------------------------------
// Warm-session lifecycle (T12)
// ---------------------------------------------------------------------------

/// Ensure the warm watch `o` has its long-lived, engine-managed session,
/// returning its id. **Idempotent and reuse-first**: if `o` already owns a live
/// managed session, that id is returned (and re-linked into `warm_session_id` if
/// it had drifted) — no duplicate is spawned. The session id is stable across
/// rounds and across a daemon restart, which is what gives the watch its
/// across-round memory.
///
/// On first need it forks a dedicated worktree and brings up a real terminal session
/// (via [`crate::lifecycle::create_warm_session`], the same launch machinery ordinary
/// sessions use), stamps it `managed_by = o.id` so the fleet hides it, and
/// records its id on the watch.
///
/// A non-warm watch (`params.warm` unset) returns `Ok(None)` without
/// spawning anything. The repo to anchor the worktree is the watch's
/// `scope.repo`, else the most recently used repo; a watch with no repo to
/// anchor errors rather than guessing.
pub async fn ensure_warm_session(state: &AppState, o: &Watch) -> anyhow::Result<Option<String>> {
    if !o.warm() {
        return Ok(None);
    }

    // The watch id is the stable managed identity. Recheck reuse only after
    // owning it, then retain the claim through provisioning and linkage so two
    // concurrent rounds cannot create hidden duplicate capacity consumers.
    let _managed_permit = state.launch_gate.acquire_managed(&o.id).await;

    // Reuse-first: an existing live managed session is the warm session. Keep its
    // id and (cheaply) repair the watch linkage if it drifted.
    if let Some(existing) = session_mod::active_managed_by(&state.db, &o.id).await? {
        if o.warm_session_id.as_deref() != Some(existing.id.as_str()) {
            tracing::info!(watch = %o.id, session = %existing.id, "repairing drifted warm session linkage");
            watch_store::set_warm_session(&state.db, &o.id, Some(&existing.id)).await?;
        } else {
            tracing::debug!(watch = %o.id, session = %existing.id, "reusing existing warm session");
        }
        return Ok(Some(existing.id));
    }

    // First need: anchor a worktree in the scoped repo, else the most-recent one.
    let repo_root = match o.scope().repo {
        Some(r) => std::path::PathBuf::from(r),
        None => {
            let recent = crate::repo::recent(&state.db, 1).await?;
            let r = recent.into_iter().next().ok_or_else(|| {
                anyhow::anyhow!("no repo to anchor a warm session for '{}'", o.name)
            })?;
            std::path::PathBuf::from(r.repo_root)
        }
    };

    let session = crate::lifecycle::create_warm_session(state, o, &repo_root)
        .await
        .map_err(|e| anyhow::anyhow!("creating warm session: {e}"))?;
    watch_store::set_warm_session(&state.db, &o.id, Some(&session.id)).await?;
    tracing::info!(watch = %o.id, session = %session.id, "watch warm session created");
    Ok(Some(session.id))
}

/// Parse an ISO-8601 timestamp (the [`weaver_core::db::now_iso`] format) to UTC.
fn parse_iso(ts: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(ts)
        .ok()
        .map(|dt| dt.with_timezone(&Utc))
}

/// Format a UTC time as the ISO-8601 string the rest of weaver stores.
fn iso(dt: DateTime<Utc>) -> String {
    dt.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every credential a builtin harness reads must be stripped from a watch
    /// script's environment. A new harness credential that is not listed here
    /// would otherwise reach operator-authored scripts.
    #[test]
    fn every_harness_credential_is_stripped_from_watch_scripts() {
        for key in [
            "ANTHROPIC_API_KEY",
            "CLAUDE_CODE_OAUTH_TOKEN",
            "OPENAI_API_KEY",
            "CURSOR_API_KEY",
            "CURSOR_AUTH_TOKEN",
            "OPENCODE_CONFIG_CONTENT",
            "OPENCODE_CREDENTIALS_JSON",
        ] {
            assert!(
                WATCH_SCRIPT_STRIPPED_ENV.contains(&key),
                "{key} is a harness credential but watch scripts inherit it"
            );
        }
    }

    #[test]
    fn parse_round_result_is_lenient_but_requires_an_object() {
        // The full contract round-trips.
        let r = parse_round_result(
            r#"{"outcome":"noop","summary":"all calm","actions":[{"would":"mark"}]}"#,
        )
        .unwrap();
        assert_eq!(r.outcome, "noop");
        assert_eq!(r.summary, "all calm");
        assert_eq!(r.actions.as_array().unwrap().len(), 1);

        // A minimal object gets the lenient defaults; an unknown outcome
        // clamps to `ok` rather than inventing a new state.
        let r = parse_round_result(r#"{"outcome":"sideways"}"#).unwrap();
        assert_eq!(r.outcome, "ok");
        assert_eq!(r.summary, "");
        assert_eq!(r.actions, Value::Array(vec![]));

        // A script may log progress lines first; the result is the last JSON
        // object line on stdout.
        let r = parse_round_result(
            "surveying...\n3 sessions seen\n{\"outcome\":\"ok\",\"summary\":\"done\"}\n",
        )
        .unwrap();
        assert_eq!(r.summary, "done");

        // Anything without a JSON object is a contract violation.
        assert!(parse_round_result("").is_none());
        assert!(parse_round_result("not json").is_none());
        assert!(parse_round_result("[1, 2]").is_none());
    }

    #[test]
    fn parse_round_result_reads_state_and_wake() {
        // No state / no wake_in → leave both alone.
        let r = parse_round_result(r#"{"outcome":"ok"}"#).unwrap();
        assert!(r.state.is_none());
        assert_eq!(r.wake, Wake::Leave);

        // A state object is captured; wake_in > 0 schedules a re-fire.
        let r = parse_round_result(r#"{"outcome":"ok","state":{"s":{"attempts":2}},"wake_in":30}"#)
            .unwrap();
        assert_eq!(r.state.unwrap(), serde_json::json!({"s":{"attempts":2}}));
        assert_eq!(r.wake, Wake::In(30));

        // wake_in 0 (or negative) clears the pending wake — "I'm done".
        let r = parse_round_result(r#"{"outcome":"noop","wake_in":0}"#).unwrap();
        assert_eq!(r.wake, Wake::Clear);
        let r = parse_round_result(r#"{"outcome":"noop","wake_in":-5}"#).unwrap();
        assert_eq!(r.wake, Wake::Clear);

        // A non-object state is ignored rather than persisted as junk.
        let r = parse_round_result(r#"{"outcome":"ok","state":"nope"}"#).unwrap();
        assert!(r.state.is_none());
    }

    #[test]
    fn parse_manifest_accepts_declarations_not_round_results() {
        // A subscription manifest parses into a Trigger.
        let t = parse_manifest(r#"{"on":["pr.merged","pr.opened"]}"#).unwrap();
        assert_eq!(t.on, vec!["pr.merged", "pr.opened"]);
        let t = parse_manifest(r#"{"cron":"0 * * * *"}"#).unwrap();
        assert_eq!(t.cron.as_deref(), Some("0 * * * *"));
        // An empty manifest is a valid "manual only" declaration.
        assert!(parse_manifest("{}").is_some());
        // A round result is NOT a manifest — a legacy script that doesn't
        // declare subscriptions; the caller keeps the existing trigger.
        assert!(parse_manifest(r#"{"outcome":"ok","summary":"x","actions":[]}"#).is_none());
        // A script may log first; the last object wins.
        let t = parse_manifest("registering...\n{\"every\":\"15m\"}\n").unwrap();
        assert_eq!(t.every.as_deref(), Some("15m"));
    }

    #[test]
    fn has_pep723_detects_the_inline_metadata_block() {
        assert!(has_pep723(
            "# /// script\n# dependencies = []\n# ///\nprint()"
        ));
        assert!(has_pep723("#!/usr/bin/env python3\n# /// script\n# ///\n"));
        assert!(!has_pep723("import weaver_loom\n"));
        assert!(!has_pep723("# script\n# ///\n"));
    }

    #[test]
    fn api_base_maps_wildcard_binds_to_loopback() {
        assert_eq!(api_base("127.0.0.1:7878"), "http://127.0.0.1:7878");
        assert_eq!(api_base("0.0.0.0:7878"), "http://127.0.0.1:7878");
        assert_eq!(api_base("[::]:7878"), "http://127.0.0.1:7878");
    }

    #[test]
    fn tail_keeps_the_end_of_long_streams() {
        assert_eq!(tail("short", 10), "short");
        assert_eq!(tail("a long traceback line", 4), "…line");
        // Multi-byte chars stay on a boundary.
        assert_eq!(tail("héllo wörld", 4), "…örld");
    }

    use crate::builtins::python3_available;

    /// Boot seeding gives every builtin program a watch row on its suggested
    /// enabled/default state — and leaves existing rows exactly as they are
    /// on a re-run, so a user's disable/reconfigure survives restarts.
    #[tokio::test]
    async fn seed_builtins_is_idempotent_and_uses_program_defaults() {
        let db = crate::db::connect_in_memory().await.unwrap();
        seed_builtins(&db).await.unwrap();
        let all = watch_store::list(&db).await.unwrap();
        assert_eq!(all.len(), crate::builtins::BUILTINS.len());
        for w in &all {
            let builtin = crate::builtins::find(&w.program).unwrap();
            assert_eq!(
                w.enabled, builtin.default_enabled,
                "{}: builtin enabled default",
                w.name
            );
            assert_eq!(w.program, format!("builtin:{}", w.name));
        }

        // Disable one, then re-seed: nothing is re-created or re-enabled.
        watch_store::set_enabled(&db, &all[0].id, false)
            .await
            .unwrap();
        seed_builtins(&db).await.unwrap();
        let after = watch_store::list(&db).await.unwrap();
        assert_eq!(after.len(), all.len(), "re-seed adds nothing");
        assert!(!after.iter().find(|w| w.id == all[0].id).unwrap().enabled);

        // A deleted builtin comes back (stock watches re-seed on boot).
        watch_store::delete(&db, &all[0].id).await.unwrap();
        seed_builtins(&db).await.unwrap();
        let restored = watch_store::list(&db).await.unwrap();
        assert_eq!(restored.len(), all.len());
        let restored_watch = restored.iter().find(|w| w.name == all[0].name).unwrap();
        let builtin = crate::builtins::find(&restored_watch.program).unwrap();
        assert_eq!(restored_watch.enabled, builtin.default_enabled);
    }

    /// An `AppState` over a fresh in-memory db plus a watch registered on
    /// `program` — the minimum for a [`fire`] round to run a script end to end.
    /// A booted server always has a primary user; the spawn's credential is
    /// minted in that user's name.
    async fn script_fixture(program: &str) -> (AppState, Watch) {
        let db = crate::db::connect_in_memory().await.unwrap();
        crate::auth::add_user(&db, "owner", None, None, None, crate::auth::UserRole::Admin)
            .await
            .unwrap();
        let state = AppState {
            ctx: crate::Ctx {
                db: db.clone(),
                bus: events::EventBus::new(),
                addr: "127.0.0.1:0".to_string(),
            },
            trigger: crate::github_trigger::GithubTrigger::production(db.clone()),
            ide: std::sync::Arc::new(crate::ide::IdeManager::new(crate::ide::ide_home())),
            acp: crate::acp::AcpRegistry::new(),
            launch_gate: crate::launch_gate::RepoLaunchGate::default(),
            live_launches: Default::default(),
        };
        let o = watch_store::create(
            &state.db,
            &watch_store::NewWatch {
                name: "script-test".to_string(),
                program: program.to_string(),
                params: r#"{"label":"weaver"}"#.to_string(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        (state, o)
    }

    /// A custom script file round-trips the whole contract **through the
    /// vendored `weaver_loom` module**: the engine puts the API layer on
    /// PYTHONPATH, the `Round` context exposes the `$WEAVER_WATCH` config
    /// (params and the dry-run flag included), and `finish()`'s printed
    /// `{outcome, summary, actions}` lands on the run row.
    #[tokio::test]
    async fn run_script_round_trips_the_contract() {
        if !python3_available() {
            eprintln!("skipping: python3 not on PATH");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("echo_config.py");
        std::fs::write(
            &script,
            r#"
import json
from weaver_loom import Round
rnd = Round()
rnd.would("label", note="from the script")
rnd.finish("name=%s label=%s dry=%s api=%s" % (
    rnd.name, rnd.params["label"], json.dumps(rnd.dry_run), rnd.client.base))
"#,
        )
        .unwrap();

        let (state, o) = script_fixture(&script.display().to_string()).await;
        let run_id = fire(
            &state,
            &new_in_flight(),
            &o,
            "manual",
            true,
            &TriggerCtx::manual(),
        )
        .await
        .unwrap();
        let run = watch_store::recent_runs(&state.db, &o.id, 10)
            .await
            .unwrap()
            .into_iter()
            .find(|r| r.id == run_id)
            .unwrap();
        assert_eq!(run.outcome, "ok", "summary: {}", run.summary);
        // The execution log captured the script's output and a clean exit.
        assert_eq!(run.exit_code, Some(0));
        assert!(run.duration_ms.is_some());
        assert_eq!(run.trigger_event, "manual");
        assert!(
            run.summary
                .contains("name=script-test label=weaver dry=true api=http://127.0.0.1:0"),
            "the script saw its config through the module: {}",
            run.summary
        );
        let actions: Value = serde_json::from_str(&run.actions).unwrap();
        assert_eq!(actions[0]["would"], "label");
    }

    /// A round that returns `state` and `wake_in` has both persisted on the
    /// watch row: the lookaside state carries to the next round, and the
    /// dynamic wake is armed for a self-scheduled recheck.
    #[tokio::test]
    async fn fire_persists_state_and_wake() {
        if !python3_available() {
            eprintln!("skipping: python3 not on PATH");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("stateful.py");
        std::fs::write(
            &script,
            r#"
from weaver_loom import Round
rnd = Round()
# Echo the prior state's counter, incremented, and schedule a recheck.
n = (rnd.state.get("n") or 0) + 1
rnd.set_state({"n": n})
rnd.wake_in(30)
rnd.finish("counted to %d" % n)
"#,
        )
        .unwrap();

        let (state, o) = script_fixture(&script.display().to_string()).await;
        // First round: no prior state → n = 1, wake armed.
        fire(
            &state,
            &new_in_flight(),
            &o,
            "manual",
            false,
            &TriggerCtx::manual(),
        )
        .await
        .unwrap();
        let after = watch_store::get(&state.db, &o.id).await.unwrap().unwrap();
        assert_eq!(after.state(), serde_json::json!({"n": 1}));
        assert!(after.wake_at.is_some(), "a wake_in armed wake_at");

        // Second round reads the persisted state back: n = 2.
        fire(
            &state,
            &new_in_flight(),
            &after,
            "manual",
            false,
            &TriggerCtx::manual(),
        )
        .await
        .unwrap();
        let after = watch_store::get(&state.db, &o.id).await.unwrap().unwrap();
        assert_eq!(after.state(), serde_json::json!({"n": 2}));
    }

    /// A self-scheduled `wake` fire bypasses cooldown, where a plain `cron` fire
    /// inside the window is skipped — so a global cooldown can never strand a
    /// backoff recheck the watch armed for itself.
    #[tokio::test]
    async fn wake_bypasses_cooldown_but_cron_is_gated() {
        if !python3_available() {
            eprintln!("skipping: python3 not on PATH");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("noop.py");
        std::fs::write(
            &script,
            "from weaver_loom import Round\nRound().finish('ok')\n",
        )
        .unwrap();
        let (state, _) = script_fixture(&script.display().to_string()).await;
        // A long cooldown so a back-to-back re-fire would normally be skipped.
        let o = watch_store::create(
            &state.db,
            &watch_store::NewWatch {
                name: "gated".to_string(),
                program: script.display().to_string(),
                cooldown_secs: 3600,
                ..Default::default()
            },
        )
        .await
        .unwrap();

        // Seed last_run_at via a manual run (manual bypasses cooldown). A fresh
        // in-flight set per fire — each is its own no-overlap domain, sidestepping
        // the async drop of the guard between sequential calls.
        fire(
            &state,
            &new_in_flight(),
            &o,
            "manual",
            false,
            &TriggerCtx::manual(),
        )
        .await
        .unwrap();
        let o = watch_store::get(&state.db, &o.id).await.unwrap().unwrap();

        // A plain cron re-fire inside the window is skipped…
        let cron_id = fire(
            &state,
            &new_in_flight(),
            &o,
            "cron",
            false,
            &TriggerCtx::scheduled(),
        )
        .await
        .unwrap();
        // …but a self-scheduled wake runs anyway.
        let wake_id = fire(
            &state,
            &new_in_flight(),
            &o,
            "wake",
            false,
            &TriggerCtx::scheduled(),
        )
        .await
        .unwrap();

        let runs = watch_store::recent_runs(&state.db, &o.id, 10)
            .await
            .unwrap();
        let outcome = |id| runs.iter().find(|r| r.id == id).unwrap().outcome.as_str();
        assert_eq!(outcome(cron_id), "skipped", "cron is gated by cooldown");
        assert_ne!(outcome(wake_id), "skipped", "wake bypasses cooldown");
    }

    /// Holding `judge` makes a watch agentic: automatic cron and dynamic-wake
    /// rounds both respect the engine's 15-minute floor even when the watch and
    /// global default request no cooldown. A manual authoring run still bypasses
    /// the floor.
    #[tokio::test]
    async fn agentic_watch_has_a_non_bypassable_automatic_cooldown() {
        if !python3_available() {
            eprintln!("skipping: python3 not on PATH");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("agentic-noop.py");
        std::fs::write(
            &script,
            "from weaver_loom import Round\nRound().finish('ok')\n",
        )
        .unwrap();
        let (state, _) = script_fixture(&script.display().to_string()).await;
        let o = watch_store::create(
            &state.db,
            &watch_store::NewWatch {
                name: "agentic-gated".to_string(),
                program: script.display().to_string(),
                capabilities: vec!["observe".to_string(), "judge".to_string()],
                ..Default::default()
            },
        )
        .await
        .unwrap();

        fire(
            &state,
            &new_in_flight(),
            &o,
            "manual",
            false,
            &TriggerCtx::manual(),
        )
        .await
        .unwrap();
        let o = watch_store::get(&state.db, &o.id).await.unwrap().unwrap();
        let cron_id = fire(
            &state,
            &new_in_flight(),
            &o,
            "cron",
            false,
            &TriggerCtx::scheduled(),
        )
        .await
        .unwrap();
        let wake_id = fire(
            &state,
            &new_in_flight(),
            &o,
            "wake",
            false,
            &TriggerCtx::scheduled(),
        )
        .await
        .unwrap();

        let runs = watch_store::recent_runs(&state.db, &o.id, 10)
            .await
            .unwrap();
        for id in [cron_id, wake_id] {
            let run = runs.iter().find(|r| r.id == id).unwrap();
            assert_eq!(run.outcome, "skipped");
            assert!(
                run.summary
                    .contains(&format!("cooldown: {AGENTIC_MIN_COOLDOWN_SECS}s")),
                "agentic floor is recorded: {}",
                run.summary
            );
        }
    }

    /// A due `wake_at` makes the timer emit one `cron` tick for that watch
    /// and clear the column — the dynamic self-trigger, working for a reactive
    /// watch the scheduled timer would otherwise never visit.
    #[tokio::test]
    async fn timer_fires_a_due_wake_once_and_clears_it() {
        let db = crate::db::connect_in_memory().await.unwrap();
        let state = AppState {
            ctx: crate::Ctx {
                db: db.clone(),
                bus: events::EventBus::new(),
                addr: "127.0.0.1:0".to_string(),
            },
            trigger: crate::github_trigger::GithubTrigger::production(db.clone()),
            ide: std::sync::Arc::new(crate::ide::IdeManager::new(crate::ide::ide_home())),
            acp: crate::acp::AcpRegistry::new(),
            launch_gate: crate::launch_gate::RepoLaunchGate::default(),
            live_launches: Default::default(),
        };
        // A reactive watch (no cron) — the scheduled half of the timer skips
        // it; only the wake half should fire it.
        let o = watch_store::create(
            &state.db,
            &watch_store::NewWatch {
                name: "waker".to_string(),
                trigger_spec: r#"{"on":["session.idle"]}"#.to_string(),
                enabled: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        watch_store::set_wake_at(&state.db, &o.id, Some("2000-01-01T00:00:00.000Z"))
            .await
            .unwrap();

        tick_timer(&state).await;

        // Exactly one cron tick naming this watch, and the wake is cleared.
        let crons: Vec<_> = events::since(&state.db, 0)
            .await
            .unwrap()
            .into_iter()
            .filter(|e| {
                e.kind == "cron"
                    && e.data.get("watch").and_then(Value::as_str) == Some(o.id.as_str())
            })
            .collect();
        assert_eq!(crons.len(), 1, "one wake tick emitted");
        assert_eq!(
            crons[0].data.get("wake").and_then(Value::as_bool),
            Some(true),
            "the wake tick is marked so it bypasses cooldown"
        );
        assert!(
            watch_store::get(&state.db, &o.id)
                .await
                .unwrap()
                .unwrap()
                .wake_at
                .is_none(),
            "wake_at cleared so it is strictly one-shot"
        );

        // A second pass with no wake set emits no further tick.
        tick_timer(&state).await;
        let crons = events::since(&state.db, 0)
            .await
            .unwrap()
            .into_iter()
            .filter(|e| e.kind == "cron")
            .count();
        assert_eq!(crons, 1, "no re-fire once the wake is consumed");
    }

    #[tokio::test]
    async fn scheduled_script_commits_state_wake_and_noop_and_stops_descendants() {
        if !python3_available() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("scheduled.py");
        let pid_file = dir.path().join("child-pid");
        std::fs::write(&script, r#"
import subprocess
from pathlib import Path
from weaver_loom import Round
rnd = Round()
child = subprocess.Popen(['sleep', '3600'], stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
Path(rnd.params['pid_file']).write_text(str(child.pid))
rnd.set_state({'count': 1, 'trigger': rnd.trigger})
rnd.wake_in(30)
rnd.finish('mechanical check complete')
"#).unwrap();
        let (state, _) = script_fixture(&script.display().to_string()).await;
        let watch = watch_store::create(
            &state.db,
            &watch_store::NewWatch {
                name: "scheduled-stateful".into(),
                program: script.display().to_string(),
                enabled: true,
                trigger_spec: r#"{"every":"30m"}"#.into(),
                params: json!({"pid_file":pid_file}).to_string(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let run_id = fire(
            &state,
            &new_in_flight(),
            &watch,
            "manual",
            false,
            &TriggerCtx {
                event: "pr.merged".into(),
                session: Some("target-session".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let occurrence = weaver_core::occurrence::active(&state.db)
            .await
            .unwrap()
            .remove(0);
        execute_script_occurrence(&state, &occurrence)
            .await
            .unwrap();
        let run = watch_store::recent_runs(&state.db, &watch.id, 1)
            .await
            .unwrap()
            .remove(0);
        assert_eq!(run.id, run_id);
        assert_eq!(run.outcome, "noop", "{}", run.summary);
        assert_eq!(run.exit_code, Some(0));
        let after = watch_store::get(&state.db, &watch.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            after.state(),
            json!({"count":1,"trigger":{"event":"pr.merged","session":"target-session"}})
        );
        assert!(after.wake_at.is_some());
        let pid = std::fs::read_to_string(pid_file).unwrap();
        let alive = weaver_core::process_identity::running(pid.trim().parse().unwrap()).unwrap();
        assert!(!alive, "background child survived successful execution");
        assert!(weaver_core::occurrence::active(&state.db)
            .await
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn interrupted_script_is_not_replayed_and_pending_pause_prevents_execution() {
        if !python3_available() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("marker.py");
        let marker = dir.path().join("must-not-exist");
        std::fs::write(
            &script,
            format!(
                "from pathlib import Path\nPath({:?}).write_text('replayed')\n",
                marker.display().to_string()
            ),
        )
        .unwrap();
        let (state, _) = script_fixture(&script.display().to_string()).await;
        let watch = watch_store::create(
            &state.db,
            &watch_store::NewWatch {
                name: "recover-script".into(),
                program: script.display().to_string(),
                enabled: true,
                trigger_spec: r#"{"every":"30m"}"#.into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        fire(
            &state,
            &new_in_flight(),
            &watch,
            "manual",
            false,
            &TriggerCtx::manual(),
        )
        .await
        .unwrap();
        let occurrence = weaver_core::occurrence::active(&state.db)
            .await
            .unwrap()
            .remove(0);
        assert!(crate::script_process::claim(&state.db, &occurrence)
            .await
            .unwrap());
        let guardian = tokio::process::Command::new("sh")
            .args(["-c", "sleep 3600 & wait"])
            .process_group(0)
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let pid = guardian.id().unwrap();
        crate::script_process::register(&state.db, &occurrence.id, pid)
            .await
            .unwrap();
        sqlx::query("UPDATE watch_occurrences SET script_process = json_set(script_process,'$.owner.started','dead-owner') WHERE id = ?").bind(&occurrence.id).execute(&state.db).await.unwrap();
        let running = weaver_core::occurrence::active(&state.db)
            .await
            .unwrap()
            .remove(0);
        execute_script_occurrence(&state, &running).await.unwrap();
        assert!(!marker.exists());
        assert_eq!(
            watch_store::recent_runs(&state.db, &watch.id, 1)
                .await
                .unwrap()[0]
                .outcome,
            "error"
        );
        assert!(weaver_core::occurrence::active(&state.db)
            .await
            .unwrap()
            .is_empty());
        assert!(!guardian.wait_with_output().await.unwrap().status.success());
        weaver_core::occurrence::enqueue(
            &state.db,
            &watch,
            &weaver_core::occurrence::EnqueueRequest {
                due: Utc::now(),
                reason: "schedule-test",
                automatic: true,
                dry_run: false,
                trigger_context: json!({"event":"cron"}),
            },
            Utc::now(),
        )
        .await
        .unwrap();
        watch_store::set_enabled(&state.db, &watch.id, false)
            .await
            .unwrap();
        let pending = weaver_core::occurrence::active(&state.db)
            .await
            .unwrap()
            .remove(0);
        execute_script_occurrence(&state, &pending).await.unwrap();
        assert!(!marker.exists());
        assert_eq!(
            weaver_core::occurrence::history(&state.db, &watch.id, 10)
                .await
                .unwrap()[0]
                .status,
            weaver_core::occurrence::OccurrenceStatus::Cancelled
        );
    }

    #[tokio::test]
    async fn scheduled_script_timeout_kills_the_tree_and_releases_overlap() {
        if !python3_available() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("blocked.py");
        let pid_file = dir.path().join("child-pid");
        std::fs::write(
            &script,
            r#"
import subprocess
import sys
from pathlib import Path
from weaver_loom import Round
rnd = Round()
if rnd.dry_run:
    rnd.finish('dry run')
    sys.exit(0)
child = subprocess.Popen(['sleep', '3600'])
Path(rnd.params['pid_file']).write_text(str(child.pid))
child.wait()
"#,
        )
        .unwrap();
        let (state, _) = script_fixture(&script.display().to_string()).await;
        let watch = watch_store::create(
            &state.db,
            &watch_store::NewWatch {
                name: "scheduled-timeout".into(),
                program: script.display().to_string(),
                enabled: true,
                trigger_spec: r#"{"every":"30m"}"#.into(),
                params: json!({"pid_file":pid_file}).to_string(),
                run_timeout_secs: 1,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        fire(
            &state,
            &new_in_flight(),
            &watch,
            "manual",
            false,
            &TriggerCtx::manual(),
        )
        .await
        .unwrap();
        let occurrence = weaver_core::occurrence::active(&state.db)
            .await
            .unwrap()
            .remove(0);
        execute_script_occurrence(&state, &occurrence)
            .await
            .unwrap();
        assert_eq!(
            watch_store::recent_runs(&state.db, &watch.id, 1)
                .await
                .unwrap()[0]
                .outcome,
            "error"
        );
        let pid = std::fs::read_to_string(pid_file).unwrap();
        // A script that the deadline killed while it wrote the pid leaves the file
        // empty, and there is then no pid to check.
        let alive = !pid.trim().is_empty()
            && weaver_core::process_identity::running(pid.trim().parse().unwrap()).unwrap();
        assert!(!alive, "background child survived deadline");
        assert!(weaver_core::occurrence::active(&state.db)
            .await
            .unwrap()
            .is_empty());
        watch_store::set_enabled(&state.db, &watch.id, false)
            .await
            .unwrap();
        fire(
            &state,
            &new_in_flight(),
            &watch,
            "run (dry)",
            true,
            &TriggerCtx::manual(),
        )
        .await
        .unwrap();
        assert_eq!(
            weaver_core::occurrence::active(&state.db)
                .await
                .unwrap()
                .len(),
            1
        );
        let dry = weaver_core::occurrence::active(&state.db)
            .await
            .unwrap()
            .remove(0);
        execute_script_occurrence(&state, &dry).await.unwrap();
        assert_eq!(
            watch_store::recent_runs(&state.db, &watch.id, 1)
                .await
                .unwrap()[0]
                .outcome,
            "noop"
        );
    }

    /// A failing script errors the round with the stderr tail in the summary,
    /// and a missing program file errors rather than wedging.
    #[tokio::test]
    async fn run_script_failures_are_recorded_as_errors() {
        if !python3_available() {
            eprintln!("skipping: python3 not on PATH");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("boom.py");
        std::fs::write(&script, "raise RuntimeError('kaboom')\n").unwrap();

        let (state, o) = script_fixture(&script.display().to_string()).await;
        let run_id = fire(
            &state,
            &new_in_flight(),
            &o,
            "manual",
            false,
            &TriggerCtx::manual(),
        )
        .await
        .unwrap();
        let run = watch_store::recent_runs(&state.db, &o.id, 10)
            .await
            .unwrap()
            .into_iter()
            .find(|r| r.id == run_id)
            .unwrap();
        assert_eq!(run.outcome, "error");
        assert!(
            run.summary.contains("kaboom"),
            "the stderr tail names the failure: {}",
            run.summary
        );
        // A failed round still records its execution log: the traceback on
        // stderr and the non-zero exit code.
        assert!(
            run.stderr.contains("kaboom"),
            "stderr captured: {}",
            run.stderr
        );
        assert_eq!(run.exit_code, Some(1));
    }
}
