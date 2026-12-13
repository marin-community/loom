//! Durable, idempotent automation-run reservations.

use std::collections::HashSet;

use anyhow::Result;
use sqlx::{FromRow, Row};
use weaver_api::{RunListScope, RunView};

use crate::db::{now_iso, Db};

const PROVISIONING_TIMEOUT: &str = "session provisioning timed out after one minute";
const PREVIOUS_PROVISIONING_TIMEOUT: &str = "session provisioning timed out after five minutes";

pub const ARCHIVED_LAUNCH_SUMMARY: &str = "launch attempt archived by user";

#[derive(Debug, Clone, FromRow)]
pub struct Run {
    pub id: String,
    pub actor_subject: String,
    pub source: String,
    pub service_tag: String,
    pub profile: String,
    pub idempotency_key: String,
    pub channel: Option<String>,
    pub request_json: String,
    pub session_id: String,
    pub status: String,
    pub outcome: Option<String>,
    pub summary: String,
    pub created_at: String,
    pub updated_at: String,
}

impl From<Run> for RunView {
    fn from(run: Run) -> Self {
        let watch_id = serde_json::from_str::<serde_json::Value>(&run.request_json)
            .ok()
            .and_then(|value| value["watch_id"].as_str().map(str::to_string));
        Self {
            id: run.id,
            actor_subject: run.actor_subject,
            source: run.source,
            watch_id,
            service_tag: run.service_tag,
            profile: run.profile,
            idempotency_key: run.idempotency_key,
            channel: run.channel,
            session_id: run.session_id,
            status: run.status,
            outcome: run.outcome,
            summary: run.summary,
            created_at: run.created_at,
            updated_at: run.updated_at,
        }
    }
}

pub enum Reservation {
    Created(Run),
    Existing(Run),
}

pub struct NewRun<'a> {
    pub subject: &'a str,
    pub source: &'a str,
    pub service_tag: &'a str,
    pub profile: &'a str,
    pub idempotency_key: &'a str,
    pub channel: Option<&'a str>,
    pub request_json: &'a str,
}

pub enum ChannelAction {
    Launch(Run),
    Prompt(Run),
    Ready(Run),
    Busy(Run),
}

#[derive(FromRow)]
struct ChannelOwner {
    owner_run_id: String,
    session_id: String,
    run_status: String,
    run_updated_at: String,
    session_status: Option<String>,
    session_protocol: Option<String>,
}

pub fn validate_channel(channel: &str) -> Result<()> {
    if channel.is_empty()
        || channel.len() > 64
        || !channel
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b':' | b'-'))
    {
        anyhow::bail!("channel must be 1-64 ASCII letters, digits, '.', '_', ':', or '-'");
    }
    Ok(())
}

pub async fn reserve(db: &Db, request: NewRun<'_>) -> Result<Reservation> {
    let id = weaver_core::branch::new_id();
    let session_id = weaver_core::branch::new_id();
    let now = now_iso();
    let result = sqlx::query(
        "INSERT INTO automation_runs
         (id, actor_subject, source, service_tag, profile, idempotency_key, channel,
          request_json, session_id, status, created_at, updated_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, 'creating', ?, ?)
         ON CONFLICT(actor_subject, idempotency_key) DO NOTHING",
    )
    .bind(&id)
    .bind(request.subject)
    .bind(request.source)
    .bind(request.service_tag)
    .bind(request.profile)
    .bind(request.idempotency_key)
    .bind(request.channel)
    .bind(request.request_json)
    .bind(&session_id)
    .bind(&now)
    .bind(&now)
    .execute(db)
    .await?;
    let run = get_by_key(db, request.subject, request.idempotency_key)
        .await?
        .expect("inserted or conflicting automation run exists");
    Ok(if result.rows_affected() == 1 {
        Reservation::Created(run)
    } else {
        Reservation::Existing(run)
    })
}

pub async fn route_channel(db: &Db, run_id: &str) -> Result<ChannelAction> {
    let mut tx = weaver_core::db::begin_immediate(db).await?;
    let mut run = sqlx::query_as::<_, Run>("SELECT * FROM automation_runs WHERE id = ?")
        .bind(run_id)
        .fetch_one(&mut *tx)
        .await?;
    // Idempotent redelivery observes a terminal attempt; it must never reclaim
    // the channel and turn an operator cancellation back into provisioning.
    if matches!(run.status.as_str(), "failed" | "cancelled" | "completed") {
        tx.commit().await?;
        return Ok(ChannelAction::Ready(run));
    }
    let channel = run
        .channel
        .clone()
        .ok_or_else(|| anyhow::anyhow!("automation run has no channel"))?;
    validate_channel(&channel)?;

    let owner = sqlx::query_as::<_, ChannelOwner>(
        "SELECT c.owner_run_id, c.session_id, r.status AS run_status,
                r.updated_at AS run_updated_at, s.status AS session_status,
                s.protocol AS session_protocol
         FROM automation_channels c
         JOIN automation_runs r ON r.id = c.owner_run_id
         LEFT JOIN sessions s ON s.id = c.session_id
         WHERE c.actor_subject = ? AND c.source = ? AND c.service_tag = ?
           AND c.profile = ? AND c.channel = ?",
    )
    .bind(&run.actor_subject)
    .bind(&run.source)
    .bind(&run.service_tag)
    .bind(&run.profile)
    .bind(&channel)
    .fetch_optional(&mut *tx)
    .await?;

    // The session row can exist before the launch owner finishes provisioning.
    let owner_is_provisioning = owner.as_ref().is_some_and(|owner| {
        owner.run_status == "creating" && owner.run_updated_at > stale_provisioning_cutoff()
    });
    let action = match owner {
        None => {
            sqlx::query(
                "INSERT INTO automation_channels
                 (actor_subject, source, service_tag, profile, channel, owner_run_id,
                  session_id, updated_at)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(&run.actor_subject)
            .bind(&run.source)
            .bind(&run.service_tag)
            .bind(&run.profile)
            .bind(&channel)
            .bind(&run.id)
            .bind(&run.session_id)
            .bind(now_iso())
            .execute(&mut *tx)
            .await?;
            ChannelAction::Launch(run)
        }
        Some(owner) if owner_is_provisioning && owner.owner_run_id == run.id => {
            ChannelAction::Busy(run)
        }
        Some(owner)
            if owner_is_provisioning
                || matches!(
                    owner.session_status.as_deref(),
                    Some("created" | "orphaned")
                ) =>
        {
            sqlx::query(
                "UPDATE automation_runs SET status = 'waiting', updated_at = ? WHERE id = ?",
            )
            .bind(now_iso())
            .bind(&run.id)
            .execute(&mut *tx)
            .await?;
            run.status = "waiting".to_string();
            ChannelAction::Busy(run)
        }
        // Reuse the owned session while it is live — or dormant: a suspended
        // owner is woken by the delivery itself (`prompt_channel_run`), so it
        // still routes through Prompt; falling into the catch-all would mint a
        // duplicate session and strand the suspended one on its branch slot.
        Some(owner)
            if matches!(
                owner.session_status.as_deref(),
                Some("running" | "suspended")
            ) && owner.session_protocol.as_deref() == Some("acp") =>
        {
            if owner.owner_run_id == run.id && owner.session_status.as_deref() == Some("running") {
                sqlx::query(
                    "UPDATE automation_runs SET status = 'running', session_id = ?, updated_at = ?
                     WHERE id = ?",
                )
                .bind(&owner.session_id)
                .bind(now_iso())
                .bind(&run.id)
                .execute(&mut *tx)
                .await?;
                run.session_id = owner.session_id;
                run.status = "running".to_string();
                ChannelAction::Ready(run)
            } else {
                sqlx::query(
                    "UPDATE automation_runs
                     SET status = 'delivering', session_id = ?, updated_at = ?
                     WHERE id = ?",
                )
                .bind(&owner.session_id)
                .bind(now_iso())
                .bind(&run.id)
                .execute(&mut *tx)
                .await?;
                run.session_id = owner.session_id;
                run.status = "delivering".to_string();
                ChannelAction::Prompt(run)
            }
        }
        Some(_) => {
            let session_id = weaver_core::branch::new_id();
            sqlx::query(
                "UPDATE automation_channels
                 SET owner_run_id = ?, session_id = ?, updated_at = ?
                 WHERE actor_subject = ? AND source = ? AND service_tag = ?
                   AND profile = ? AND channel = ?",
            )
            .bind(&run.id)
            .bind(&session_id)
            .bind(now_iso())
            .bind(&run.actor_subject)
            .bind(&run.source)
            .bind(&run.service_tag)
            .bind(&run.profile)
            .bind(&channel)
            .execute(&mut *tx)
            .await?;
            sqlx::query(
                "UPDATE automation_runs
                 SET status = 'creating', session_id = ?, outcome = NULL,
                     summary = '', updated_at = ?
                 WHERE id = ?",
            )
            .bind(&session_id)
            .bind(now_iso())
            .bind(&run.id)
            .execute(&mut *tx)
            .await?;
            run.session_id = session_id;
            run.status = "creating".to_string();
            run.outcome = None;
            run.summary.clear();
            ChannelAction::Launch(run)
        }
    };
    tx.commit().await?;
    Ok(action)
}

pub async fn get(db: &Db, id: &str) -> Result<Option<Run>> {
    Ok(
        sqlx::query_as::<_, Run>("SELECT * FROM automation_runs WHERE id = ?")
            .bind(id)
            .fetch_optional(db)
            .await?,
    )
}

pub async fn get_by_key(db: &Db, subject: &str, key: &str) -> Result<Option<Run>> {
    Ok(sqlx::query_as::<_, Run>(
        "SELECT * FROM automation_runs WHERE actor_subject = ? AND idempotency_key = ?",
    )
    .bind(subject)
    .bind(key)
    .fetch_optional(db)
    .await?)
}

pub async fn list_for(db: &Db, subject: Option<&str>) -> Result<Vec<Run>> {
    match subject {
        Some(subject) => Ok(sqlx::query_as::<_, Run>(
            "SELECT * FROM automation_runs WHERE actor_subject = ? ORDER BY created_at DESC",
        )
        .bind(subject)
        .fetch_all(db)
        .await?),
        None => Ok(sqlx::query_as::<_, Run>(
            "SELECT * FROM automation_runs ORDER BY created_at DESC",
        )
        .fetch_all(db)
        .await?),
    }
}

/// List the selected runs newest first. An omitted scope includes the entire history.
pub async fn list_views(
    db: &Db,
    scope: Option<RunListScope>,
    unmatched: bool,
) -> Result<Vec<RunView>> {
    // Keep the active predicate aligned with idx_automation_runs_active_created.
    const TERMINAL_STATUSES: &str = "('completed', 'cancelled')";
    let filter = match scope {
        Some(RunListScope::Active) => format!("WHERE status NOT IN {TERMINAL_STATUSES}"),
        Some(RunListScope::History) => format!("WHERE status IN {TERMINAL_STATUSES}"),
        None => String::new(),
    };
    let missing_session = if unmatched {
        let conjunction = if scope.is_some() { "AND" } else { "WHERE" };
        let visible_session = crate::session::VISIBLE_FLEET_SESSION;
        format!(
            "{conjunction} NOT EXISTS (
                SELECT 1 FROM sessions
                WHERE sessions.id = automation_runs.session_id AND {visible_session}
            )"
        )
    } else {
        String::new()
    };
    let query = format!(
        "SELECT id, actor_subject, source, service_tag, profile, idempotency_key,
                channel, session_id, status, outcome, summary, created_at, updated_at,
                CASE WHEN json_valid(request_json) THEN
                    CASE WHEN json_type(request_json, '$.watch_id') = 'text'
                         THEN json_extract(request_json, '$.watch_id') END
                END AS watch_id
         FROM automation_runs {filter} {missing_session} ORDER BY created_at DESC"
    );
    Ok(sqlx::query(&query)
        .try_map(|row: sqlx::sqlite::SqliteRow| {
            // The SQL projection extracts watch_id without loading request_json.
            Ok(RunView {
                // wl-allow: wl-duplicate-logic
                id: row.try_get("id")?,
                actor_subject: row.try_get("actor_subject")?,
                source: row.try_get("source")?,
                watch_id: row.try_get("watch_id")?,
                service_tag: row.try_get("service_tag")?,
                profile: row.try_get("profile")?,
                idempotency_key: row.try_get("idempotency_key")?,
                channel: row.try_get("channel")?,
                session_id: row.try_get("session_id")?,
                status: row.try_get("status")?,
                outcome: row.try_get("outcome")?,
                summary: row.try_get("summary")?,
                created_at: row.try_get("created_at")?,
                updated_at: row.try_get("updated_at")?,
            })
        })
        .fetch_all(db)
        .await?)
}

/// Mark a launch reservation live only while it still owns the launch.
///
/// Archive/remove first make a reservation terminal. A provisioning request
/// that finishes after that cancellation must not resurrect it as `running`;
/// the caller uses the `false` result to tear down its late-created session.
pub async fn launched(db: &Db, id: &str, session_id: &str) -> Result<bool> {
    Ok(sqlx::query(
        "UPDATE automation_runs SET status = 'running', updated_at = ?
         WHERE id = ? AND session_id = ?
           AND status IN ('creating', 'waiting', 'delivering')",
    )
    .bind(now_iso())
    .bind(id)
    .bind(session_id)
    .execute(db)
    .await?
    .rows_affected()
        == 1)
}

/// Claim a reservation abandoned while provisioning. A live request keeps its
/// one-minute lease (30 seconds for bounded scheduled agents); after that,
/// exactly one retry may resume with the same preallocated session id.
pub async fn claim_stale(db: &Db, id: &str) -> Result<bool> {
    Ok(sqlx::query(
        "UPDATE automation_runs SET updated_at = ?
         WHERE id = ? AND status = 'creating' AND updated_at <= CASE WHEN source = 'watch' THEN ? ELSE ? END",
    )
    .bind(now_iso())
    .bind(id)
    .bind((chrono::Utc::now() - chrono::Duration::seconds(30)).to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
    .bind(stale_provisioning_cutoff())
    .execute(db)
    .await?
    .rows_affected()
        == 1)
}

pub async fn claim_stale_delivery(db: &Db, id: &str) -> Result<bool> {
    Ok(sqlx::query(
        "UPDATE automation_runs SET status = 'waiting', updated_at = ?
         WHERE id = ? AND status = 'delivering' AND updated_at <= ?",
    )
    .bind(now_iso())
    .bind(id)
    .bind(stale_provisioning_cutoff())
    .execute(db)
    .await?
    .rows_affected()
        == 1)
}

pub async fn waiting(db: &Db, id: &str, summary: &str) -> Result<bool> {
    Ok(sqlx::query(
        "UPDATE automation_runs SET status = 'waiting', summary = ?, updated_at = ?
         WHERE id = ? AND status IN ('creating', 'delivering', 'waiting')",
    )
    .bind(summary)
    .bind(now_iso())
    .bind(id)
    .execute(db)
    .await?
    .rows_affected()
        == 1)
}

pub async fn failed(db: &Db, id: &str, summary: &str) -> Result<bool> {
    Ok(sqlx::query(
        "UPDATE automation_runs
         SET status = 'failed', outcome = 'failed', summary = ?, updated_at = ?
         WHERE id = ? AND status IN ('creating', 'waiting', 'delivering', 'running')",
    )
    .bind(summary)
    .bind(now_iso())
    .bind(id)
    .execute(db)
    .await?
    .rows_affected()
        == 1)
}

/// The timestamp at or before which an automation provisioning lease is stale.
pub fn stale_provisioning_cutoff() -> String {
    (chrono::Utc::now() - chrono::Duration::minutes(1))
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// Close the durable run when its session is deliberately removed. Keeping the
/// reservation preserves idempotency/audit history; changing its status keeps
/// it out of the active provisioning queue.
pub async fn cancel_for_session(db: &Db, session_id: &str) -> Result<()> {
    cancel_for_session_with_summary(db, session_id, "session removed by user").await?;
    Ok(())
}

/// Make every run that references a reserved session id terminal.
///
/// This is the launch-attempt equivalent of session archive: the idempotency
/// and audit row stays, but it no longer owns a runtime and cannot be promoted
/// back to `running` by a late provisioning response.
pub async fn cancel_for_session_with_summary(
    db: &Db,
    session_id: &str,
    summary: &str,
) -> Result<u64> {
    Ok(sqlx::query(
        "UPDATE automation_runs
         SET status = 'cancelled', outcome = 'cancelled',
             summary = ?, updated_at = ?
         WHERE session_id = ?
           AND status IN ('creating', 'waiting', 'delivering', 'running', 'failed')",
    )
    .bind(summary)
    .bind(now_iso())
    .bind(session_id)
    .execute(db)
    .await?
    .rows_affected())
}

/// Cancel selected failed or waiting reservations that still have no session.
pub async fn clear(db: &Db, ids: &[String]) -> Result<Vec<Run>> {
    let mut tx = weaver_core::db::begin_immediate(db).await?;
    let mut cleared = Vec::new();
    for id in ids {
        let run = sqlx::query_as::<_, Run>(
            "UPDATE automation_runs
             SET status = 'cancelled', outcome = 'cancelled',
                 summary = ?, updated_at = ?
             WHERE id = ? AND status IN ('failed', 'waiting')
               AND NOT EXISTS (
                   SELECT 1 FROM sessions WHERE sessions.id = automation_runs.session_id
               )
             RETURNING *",
        )
        .bind(ARCHIVED_LAUNCH_SUMMARY)
        .bind(now_iso())
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(run) = run {
            cleared.push(run);
        }
    }
    tx.commit().await?;
    Ok(cleared)
}

/// Every run record for one reserved session id, newest first.
pub async fn list_for_session(db: &Db, session_id: &str) -> Result<Vec<Run>> {
    Ok(sqlx::query_as::<_, Run>(
        "SELECT * FROM automation_runs WHERE session_id = ? ORDER BY created_at DESC",
    )
    .bind(session_id)
    .fetch_all(db)
    .await?)
}

/// Session ids whose unmatched automation reservations may still be
/// provisioning. The external-runtime reconciler preserves these names during
/// rolling restarts; terminal run history owns no supervisor.
pub async fn runtime_owner_ids(db: &Db) -> Result<HashSet<String>> {
    Ok(sqlx::query_scalar::<_, String>(
        "SELECT DISTINCT session_id
         FROM automation_runs
         WHERE status = 'creating'
           AND NOT EXISTS (
               SELECT 1 FROM sessions WHERE sessions.id = automation_runs.session_id
           )",
    )
    .fetch_all(db)
    .await?
    .into_iter()
    .collect())
}

/// Non-terminal sessions that materialized after their launch attempt lost
/// ownership.
///
/// The request path normally notices a cancelled promotion and removes the
/// late session immediately. This query closes the crash window between
/// session creation and that check: the periodic resource reconciler marks the
/// recorded session `error` and tears down its runtime, leaving a visible,
/// removable DB record rather than an unowned agent.
pub async fn invalidate_sessions_from_lost_launches(db: &Db) -> Result<Vec<String>> {
    Ok(sqlx::query_scalar::<_, String>(
        "UPDATE sessions
         SET status = 'error'
         WHERE automation_run_id IS NOT NULL
           AND status NOT IN ('done', 'error', 'archived')
           AND (
               NOT EXISTS (
                   SELECT 1 FROM automation_runs r
                   WHERE r.id = sessions.automation_run_id
               )
               OR EXISTS (
                   SELECT 1 FROM automation_runs r
                   WHERE r.id = sessions.automation_run_id
                     AND (
                         (r.status = 'failed' AND r.summary IN (?, ?))
                         OR (r.status = 'cancelled' AND r.summary IN (?, 'launch attempt removed by user'))
                     )
               )
           )
         RETURNING id",
    )
    .bind(PROVISIONING_TIMEOUT)
    .bind(PREVIOUS_PROVISIONING_TIMEOUT)
    .bind(ARCHIVED_LAUNCH_SUMMARY)
    .fetch_all(db)
    .await?)
}

/// Remove every launch-attempt record for a reserved session id.
///
/// Channel ownership rows refer to automation runs without `ON DELETE CASCADE`,
/// so release those first. This is deliberately separate from cancellation:
/// callers terminalize the run before external teardown, then remove history
/// only after teardown has been attempted.
pub async fn delete_for_session(db: &Db, session_id: &str) -> Result<u64> {
    let mut tx = weaver_core::db::begin_immediate(db).await?;
    sqlx::query(
        "DELETE FROM automation_channels
         WHERE session_id = ?
            OR owner_run_id IN (
                SELECT id FROM automation_runs WHERE session_id = ?
            )",
    )
    .bind(session_id)
    .bind(session_id)
    .execute(&mut *tx)
    .await?;
    let deleted = sqlx::query("DELETE FROM automation_runs WHERE session_id = ?")
        .bind(session_id)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    tx.commit().await?;
    Ok(deleted)
}

/// Expire unmatched provisioning leases and repair runs missing their session.
/// Leave fresh leases available to a live request or a server draining during
/// a rollout. Once a session exists, its own lifecycle governs recovery.
/// Scheduled watches settle on their occurrence deadline.
pub async fn reconcile_missing_sessions(db: &Db) -> Result<u64> {
    const CANDIDATES: &str = "source != 'watch' AND status IN ('running', 'creating')
         AND (status = 'running' OR updated_at <= ?)
         AND NOT EXISTS (
             SELECT 1 FROM sessions WHERE sessions.id = automation_runs.session_id
         )";
    let cutoff = stale_provisioning_cutoff();
    let eligible: bool = sqlx::query_scalar(&format!(
        "SELECT EXISTS (SELECT 1 FROM automation_runs WHERE {CANDIDATES})"
    ))
    .bind(&cutoff)
    .fetch_one(db)
    .await?;
    if !eligible {
        return Ok(0);
    }

    let mut tx = weaver_core::db::begin_immediate(db).await?;
    let updated = sqlx::query(&format!(
        "UPDATE automation_runs
         SET status = CASE WHEN status = 'creating' THEN 'failed' ELSE 'cancelled' END,
             outcome = CASE WHEN status = 'creating' THEN 'failed' ELSE 'cancelled' END,
             summary = CASE WHEN status = 'creating' THEN ? ELSE 'session provisioning was interrupted' END,
             updated_at = ?
         WHERE {CANDIDATES}"
    ))
    .bind(PROVISIONING_TIMEOUT)
    .bind(now_iso())
    .bind(cutoff)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    tx.commit().await?;
    Ok(updated)
}

/// Fence delayed scheduled provisioning before any ACP task can execute.
/// A cancelled occurrence may still have a relay handshake draining on an old
/// daemon; that runtime has no authority to begin an agent turn.
pub async fn require_watch_turn(db: &Db, session_id: &str, completed_turns: i64) -> Result<()> {
    let scheduled: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM automation_runs WHERE session_id = ? AND source = 'watch')",
    )
    .bind(session_id)
    .fetch_one(db)
    .await?;
    if !scheduled {
        return Ok(());
    }
    let valid: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM watch_occurrences o JOIN watches w ON w.id = o.watch_id JOIN automation_runs r ON r.id = o.run_id WHERE o.session_id = ? AND o.status IN ('dispatching','running') AND r.status IN ('creating','running') AND o.deadline_at > ? AND (o.status = 'running' OR (w.revision = o.revision AND ((w.enabled = 1 AND w.paused = 0) OR o.trigger_reason IN ('run','manual')))))")
        .bind(session_id).bind(now_iso()).fetch_one(db).await?;
    if !valid || completed_turns > 0 {
        anyhow::bail!("scheduled occurrence no longer owns an agent turn");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn reservation_is_idempotent_for_subject_and_key() {
        let db = crate::db::connect_in_memory().await.unwrap();
        let first = reserve(
            &db,
            NewRun {
                subject: "subject",
                source: "actions",
                service_tag: "weaver-actions",
                profile: "default",
                idempotency_key: "delivery",
                channel: None,
                request_json: "{}",
            },
        )
        .await
        .unwrap();
        let (first_id, first_session_id) = match first {
            Reservation::Created(run) => (run.id, run.session_id),
            Reservation::Existing(_) => panic!("first reservation must be new"),
        };
        let second = reserve(
            &db,
            NewRun {
                subject: "subject",
                source: "actions",
                service_tag: "weaver-actions",
                profile: "default",
                idempotency_key: "delivery",
                channel: None,
                request_json: "different",
            },
        )
        .await
        .unwrap();
        match second {
            Reservation::Existing(run) => {
                assert_eq!(run.id, first_id);
                assert_eq!(run.session_id, first_session_id);
            }
            Reservation::Created(_) => panic!("retry created a duplicate"),
        }
        assert_eq!(list_for(&db, None).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn run_views_split_history_and_extract_watch_id() {
        let db = crate::db::connect_in_memory().await.unwrap();
        for (key, payload) in [
            ("active", r#"{"watch_id":"daily","goal":"large request"}"#),
            ("historical", "legacy non-JSON request"),
        ] {
            reserve(
                &db,
                NewRun {
                    subject: "subject",
                    source: "actions",
                    service_tag: "test-actions",
                    profile: "default",
                    idempotency_key: key,
                    channel: None,
                    request_json: payload,
                },
            )
            .await
            .unwrap();
        }
        sqlx::query(
            "UPDATE automation_runs SET status = 'completed' WHERE idempotency_key = 'historical'",
        )
        .execute(&db)
        .await
        .unwrap();

        let active = list_views(&db, Some(RunListScope::Active), false)
            .await
            .unwrap();
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].watch_id.as_deref(), Some("daily"));
        let history = list_views(&db, Some(RunListScope::History), false)
            .await
            .unwrap();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].status, "completed");
        assert_eq!(history[0].watch_id, None);
        assert_eq!(list_views(&db, None, false).await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn only_a_stale_creating_run_can_be_reclaimed() {
        let db = crate::db::connect_in_memory().await.unwrap();
        let run = match reserve(
            &db,
            NewRun {
                subject: "subject",
                source: "actions",
                service_tag: "weaver-actions",
                profile: "default",
                idempotency_key: "key",
                channel: None,
                request_json: "{}",
            },
        )
        .await
        .unwrap()
        {
            Reservation::Created(run) => run,
            Reservation::Existing(_) => unreachable!(),
        };
        assert!(!claim_stale(&db, &run.id).await.unwrap());
        sqlx::query("UPDATE automation_runs SET updated_at = '2000-01-01T00:00:00.000Z'")
            .execute(&db)
            .await
            .unwrap();
        assert!(claim_stale(&db, &run.id).await.unwrap());
        assert!(!claim_stale(&db, &run.id).await.unwrap());
    }
    #[tokio::test]
    async fn a_provisioning_owner_blocks_only_its_own_channel() {
        let db = crate::db::connect_in_memory().await.unwrap();
        let request = NewRun {
            subject: "subject",
            source: "grafana",
            service_tag: "grafana",
            profile: "default",
            idempotency_key: "first",
            channel: Some("operator"),
            request_json: "{}",
        };
        let first = match reserve(&db, NewRun { ..request }).await.unwrap() {
            Reservation::Created(run) => run,
            Reservation::Existing(_) => unreachable!(),
        };
        assert!(matches!(
            route_channel(&db, &first.id).await.unwrap(),
            ChannelAction::Launch(_)
        ));

        let second = match reserve(
            &db,
            NewRun {
                idempotency_key: "second",
                ..request
            },
        )
        .await
        .unwrap()
        {
            Reservation::Created(run) => run,
            Reservation::Existing(_) => unreachable!(),
        };
        assert!(matches!(
            route_channel(&db, &second.id).await.unwrap(),
            ChannelAction::Busy(_)
        ));

        let Reservation::Created(other_channel) = reserve(
            &db,
            NewRun {
                idempotency_key: "other-channel",
                channel: Some("other"),
                ..request
            },
        )
        .await
        .unwrap() else {
            panic!("a different channel must get its own reservation");
        };
        assert!(matches!(
            route_channel(&db, &other_channel.id).await.unwrap(),
            ChannelAction::Launch(_)
        ));

        failed(&db, &first.id, "launch failed").await.unwrap();
        assert!(matches!(
            route_channel(&db, &second.id).await.unwrap(),
            ChannelAction::Launch(_)
        ));
    }

    #[tokio::test]
    async fn retrying_a_waiting_launch_clears_its_previous_failure() {
        let db = crate::db::connect_in_memory().await.unwrap();
        let run = match reserve(
            &db,
            NewRun {
                subject: "subject",
                source: "grafana",
                service_tag: "grafana",
                profile: "default",
                idempotency_key: "retry",
                channel: Some("operator"),
                request_json: "{}",
            },
        )
        .await
        .unwrap()
        {
            Reservation::Created(run) => run,
            Reservation::Existing(_) => unreachable!(),
        };
        assert!(matches!(
            route_channel(&db, &run.id).await.unwrap(),
            ChannelAction::Launch(_)
        ));
        assert!(waiting(&db, &run.id, "credential missing").await.unwrap());

        let ChannelAction::Launch(retry) = route_channel(&db, &run.id).await.unwrap() else {
            panic!("a waiting launch must be retried");
        };
        assert!(retry.summary.is_empty());
        assert_eq!(retry.outcome, None);
    }

    #[tokio::test]
    async fn a_suspended_channel_session_is_woken_not_replaced() {
        let db = crate::db::connect_in_memory().await.unwrap();
        let first = match reserve(
            &db,
            NewRun {
                subject: "subject",
                source: "grafana",
                service_tag: "grafana",
                profile: "default",
                idempotency_key: "suspend-owner",
                channel: Some("operator"),
                request_json: "{}",
            },
        )
        .await
        .unwrap()
        {
            Reservation::Created(run) => run,
            Reservation::Existing(_) => unreachable!(),
        };
        assert!(matches!(
            route_channel(&db, &first.id).await.unwrap(),
            ChannelAction::Launch(_)
        ));

        // The channel's session materialized as an ACP session and later went
        // dormant — a state the delivery itself can wake.
        let branch = weaver_core::branch::upsert(&db, "/r", "weaver/suspend-owner", "main")
            .await
            .unwrap();
        crate::session::insert(
            &db,
            &crate::session::NewSession {
                id: first.session_id.clone(),
                branch_id: branch.id,
                work_dir: "/w".to_string(),
                term_session: format!("weaver-{}", first.session_id),
                agent_kind: "claude".to_string(),
                model: String::new(),
                effort: String::new(),
                status: "suspended".to_string(),
                github_repo: None,
                parent_branch_id: None,
                managed_by: None,
                created_by: None,
                protocol: "acp".to_string(),
                origin: "automation".to_string(),
                class: "automation".to_string(),
                tracking_issue_id: None,
            },
        )
        .await
        .unwrap();

        assert!(launched(&db, &first.id, &first.session_id).await.unwrap());

        let second = match reserve(
            &db,
            NewRun {
                subject: "subject",
                source: "grafana",
                service_tag: "grafana",
                profile: "default",
                idempotency_key: "suspend-delivery",
                channel: Some("operator"),
                request_json: "{}",
            },
        )
        .await
        .unwrap()
        {
            Reservation::Created(run) => run,
            Reservation::Existing(_) => unreachable!(),
        };
        // A dormant owner routes through Prompt (whose delivery wakes it),
        // never through the catch-all that would mint a duplicate session and
        // strand the suspended one on its branch slot.
        let ChannelAction::Prompt(delivery) = route_channel(&db, &second.id).await.unwrap() else {
            panic!("a suspended channel session must be woken by the delivery, not replaced");
        };
        assert_eq!(
            delivery.session_id, first.session_id,
            "the suspended session is reused, not duplicated"
        );
    }

    #[tokio::test]
    async fn cancelled_channel_delivery_cannot_reclaim_its_channel() {
        let db = crate::db::connect_in_memory().await.unwrap();
        let run = match reserve(
            &db,
            NewRun {
                subject: "subject",
                source: "grafana",
                service_tag: "grafana",
                profile: "default",
                idempotency_key: "cancelled-channel",
                channel: Some("operator"),
                request_json: "{}",
            },
        )
        .await
        .unwrap()
        {
            Reservation::Created(run) => run,
            Reservation::Existing(_) => unreachable!(),
        };
        assert!(matches!(
            route_channel(&db, &run.id).await.unwrap(),
            ChannelAction::Launch(_)
        ));
        cancel_for_session_with_summary(&db, &run.session_id, "launch attempt archived by user")
            .await
            .unwrap();

        let ChannelAction::Ready(cancelled) = route_channel(&db, &run.id).await.unwrap() else {
            panic!("cancelled delivery must remain terminal");
        };
        assert_eq!(cancelled.status, "cancelled");
        assert_eq!(
            get(&db, &run.id).await.unwrap().unwrap().status,
            "cancelled"
        );
    }

    #[tokio::test]
    async fn startup_reconciles_reservations_without_sessions() {
        let db = crate::db::connect_in_memory().await.unwrap();
        let run = match reserve(
            &db,
            NewRun {
                subject: "subject",
                source: "ops",
                service_tag: "grafana",
                profile: "default",
                idempotency_key: "missing-session",
                channel: None,
                request_json: "{}",
            },
        )
        .await
        .unwrap()
        {
            Reservation::Created(run) => run,
            Reservation::Existing(_) => unreachable!(),
        };
        launched(&db, &run.id, &run.session_id).await.unwrap();

        assert_eq!(reconcile_missing_sessions(&db).await.unwrap(), 1);
        let repaired = get(&db, &run.id).await.unwrap().unwrap();
        assert_eq!(repaired.status, "cancelled");
        assert_eq!(repaired.outcome.as_deref(), Some("cancelled"));
        assert_eq!(repaired.summary, "session provisioning was interrupted");
    }

    #[tokio::test]
    async fn removing_a_session_cancels_its_durable_run() {
        let db = crate::db::connect_in_memory().await.unwrap();
        let run = match reserve(
            &db,
            NewRun {
                subject: "subject",
                source: "ops",
                service_tag: "grafana",
                profile: "default",
                idempotency_key: "removed-session",
                channel: None,
                request_json: "{}",
            },
        )
        .await
        .unwrap()
        {
            Reservation::Created(run) => run,
            Reservation::Existing(_) => unreachable!(),
        };
        launched(&db, &run.id, &run.session_id).await.unwrap();

        cancel_for_session(&db, &run.session_id).await.unwrap();
        let cancelled = get(&db, &run.id).await.unwrap().unwrap();
        assert_eq!(cancelled.status, "cancelled");
        assert_eq!(cancelled.outcome.as_deref(), Some("cancelled"));
        assert_eq!(cancelled.summary, "session removed by user");
    }

    #[tokio::test]
    async fn cancellation_wins_over_a_late_launch_promotion() {
        let db = crate::db::connect_in_memory().await.unwrap();
        let run = match reserve(
            &db,
            NewRun {
                subject: "subject",
                source: "ops",
                service_tag: "grafana",
                profile: "default",
                idempotency_key: "cancelled-race",
                channel: None,
                request_json: "{}",
            },
        )
        .await
        .unwrap()
        {
            Reservation::Created(run) => run,
            Reservation::Existing(_) => unreachable!(),
        };

        cancel_for_session_with_summary(&db, &run.session_id, "operator cancelled")
            .await
            .unwrap();
        assert!(
            !launched(&db, &run.id, &run.session_id).await.unwrap(),
            "a late create response must not resurrect a cancelled run"
        );
        let cancelled = get(&db, &run.id).await.unwrap().unwrap();
        assert_eq!(cancelled.status, "cancelled");
        assert_eq!(cancelled.summary, "operator cancelled");
        assert!(!runtime_owner_ids(&db)
            .await
            .unwrap()
            .contains(&run.session_id));
    }

    #[tokio::test]
    async fn reconciliation_preserves_fresh_creating_leases_but_fails_stale_ones() {
        let db = crate::db::connect_in_memory().await.unwrap();
        let run = match reserve(
            &db,
            NewRun {
                subject: "subject",
                source: "ops",
                service_tag: "grafana",
                profile: "default",
                idempotency_key: "creating-session",
                channel: None,
                request_json: "{}",
            },
        )
        .await
        .unwrap()
        {
            Reservation::Created(run) => run,
            Reservation::Existing(_) => unreachable!(),
        };

        assert_eq!(reconcile_missing_sessions(&db).await.unwrap(), 0);
        let expired_at = (chrono::Utc::now() - chrono::Duration::seconds(75))
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        sqlx::query("UPDATE automation_runs SET updated_at = ? WHERE id = ?")
            .bind(expired_at)
            .bind(&run.id)
            .execute(&db)
            .await
            .unwrap();
        assert_eq!(reconcile_missing_sessions(&db).await.unwrap(), 1);
        let expired = get(&db, &run.id).await.unwrap().unwrap();
        assert_eq!(expired.status, "failed");
        assert_eq!(expired.outcome.as_deref(), Some("failed"));
        assert_eq!(expired.summary, PROVISIONING_TIMEOUT);
        assert!(!launched(&db, &run.id, &run.session_id).await.unwrap());
    }
}
