//! Delivery worker for submitted reviews.
//!
//! Submission itself only commits durable state. This worker moves the
//! structured feedback across the conversation boundary. ACP delivery writes a
//! protected immutable inbox lane with a stable-key receipt in one transaction;
//! Submitted feedback is never editable, even though it shares the input inbox.
//! Terminal delivery is necessarily at-least-once at the external PTY edge.

use anyhow::{Context, Result};
use serde_json::json;
use std::time::Duration;

use crate::conversation_inbox::{
    claim_review, consume_conversation_inbox, release_conversation_inbox,
};
use crate::{backend, events, session, AppState};
use weaver_core::review;

const BATCH: i64 = 20;
const TRANSPORT_TIMEOUT: Duration = Duration::from_secs(10);

/// Cross the core-ledger/Loom-runtime seam in one transaction: append the
/// payload to Loom's durable ACP queue, record the stable delivery receipt,
/// and complete the core outbox item. Returns true only for the append owner.
async fn enqueue_review_once(
    state: &AppState,
    item: &review::Review,
    session_id: &str,
    payload: &str,
    lease_token: &str,
) -> Result<bool> {
    let mut tx = weaver_core::db::begin_immediate(&state.db).await?;
    let owns_lease: bool = sqlx::query_scalar(
        "SELECT EXISTS(
           SELECT 1 FROM review_delivery_outbox
           WHERE review_id = ? AND state = 'delivering' AND lease_token = ?
         )",
    )
    .bind(item.id)
    .bind(lease_token)
    .fetch_one(&mut *tx)
    .await?;
    if !owns_lease {
        return Err(anyhow::anyhow!(
            "review delivery lease is no longer current"
        ));
    }

    let inserted = sqlx::query(
        "INSERT INTO conversation_inbox
            (delivery_key, review_id, branch_id, preferred_session_id, payload)
         VALUES (?, ?, ?, ?, ?)
         ON CONFLICT(delivery_key) DO NOTHING",
    )
    .bind(&item.delivery_key)
    .bind(item.id)
    .bind(&item.branch_id)
    .bind(session_id)
    .bind(payload)
    .execute(&mut *tx)
    .await?
    .rows_affected()
        == 1;
    let completed = sqlx::query(
        "UPDATE review_delivery_outbox
         SET state = 'delivered', attempts = attempts + 1, last_error = NULL,
             lease_token = NULL
         WHERE review_id = ? AND state = 'delivering' AND lease_token = ?",
    )
    .bind(item.id)
    .bind(lease_token)
    .execute(&mut *tx)
    .await?;
    if completed.rows_affected() == 1 {
        sqlx::query(
            "UPDATE reviews SET delivery_state = 'delivered', delivery_error = NULL
             WHERE id = ? AND delivery_state = 'delivering'",
        )
        .bind(item.id)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(inserted)
}

async fn usable_session(state: &AppState, target: &session::Session) -> bool {
    if target.status != "running" {
        return false;
    }
    if let Some(transition) = target.lifecycle_transition.as_deref() {
        // A row under a stop transition reads `running`, but its runtime is
        // being torn down: pasting a review into it would mark the delivery
        // done and lose it. The outbox retries once the transition settles
        // (the wake the delivery scheduled has run by then).
        if session::TURN_FENCE_STOP_TRANSITIONS.contains(&transition) {
            return false;
        }
    }
    if target.protocol == "acp" {
        state.acp.is_live(&target.id)
    } else {
        tokio::time::timeout(
            TRANSPORT_TIMEOUT,
            backend::has_session(&target.term_session),
        )
        .await
        .unwrap_or(false)
    }
}

/// A submitted review is a wake signal: the shared `wake_or_drivable` seam
/// resolves the target — waking a dormant row, waiting out a seconds-long
/// revival or swap transition, and refusing a stop transition — before the
/// delivery proceeds against the live runtime. On refusal the wake is
/// scheduled detached and this attempt fails into the outbox's retry, by
/// which time the session is back.
async fn wake_if_suspended(state: &AppState, target: &session::Session) -> session::Session {
    match crate::lifecycle::wake_or_drivable(state, target).await {
        Ok(session) => session,
        Err(error) => {
            tracing::warn!(
                review_session = %target.id,
                %error,
                "review delivery: preparing the session failed; scheduling the wake, outbox will retry"
            );
            let state_for_wake = state.clone();
            let target_id = target.id.clone();
            tokio::spawn(async move {
                crate::lifecycle::wake_dormant_session(
                    &state_for_wake,
                    &target_id,
                    "review delivery",
                    false,
                )
                .await;
            });
            // The fresh row, not the pre-wake snapshot: `usable_session`'s
            // stop-transition guard must see a suspend that started while
            // we were resolving, or the review is pasted into the dying
            // runtime and acked-and-lost. The stale clone is the
            // disappeared-row fallback only.
            match session::get(&state.db, &target.id).await {
                Ok(Some(fresh)) => fresh,
                _ => target.clone(),
            }
        }
    }
}

async fn delivery_session(
    state: &AppState,
    review: &review::Review,
) -> Result<Option<session::Session>> {
    if let Some(target) = session::get(&state.db, &review.session_id).await? {
        let target = wake_if_suspended(state, &target).await;
        if usable_session(state, &target).await {
            return Ok(Some(target));
        }
    }
    let fallback = session::active_for_branch(&state.db, &review.branch_id).await?;
    match fallback {
        Some(target) => {
            let target = wake_if_suspended(state, &target).await;
            if usable_session(state, &target).await {
                Ok(Some(target))
            } else {
                Ok(None)
            }
        }
        _ => Ok(None),
    }
}

pub async fn deliver_review(state: &AppState, review_id: i64) -> Result<()> {
    let Some(review) = review::get(&state.db, review_id).await? else {
        return Ok(());
    };
    if review.status != "submitted"
        || !matches!(
            review.delivery_state.as_str(),
            "queued" | "retrying" | "delivering" | "failed"
        )
    {
        return Ok(());
    }
    let Some(target) = delivery_session(state, &review).await? else {
        // Honest offline state: keep the outbox queued until this branch has a
        // conversation again. An expired prior owner must not leave the public
        // state stuck at `delivering`.
        review::release_expired_delivery(&state.db, review.id).await?;
        return Ok(());
    };
    let Some(lease) = review::claim_delivery(&state.db, review.id).await? else {
        // Another delivery path owns the live lease or already completed it.
        return Ok(());
    };
    let payload = review::structured_message(&review);
    let result: Result<()> = async {
        if target.protocol == "acp" {
            let appended =
                enqueue_review_once(state, &review, &target.id, &payload, &lease.token).await?;
            if appended {
                if let Some(handle) = state.acp.get(&target.id) {
                    // Best-effort wake. The durable queue survives task races;
                    // the unacknowledged ACP process boundary may retry.
                    match tokio::time::timeout(TRANSPORT_TIMEOUT, handle.notify_pending()).await {
                        Ok(Ok(_)) => {}
                        Ok(Err(error)) => {
                            tracing::debug!(
                                session = %target.id,
                                review = review.id,
                                %error,
                                "review queued; ACP task will pick it up at the next boundary"
                            );
                        }
                        Err(_) => {
                            tracing::debug!(
                                session = %target.id,
                                review = review.id,
                                "review queued; ACP wake timed out and will be retried by the sweep"
                            );
                        }
                    }
                }
            }
            Ok(())
        } else if !tokio::time::timeout(
            TRANSPORT_TIMEOUT,
            backend::has_session(&target.term_session),
        )
        .await
        .unwrap_or(false)
        {
            // It disappeared after the pre-claim liveness check. This is a real
            // attempted transport, so let the fenced retry path record it.
            Err(anyhow::anyhow!(
                "target terminal disappeared during delivery"
            ))
        } else {
            tokio::time::timeout(TRANSPORT_TIMEOUT, async {
                backend::paste(&target.term_session, &payload)
                    .await
                    .context("pasting review feedback")?;
                backend::send_enter(&target.term_session)
                    .await
                    .context("submitting review feedback")
            })
            .await
            .map_err(|_| anyhow::anyhow!("review delivery transport timed out"))??;
            if !review::mark_delivered(&state.db, review.id, &lease.token).await? {
                return Err(anyhow::anyhow!(
                    "review delivery lease is no longer current"
                ));
            }
            Ok(())
        }
    }
    .await;

    match result {
        Ok(()) => {
            events::emit(
                &state.bus,
                &review.branch_id,
                "review_delivery",
                json!({
                    "review_id": review.id,
                    "delivery_state": "delivered",
                    "session_id": review.session_id,
                    "delivery_session_id": target.id,
                    "subject_key": review.subject_key,
                }),
            );
            Ok(())
        }
        Err(error) => {
            let Some(delivery_state) =
                review::mark_retry(&state.db, review.id, &lease.token, &error.to_string()).await?
            else {
                // The lease expired and a newer owner already decided the
                // state. The stale worker is fenced from regressing it.
                return Ok(());
            };
            events::emit(
                &state.bus,
                &review.branch_id,
                "review_delivery",
                json!({
                    "review_id": review.id,
                    "delivery_state": delivery_state,
                    "session_id": review.session_id,
                    "delivery_session_id": target.id,
                    "subject_key": review.subject_key,
                    "error": error.to_string(),
                }),
            );
            Err(error)
        }
    }
}

pub async fn drain(state: &AppState) -> Result<()> {
    drain_with_timeout(state, TRANSPORT_TIMEOUT).await
}

async fn drain_with_timeout(state: &AppState, transport_timeout: Duration) -> Result<()> {
    for item in review::ready_outbox(&state.db, BATCH).await? {
        if let Err(error) = deliver_review(state, item.review_id).await {
            tracing::warn!(
                review = item.review_id,
                attempts = item.attempts + 1,
                %error,
                "review delivery attempt failed"
            );
        }
    }
    let branches: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT branch_id FROM conversation_inbox
         WHERE review_id IS NOT NULL AND state IN ('queued', 'delivering')
         ORDER BY branch_id",
    )
    .fetch_all(&state.db)
    .await?;
    for branch_id in branches {
        if let Some(target) = session::active_for_branch(&state.db, &branch_id).await? {
            if !usable_session(state, &target).await {
                continue;
            }
            if target.protocol == "acp" {
                if let Some(handle) = state.acp.get(&target.id) {
                    // A wedged ACP task must not pin the single delivery sweep
                    // and starve every later branch.
                    let _ = tokio::time::timeout(transport_timeout, handle.notify_pending()).await;
                }
                continue;
            }
            let Some(item) =
                claim_review(&state.db, &branch_id, &target.id, None, |session, owner| {
                    state.acp.is_claim_owner_live(session, owner)
                })
                .await?
            else {
                continue;
            };
            let sent = tokio::time::timeout(transport_timeout, async {
                backend::paste(&target.term_session, &item.payload)
                    .await
                    .context("pasting protected inbox feedback")?;
                backend::send_enter(&target.term_session)
                    .await
                    .context("submitting protected inbox feedback")
            })
            .await
            .map_err(|_| anyhow::anyhow!("protected inbox transport timed out"))
            .and_then(|result| result);
            match sent {
                Ok(()) => {
                    if !consume_conversation_inbox(
                        &state.db,
                        &item.delivery_key,
                        &item.claim_token,
                        &target.id,
                    )
                    .await?
                    {
                        tracing::warn!(
                            delivery_key = %item.delivery_key,
                            session = %target.id,
                            "protected inbox transport completed after its inbox claim was lost"
                        );
                    }
                }
                Err(error) => {
                    let _ = release_conversation_inbox(
                        &state.db,
                        &item.delivery_key,
                        &item.claim_token,
                    )
                    .await;
                    tracing::warn!(
                        delivery_key = %item.delivery_key,
                        session = %target.id,
                        %error,
                        "protected inbox terminal rehome failed"
                    );
                }
            }
        }
    }
    Ok(())
}

pub async fn run(state: AppState) {
    loop {
        if let Err(error) = drain(&state).await {
            tracing::warn!(%error, "review delivery sweep failed");
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };

    #[tokio::test]
    async fn wedged_acp_wake_does_not_block_later_branches() {
        let db = crate::db::connect_in_memory().await.unwrap();
        let mut branches = vec![
            weaver_core::branch::upsert(&db, "/repo", "a-wedged", "main")
                .await
                .unwrap(),
            weaver_core::branch::upsert(&db, "/repo", "b-ready", "main")
                .await
                .unwrap(),
        ];
        branches.sort_by(|left, right| left.id.cmp(&right.id));
        for (index, branch) in branches.into_iter().enumerate() {
            let (session_id, key) = if index == 0 {
                ("acp-wedged", "review:wedged")
            } else {
                ("acp-ready", "review:ready")
            };
            let review_id = index as i64 + 1;
            sqlx::query(
                "INSERT INTO sessions
                    (id, branch_id, work_dir, term_session, status, protocol)
                 VALUES (?, ?, '/repo', ?, 'running', 'acp')",
            )
            .bind(session_id)
            .bind(&branch.id)
            .bind(session_id)
            .execute(&db)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO reviews
                    (id, repo_root, branch_id, session_id, subject_kind, subject_id,
                     subject_key, subject_label, subject_version, status, created_by,
                     delivery_state, delivery_key)
                 VALUES (?, '/repo', ?, ?, 'artifact', ?, 'design', 'design', '1',
                         'submitted', 'alice', 'delivered', ?)",
            )
            .bind(review_id)
            .bind(&branch.id)
            .bind(session_id)
            .bind(review_id.to_string())
            .bind(key)
            .execute(&db)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO conversation_inbox
                    (delivery_key, review_id, branch_id, preferred_session_id, payload)
                 VALUES (?, ?, ?, ?, 'immutable')",
            )
            .bind(key)
            .bind(review_id)
            .bind(&branch.id)
            .bind(session_id)
            .execute(&db)
            .await
            .unwrap();
        }
        let state = AppState {
            ctx: crate::Ctx {
                db: db.clone(),
                bus: crate::events::EventBus::new(),
                addr: "127.0.0.1:0".to_string(),
            },
            ide: Arc::new(crate::ide::IdeManager::new(crate::ide::ide_home())),
            trigger: crate::github_trigger::GithubTrigger::production(db),
            acp: crate::acp::AcpRegistry::new(),
            launch_gate: crate::launch_gate::RepoLaunchGate::default(),
            live_launches: Default::default(),
        };
        let wedged_wakes = Arc::new(AtomicUsize::new(0));
        let ready_wakes = Arc::new(AtomicUsize::new(0));
        state
            .acp
            .register_review_wake_probe("acp-wedged", false, Arc::clone(&wedged_wakes));
        state
            .acp
            .register_review_wake_probe("acp-ready", true, Arc::clone(&ready_wakes));

        drain_with_timeout(&state, Duration::from_millis(10))
            .await
            .unwrap();

        assert_eq!(wedged_wakes.load(Ordering::SeqCst), 1);
        assert_eq!(
            ready_wakes.load(Ordering::SeqCst),
            1,
            "the sweep must continue after the bounded wake times out"
        );
    }
}
