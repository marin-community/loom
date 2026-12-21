use std::collections::HashSet;
use std::convert::Infallible;
use std::path::{Component, PathBuf};
use std::pin::Pin;

use axum::{
    extract::{Path, Query, State},
    http::{header, StatusCode},
    response::{
        sse::{self, KeepAlive, Sse},
        IntoResponse, Response,
    },
    Extension, Json,
};
use serde_json::{json, Value};
use tokio_stream::wrappers::BroadcastStream;
use tokio_stream::{Stream, StreamExt};

use crate::auth::Principal;
use crate::db::Db;
use crate::events::Event;
use crate::session::{self as session_mod, Session, SessionArchiveFilter};
use crate::{agent, backend, db, events, git, github, repo};
use weaver_api::operations::sessions as ops;
use weaver_api::{
    AcpMetadataView, BranchView, ChatCursorView, HistoryPageView, ResolvedLaunchView,
    ResumptionCueView, SendReq, SessionArchiveResult, SessionChatView, SessionCreatorFilter,
    SessionFilesView, SessionIdeInfoView, SessionInterruptResult, SessionModeResult,
    SessionPreviewResult, SessionSearchAttention, SessionSearchStatus, SessionSendResult,
    SessionSummaryView, SessionSuspendResult, SessionUrlView, SessionView,
};
use weaver_core::branch as branch_mod;
use weaver_core::branch::{Branch, TitleProvenance, TitleUpdate};
use weaver_core::tags;
use weaver_core::watch::{self as watch_store};

use super::operations::{register, Bound, OperationContext};
use super::{
    author_or_manual, require_branch, require_session, session_summary_view, session_view,
};
use super::{ApiResult, AppError, AppState};
use crate::lifecycle::{
    adopt, adopt_acp, archive, delete_session_row, require_branch_slot_free, require_no_transition,
    require_resume_capacity, require_session_profile_lifetime, resume_agent, stamped_custom_agent,
};

// ---------------------------------------------------------------------------
// Session CRUD
// ---------------------------------------------------------------------------

fn attention_level<'a>(status: &'a str, tags: &[weaver_api::TagView]) -> &'a str {
    if status == "archived" {
        "ok"
    } else if tags.iter().any(|tag| tag.value == "blocked") {
        "blocked"
    } else if matches!(status, "error" | "orphaned")
        || tags.iter().any(|tag| tag.value == "attention")
    {
        "attention"
    } else {
        "ok"
    }
}

fn matches_attention(
    status: &str,
    tags: &[weaver_api::TagView],
    filter: SessionSearchAttention,
) -> bool {
    let level = attention_level(status, tags);
    match filter {
        SessionSearchAttention::Needs => level != "ok",
        SessionSearchAttention::Ok => level == "ok",
        SessionSearchAttention::Attention => level == "attention",
        SessionSearchAttention::Blocked => level == "blocked",
    }
}

fn append_search_field(haystack: &mut String, value: &str) {
    haystack.push(' ');
    haystack.push_str(value);
}

struct SessionSearchFacets<'a> {
    placement: Option<&'a weaver_api::SessionPlacementView>,
    title: &'a str,
    goal: &'a str,
    description: &'a str,
    repo_root: &'a str,
    branch: &'a str,
    name: &'a str,
    base_branch: &'a str,
    github_repo: Option<&'a str>,
    status: &'a str,
    profile: &'a str,
    origin: &'a str,
    class: &'a str,
    created_by: Option<&'a str>,
    parent_session_id: Option<&'a str>,
    parent_id: Option<&'a str>,
    github_issue: Option<&'a weaver_api::GithubIssueRef>,
    tracking_issue: Option<i64>,
    github: Option<&'a weaver_core::github::GithubStatus>,
    github_pr: Option<i64>,
    tags: &'a [weaver_api::TagView],
}

fn search_haystack(facets: SessionSearchFacets<'_>) -> String {
    let mut haystack = String::new();
    if let Some(placement) = facets.placement {
        append_search_field(
            &mut haystack,
            &format!("{} / {}", placement.group_name, facets.title.trim()),
        );
        append_search_field(&mut haystack, &placement.group_name);
    }
    for field in [
        facets.title,
        facets.goal,
        facets.description,
        facets.repo_root,
        facets.branch,
        facets.name,
        facets.base_branch,
        facets.github_repo.unwrap_or_default(),
        facets.status,
        facets.profile,
        facets.origin,
        facets.class,
        facets.created_by.unwrap_or_default(),
        facets.parent_session_id.unwrap_or_default(),
        facets.parent_id.unwrap_or_default(),
    ] {
        append_search_field(&mut haystack, field);
    }
    if let Some(issue) = facets.github_issue {
        append_search_field(&mut haystack, &format!("{}#{}", issue.repo, issue.number));
        append_search_field(&mut haystack, &format!("#{}", issue.number));
    }
    if let Some(issue) = facets.tracking_issue {
        append_search_field(&mut haystack, &format!("#{issue}"));
    }
    if let Some(pr) = facets.github {
        append_search_field(&mut haystack, &format!("#{}", pr.pr_number));
        for field in [
            pr.pr_url.as_str(),
            pr.pr_title.as_str(),
            pr.pr_state.as_str(),
            pr.review_decision.as_deref().unwrap_or_default(),
            pr.checks.as_deref().unwrap_or_default(),
        ] {
            append_search_field(&mut haystack, field);
        }
    } else if let Some(pr) = facets.github_pr {
        append_search_field(&mut haystack, &format!("#{pr}"));
    }
    for tag in facets.tags {
        for field in [
            tag.key.as_str(),
            tag.value.as_str(),
            tag.note.as_str(),
            tag.set_by.as_str(),
        ] {
            append_search_field(&mut haystack, field);
        }
    }
    haystack.to_lowercase()
}

fn view_search_haystack(view: &SessionView) -> String {
    search_haystack(SessionSearchFacets {
        placement: view.placement.as_ref(),
        title: &view.branch.title,
        goal: &view.branch.goal,
        description: &view.branch.description,
        repo_root: &view.branch.repo_root,
        branch: &view.branch.branch,
        name: &view.branch.name,
        base_branch: &view.branch.base_branch,
        github_repo: view.github_repo.as_deref(),
        status: &view.status,
        profile: &view.profile,
        origin: &view.origin,
        class: &view.class,
        created_by: view.created_by.as_deref(),
        parent_session_id: view.parent_session_id.as_deref(),
        parent_id: view.parent_id.as_deref(),
        github_issue: view.github_issue.as_ref(),
        tracking_issue: view.tracking_issue,
        github: view.branch.github.as_ref(),
        github_pr: view.branch.github_pr,
        tags: &view.branch.tags,
    })
}

fn summary_search_haystack(view: &SessionSummaryView, branch: &Branch) -> String {
    search_haystack(SessionSearchFacets {
        placement: view.placement.as_ref(),
        title: &view.branch.title,
        goal: &branch.goal,
        description: &view.branch.description,
        repo_root: &view.branch.repo_root,
        branch: &view.branch.branch,
        name: &view.branch.name,
        base_branch: &branch.base_branch,
        github_repo: view.github_repo.as_deref(),
        status: &view.status,
        profile: &view.profile,
        origin: &view.origin,
        class: &view.class,
        created_by: view.created_by.as_deref(),
        parent_session_id: view.parent_session_id.as_deref(),
        parent_id: view.parent_id.as_deref(),
        github_issue: view.github_issue.as_ref(),
        tracking_issue: view.tracking_issue,
        github: view.branch.github.as_ref(),
        github_pr: view.branch.github_pr,
        tags: &view.branch.tags,
    })
}

struct SessionCollectionFilter<'a> {
    archive: SessionArchiveFilter,
    automation: bool,
    search: Option<&'a str>,
    status: Option<SessionSearchStatus>,
    attention: Option<SessionSearchAttention>,
    creator: Option<SessionCreatorFilter>,
    viewer: &'a str,
}

fn archive_filter(include_archived: bool, archived_only: bool) -> SessionArchiveFilter {
    if archived_only {
        SessionArchiveFilter::Only
    } else if include_archived {
        SessionArchiveFilter::Include
    } else {
        SessionArchiveFilter::Exclude
    }
}

fn search_needle(filter: &SessionCollectionFilter<'_>) -> Option<String> {
    filter
        .search
        .map(str::trim)
        .filter(|search| !search.is_empty())
        .map(str::to_lowercase)
}

fn session_in_collection(
    session: &Session,
    warm: &HashSet<String>,
    filter: &SessionCollectionFilter<'_>,
    managed: bool,
) -> bool {
    let mine = session.created_by.as_deref() == Some(filter.viewer);
    let ops = session.class == "automation";
    let other_user = session
        .created_by
        .as_deref()
        .is_some_and(|creator| creator != filter.viewer);
    let creator_matches = filter.creator.is_none_or(|creator| match creator {
        SessionCreatorFilter::Mine => mine,
        SessionCreatorFilter::Ops => ops,
        SessionCreatorFilter::MineAndOps => mine || ops,
        SessionCreatorFilter::OtherUsers => other_user && !ops,
    });
    (managed || !warm.contains(&session.id))
        && (filter.automation || filter.creator.is_some() || session.class != "automation")
        && creator_matches
}

fn view_matches_filters(
    status: &str,
    tags: &[weaver_api::TagView],
    filter: &SessionCollectionFilter<'_>,
) -> bool {
    filter.status.is_none_or(|wanted| status == wanted.as_str())
        && filter
            .attention
            .is_none_or(|wanted| matches_attention(status, tags, wanted))
}

async fn collect_sessions(
    st: &AppState,
    managed: bool,
    filter: SessionCollectionFilter<'_>,
) -> ApiResult<Vec<SessionView>> {
    // The fleet listing shows work, not infrastructure: engine-managed (warm)
    // sessions are excluded here, so neither the dashboard nor a watch
    // round's survey (scripts read this route) ever sees a watcher's own
    // session — the no-recursion guarantee. The SQL query drops managed rows,
    // and the warm-session IDs cover sessions that have yet to be stamped.
    let warm: std::collections::HashSet<String> = watch_store::list(&st.db)
        .await?
        .into_iter()
        .filter_map(|o| o.warm_session_id)
        .collect();
    // A blank `q` is no filter; otherwise match case-insensitively.
    let needle = search_needle(&filter);
    let sessions = session_mod::list_for_collection(&st.db, managed, filter.archive).await?;
    let mut views: Vec<SessionView> = Vec::with_capacity(sessions.len());
    for s in sessions {
        if !session_in_collection(&s, &warm, &filter, managed) {
            continue;
        }
        if let Some(branch) = branch_mod::get(&st.db, &s.branch_id).await? {
            let view = session_view(&st.db, &s, &branch).await?;
            if !view_matches_filters(&view.status, &view.branch.tags, &filter) {
                continue;
            }
            if let Some(needle) = &needle {
                // `view` already carries every promised search facet:
                // qualified placement, title/goal, repo/branch, issue/PR, tags,
                // status, profile, and provenance. Searching its values keeps
                // the search in sync with what SessionView actually exposes.
                let hay = view_search_haystack(&view);
                if !hay.contains(needle) {
                    continue;
                }
            }
            views.push(view);
        }
    }
    Ok(views)
}

async fn collect_session_summaries(
    st: &AppState,
    filter: SessionCollectionFilter<'_>,
) -> ApiResult<Vec<SessionSummaryView>> {
    let warm: HashSet<String> = watch_store::list(&st.db)
        .await?
        .into_iter()
        .filter_map(|watch| watch.warm_session_id)
        .collect();
    let needle = search_needle(&filter);
    let sessions = session_mod::list_for_collection(&st.db, false, filter.archive).await?;
    let mut views = Vec::with_capacity(sessions.len());
    for session in sessions {
        if !session_in_collection(&session, &warm, &filter, false) {
            continue;
        }
        let Some(branch) = branch_mod::get(&st.db, &session.branch_id).await? else {
            continue;
        };
        let view = session_summary_view(&st.db, &session, &branch).await?;
        if !view_matches_filters(&view.status, &view.branch.tags, &filter) {
            continue;
        }
        if let Some(needle) = &needle {
            let haystack = summary_search_haystack(&view, &branch);
            if !haystack.contains(needle) {
                continue;
            }
        }
        views.push(view);
    }
    Ok(views)
}

/// Add a managed-repo reference to the registry if it isn't there yet — the same
/// slug → (remote, managed path) mapping `POST /api/repos` writes. Idempotent: a
/// repo already registered keeps the remote it was registered with.
async fn ensure_repo_registered(db: &Db, input: &str) -> ApiResult<()> {
    let slug = repo::parse_slug(input).map_err(AppError::bad_request)?;
    if repo::get_registered(db, &slug.slug()).await?.is_some() {
        return Ok(());
    }
    let path = slug.path(&repo::repos_dir());
    repo::register(
        db,
        &slug.slug(),
        &repo::remote_url_for(input, &slug),
        &path.to_string_lossy(),
    )
    .await?;
    Ok(())
}

fn map_handoff_error(error: crate::handoff::HandoffError) -> AppError {
    use crate::handoff::HandoffError::*;
    let (status, message, preview) = match error {
        BadRequest(message) => (StatusCode::BAD_REQUEST, message, None),
        Forbidden(message) => (StatusCode::FORBIDDEN, message, None),
        NotFound(message) => (StatusCode::NOT_FOUND, message, None),
        Conflict(message, preview) => (
            StatusCode::CONFLICT,
            message,
            preview.map(|preview| *preview),
        ),
        PreconditionRequired(message) => (StatusCode::PRECONDITION_REQUIRED, message, None),
        Internal(message) => (StatusCode::INTERNAL_SERVER_ERROR, message, None),
    };
    let mut mapped = AppError::new(status, message);
    if let Some(preview) = preview {
        mapped = mapped.with_fields(json!({ "preview": preview }));
    }
    mapped
}

/// `sessions.tags.replace` — atomically replace one author's complete tag set.
///
/// The watch-safe counterpart to `sessions.tags.set`: rows still authored by
/// `by` are replaced as one transaction, so a stale round cannot delete a key
/// another actor took over after its fleet snapshot. Exact-match `clear` entries
/// let a real status replace lifecycle marks such as `(idle, idle)` without
/// making a key-only stale delete.
async fn op_tags_replace(
    context: OperationContext,
    input: ops::tags::replace::Input,
) -> ApiResult<SessionView> {
    let st = &context.state;
    let req = input;
    let (session, branch) = require_session(&st.db, &req.session).await?;
    let by = author_or_manual(req.by.as_deref());
    let mut seen = HashSet::new();
    let mut desired = Vec::with_capacity(req.tags.len());
    for tag in req.tags {
        let tag_key = tag.key.trim();
        let value = tag.value.trim();
        if tag_key.is_empty() {
            return Err(AppError::bad_request("tag key must be non-empty"));
        }
        if !seen.insert(tag_key.to_string()) {
            return Err(AppError::bad_request(format!(
                "duplicate tag key '{tag_key}'"
            )));
        }
        if crate::github::is_reserved_tag(tag_key) {
            return Err(AppError::bad_request(format!(
                "'{tag_key}' is loom-internal bookkeeping — it can be cleared, not set by hand"
            )));
        }
        if tag_key == tags::GITHUB_KEY && crate::github::parse_wiring(value).is_none() {
            return Err(AppError::bad_request(format!(
                "invalid value '{value}' for '{tag_key}' — expected owner/name#number"
            )));
        }
        if !tags::is_valid_value(tag_key, value) {
            return Err(AppError::bad_request(if tags::is_loud(tag_key) {
                format!(
                    "invalid value '{value}' for '{tag_key}' — expected one of {} (omit the tag to return to calm)",
                    tags::ATTENTION_VALUES.join(", ")
                )
            } else {
                format!("invalid value '{value}' for '{tag_key}' — must be non-empty")
            }));
        }
        desired.push(tags::TagInput {
            key: tag_key.to_string(),
            value: value.to_string(),
            note: tag.note.trim().to_string(),
        });
    }
    let mut clear = Vec::with_capacity(req.clear.len());
    for tag in req.clear {
        let tag_key = tag.key.trim();
        let value = tag.value.trim();
        if tag_key.is_empty() || value.is_empty() {
            return Err(AppError::bad_request(
                "exact tag clears require non-empty key and value",
            ));
        }
        clear.push(tags::TagMatch {
            key: tag_key.to_string(),
            value: value.to_string(),
        });
    }

    let replaced = tags::replace_by(&st.db, &branch.id, &by, &desired, &clear).await?;
    for old in &replaced.before {
        if !replaced.after.iter().any(|new| new.key == old.key) {
            events::record_tag(&st.db, &st.bus, &branch.id, &old.key, "", "", &by)
                .await
                .ok();
        }
    }
    for new in &replaced.after {
        let unchanged = replaced.before.iter().any(|old| {
            old.key == new.key
                && old.value == new.value
                && old.note == new.note
                && old.set_by == new.set_by
        });
        if !unchanged {
            events::record_tag(
                &st.db,
                &st.bus,
                &branch.id,
                &new.key,
                &new.value,
                &new.note,
                &new.set_by,
            )
            .await
            .ok();
        }
    }
    let (session, branch) = require_session(&st.db, &session.id).await?;
    session_view(&st.db, &session, &branch).await
}

pub(super) enum RemovalReason {
    User,
    LostLaunchReservation,
}

/// Fully remove one durable session and all resources it owns.
///
/// Used by the operation handler and automation cancellation. External
/// teardown is intentionally idempotent: a missing terminal/worktree is
/// already removed, while failures are returned as warnings after the durable
/// ownership rows have been released.
pub(super) async fn remove(
    st: &AppState,
    session_id: &str,
    keep_branch: bool,
    reason: RemovalReason,
) -> Result<Vec<String>, AppError> {
    let _lifecycle = crate::runtime::LIFECYCLE_LOCK.lock().await;
    let Some((session, branch)) = session_mod::with_branch(&st.db, session_id).await? else {
        // A competing remove already achieved the requested end state.
        return Ok(Vec::new());
    };
    tracing::info!(session = %session.id, branch = %branch.id, keep_branch, "deleting session");
    let mut warnings: Vec<String> = Vec::new();

    // User removal fences unfinished provisioning. Late launch cleanup already
    // has a terminal reservation, which retains its recorded failure.
    if matches!(reason, RemovalReason::User) {
        crate::runs::cancel_for_session(&st.db, &session.id).await?;
    }
    if let Err(error) = backend::kill_session_and_wait(&session.term_session).await {
        warnings.push(format!("terminal remove: {error}"));
    }
    if session.protocol == "acp" {
        st.acp.stop(&session.id);
    }
    crate::shell::kill_debug_all(&session.id).await;
    st.ide.kill(&session.id);
    let repo_root = PathBuf::from(&branch.repo_root);
    let work_dir = PathBuf::from(&session.work_dir);
    tracing::debug!(session = %session.id, "killed terminal, debug shells, and ide sessions");
    if let Err(e) = git::worktree_remove(&repo_root, &work_dir).await {
        warnings.push(format!("worktree remove: {e}"));
        tokio::fs::remove_dir_all(&work_dir).await.ok();
    }
    if !keep_branch {
        tracing::debug!(session = %session.id, branch_name = %branch.branch, "deleting git branch");
        if let Err(e) = git::delete_branch(&repo_root, &branch.branch).await {
            warnings.push(format!("delete branch: {e}"));
        }
    }
    tokio::fs::remove_dir_all(db::run_dir(&session.id))
        .await
        .ok();
    crate::auth::revoke_session_tokens(&st.db, &session.id).await?;
    delete_session_row(st, &session.id).await?;
    // Release this branch's claimed issues back to the repo backlog before the
    // branch row goes away — issues are repo-owned and must outlive teardown.
    weaver_core::issue::unclaim_branch(&st.db, &branch.repo_root, &branch.branch)
        .await
        .ok();
    // Deleting a session takes its branch with it.
    branch_mod::delete(&st.db, &branch.id).await?;
    if warnings.is_empty() {
        tracing::info!(session = %session.id, branch = %branch.id, keep_branch, "session deleted");
    } else {
        tracing::warn!(branch = %branch.id, warnings = warnings.len(), "session removed with warnings");
    }
    Ok(warnings)
}

// ---------------------------------------------------------------------------
// Session actions
// ---------------------------------------------------------------------------

fn github_request_error(action: &str, error: anyhow::Error) -> AppError {
    tracing::warn!(%error, action, "GitHub request failed");
    AppError::new(
        StatusCode::BAD_GATEWAY,
        format!("Loom couldn't {action} on GitHub. Check Settings > Access or try again."),
    )
}

/// Recover an archived session: rebuild its worktree from the kept branch, then
/// resume the agent — the inverse of [`archive`]. Where archive tears the worktree
/// down but keeps the branch (and its commits), the session row, and the history,
/// recover checks that branch back out at the same worktree path and re-launches
/// the agent (resuming the prior Claude conversation with `--continue`, exactly as
/// [`adopt`] does). The session rejoins the active fleet.
async fn recover(st: &AppState, session: &Session, _branch: &Branch) -> Result<(), AppError> {
    // Recovery publishes an `adopting` marker, so it runs in a server-owned task
    // like adopt: dropping the request must not strand a marker this process
    // can no longer distinguish from live work.
    let st = st.clone();
    let session_id = session.id.clone();
    let (result_tx, result_rx) = tokio::sync::oneshot::channel();
    weaver_core::spawn_boxed(Box::pin(async move {
        let result = recover_locked(&st, &session_id).await;
        let _ = result_tx.send(result);
    }));
    result_rx.await.map_err(|_| {
        AppError::internal(
            format!(
                "Could not finish recovering session {}. Its branch and conversation are safe; retry in a moment.",
                session.id
            ),
            anyhow::anyhow!("recover task stopped before reporting its result"),
        )
    })?
}

async fn recover_locked(st: &AppState, session_id: &str) -> Result<(), AppError> {
    let _source_permit = st.launch_gate.acquire_session(session_id).await;
    let _lifecycle = crate::runtime::LIFECYCLE_LOCK.lock().await;
    let Some((current_session, current_branch)) =
        session_mod::with_branch(&st.db, session_id).await?
    else {
        return Err(AppError::not_found("session"));
    };
    let session = &current_session;
    let branch = &current_branch;
    tracing::info!(session = %session.id, branch = %branch.id, "recovering archived session");
    let refreshed = crate::lifecycle::release_abandoned_transition_locked(&st.db, session).await?;
    let session = &refreshed;
    require_no_transition(session)?;
    if session.status != "archived" {
        return Err(AppError::conflict(format!(
            "session is '{}', not archived",
            session.status
        )));
    }
    let _profile_permit = st.launch_gate.acquire_profile(&session.profile).await;
    let Some((current_session, current_branch)) =
        session_mod::with_branch(&st.db, &session.id).await?
    else {
        return Err(AppError::not_found("session"));
    };
    let session = &current_session;
    let branch = &current_branch;
    if session.status != "archived" {
        return Err(AppError::conflict(format!(
            "session is '{}', not archived",
            session.status
        )));
    }
    let profile = require_session_profile_lifetime(&st.db, session).await?;
    require_resume_capacity(&st.db, session, &profile).await?;
    let custom_agent = stamped_custom_agent(session)?;
    require_branch_slot_free(st, session, branch).await?;
    // Reserve the active branch slot in SQLite before touching the worktree or
    // supervisor. This is the atomic boundary a read-then-launch guard cannot
    // provide: a concurrent new session either owns the unique slot or this
    // recovery does, never both after external state has been created.
    // Recovery is operator activity: refresh the idle anchor so a long-parked
    // session brought back is not suspended as stale on the next monitor tick.
    // Before the claim, so a failed write aborts before the `adopting` marker
    // is published.
    session_mod::touch(&st.db, &session.id).await?;
    match session_mod::claim_recovery(&st.db, &session.id).await {
        Ok(true) => {}
        Ok(false) => {
            return Err(AppError::conflict(
                "session is no longer archived — another lifecycle action won",
            ));
        }
        Err(error) => {
            if let Some(other) = session_mod::active_for_branch(&st.db, &branch.id).await? {
                if other.id != session.id {
                    return Err(AppError::conflict(format!(
                        "branch '{}' already has an active session ({})",
                        branch.branch, other.id
                    )));
                }
            }
            return Err(error.into());
        }
    }
    let repo_root = PathBuf::from(&branch.repo_root);
    let work_dir = PathBuf::from(&session.work_dir);
    let mut rebuilt_worktree = false;

    let result: Result<(), AppError> = async {
        // Rebuild the worktree if archive removed it. Archive keeps the branch,
        // but a later manual `git branch -D` could have deleted it — refuse
        // clearly rather than let the checkout fail cryptically.
        if !work_dir.exists() {
            crate::lifecycle::transition_step(
                st,
                session,
                branch,
                "adopting",
                "Rebuilding worktree",
            )
            .await?;
            if !git::branch_exists(&repo_root, &branch.branch).await {
                return Err(AppError::bad_request(format!(
                    "branch '{}' no longer exists — cannot recover",
                    branch.branch
                )));
            }
            // Clear any stale worktree registration at this path first:
            // archive's forced remove deregisters, but a manual `rm -rf` of the
            // dir would leave git's admin entry behind and reject re-adding it.
            git::worktree_prune(&repo_root).await.ok();
            tokio::fs::create_dir_all(repo_root.join(".worktrees")).await?;
            git::ensure_excluded(&repo_root, ".worktrees/")
                .await
                .ok();
            tracing::info!(session = %session.id, branch = %branch.id, work_dir = %work_dir.display(), "rebuilding worktree for recovered session");
            // Mark this attempt as the owner before invoking git: a failed
            // `worktree add` may still have created the directory or registry
            // entry, both of which belong in this attempt's rollback.
            rebuilt_worktree = true;
            git::worktree_add_existing(&repo_root, &work_dir, &branch.branch)
                .await
                .map_err(|e| AppError::bad_request(e.to_string()))?;
        } else {
            tracing::debug!(session = %session.id, "worktree still present, skipping rebuild");
        }
        // The rebuilt (or pre-feature) worktree needs the agent's gitignored
        // slot; the seeding logs and skips on failure, so recovery proceeds.
        crate::scratch::ensure_agent_scratch(&work_dir).await;

        crate::lifecycle::transition_step(st, session, branch, "adopting", "Resuming agent")
            .await?;
        tracing::debug!(session = %session.id, branch = %branch.id, protocol = %session.protocol, "resuming recovered agent");
        if session.protocol == "acp" {
            Ok(adopt_acp(
                st,
                session,
                branch,
                "session recovered",
                custom_agent.as_ref(),
            )
            .await?)
        } else if backend::has_session(&session.term_session).await {
            // Repair an old partial archive without killing the agent that is
            // still doing useful work. New archives cannot create this state:
            // they wait for the supervisor to disappear before writing
            // `archived`.
            let status = agent::initial_status(&st.db, &session.agent_kind).await;
            session_mod::set_status(&st.db, &session.id, status).await?;
            events::record(
                &st.db,
                &st.bus,
                &branch.id,
                "status",
                json!({ "status": status, "reason": "session recovered" }),
            )
            .await
            .ok();
            Ok(())
        } else {
            Ok(resume_agent(
                st,
                session,
                branch,
                "session recovered",
                custom_agent.as_ref(),
            )
            .await?)
        }
    }
    .await;

    if let Err(error) = result {
        // Recovery is all-or-nothing. Tear down anything this attempt launched
        // before restoring `archived`; if teardown itself fails, keep the
        // non-terminal reservation rather than recreating the forbidden
        // archived+live-supervisor state.
        st.acp.stop(&session.id);
        if let Err(cleanup) = backend::kill_session_and_wait(&session.term_session).await {
            return Err(AppError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!(
                    "recovery failed: {}; cleanup also failed: {cleanup}",
                    error.message()
                ),
            ));
        }
        if rebuilt_worktree {
            if work_dir.exists() && git::worktree_remove(&repo_root, &work_dir).await.is_err() {
                tokio::fs::remove_dir_all(&work_dir).await.ok();
            }
            // Also clear a registry entry left by a partially successful
            // `worktree add` whose directory never became visible.
            git::worktree_prune(&repo_root).await.ok();
        }
        session_mod::complete_transition(&st.db, &session.id, "adopting", "archived").await?;
        return Err(error);
    }

    crate::lifecycle::transition_step(st, session, branch, "adopting", "Finalizing recovery")
        .await?;
    let completed_status = session_mod::get(&st.db, &session.id)
        .await?
        .ok_or_else(|| AppError::not_found("session"))?
        .status;
    if !session_mod::complete_transition(&st.db, &session.id, "adopting", &completed_status).await?
    {
        return Err(AppError::conflict(
            "recovery lost ownership of its lifecycle transition",
        ));
    }

    crate::channels::reopen_session_channel(&st.db, &session.id).await?;

    // Stamp the durable opt-out from immediate merge re-archive only after the
    // live side committed. A bookkeeping failure must not roll back a healthy
    // recovered agent.
    match tags::set(
        &st.db,
        &branch.id,
        tags::RECOVERED_KEY,
        tags::RECOVERED_VALUE,
        "session recovered",
        "loom",
    )
    .await
    {
        Ok(()) => {
            events::record_tag(
                &st.db,
                &st.bus,
                &branch.id,
                tags::RECOVERED_KEY,
                tags::RECOVERED_VALUE,
                "session recovered",
                "loom",
            )
            .await
            .ok();
        }
        Err(error) => {
            tracing::warn!(session = %session.id, %error, "could not stamp recovered tag");
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Raw worktree bytes — serves a single file's bytes (with a guessed content
// type) for Markdown inline images. The embedded editor ([`crate::ide`])
// handles file browsing and editing; this endpoint only reads, never writes.
// ---------------------------------------------------------------------------

/// Validate a worktree-relative path. Backslashes are refused rather than
/// normalized after validation, which could introduce a traversal segment.
fn rel_path(raw: &str) -> ApiResult<String> {
    if raw.is_empty() {
        return Err(AppError::bad_request("path is required"));
    }
    let p = std::path::Path::new(raw);
    if p.is_absolute() || raw.contains('\\') {
        return Err(AppError::bad_request(
            "path must be relative to the worktree",
        ));
    }
    if !p.components().all(|c| matches!(c, Component::Normal(_))) {
        return Err(AppError::bad_request(
            "path must not contain '.' or '..' segments",
        ));
    }
    Ok(raw.to_owned())
}

/// Upper bound on one served host image, so a path pointing at something huge
/// cannot be slurped into memory whole. Public for the integration tests.
pub const MAX_HOST_IMAGE_BYTES: u64 = 64 * 1024 * 1024;

/// Validate the spelling of a worktree path for [`image_session_bytes`]:
/// workdir-relative or absolute — agent prose contains both. Only the shape
/// is checked here; confinement, existence, size, and image-ness are checked
/// after reading.
fn image_path(raw: &str) -> ApiResult<String> {
    if raw.is_empty() {
        return Err(AppError::bad_request("path is required"));
    }
    if raw.contains('\\') || raw.contains('\0') {
        return Err(AppError::bad_request("path must not contain '\\' or NUL"));
    }
    Ok(raw.to_owned())
}

/// Sniff a raster image's content type from its magic bytes via `infer`.
/// The mime allow-list is the boundary: only inert rasters are ever served.
fn sniff_image(bytes: &[u8]) -> Option<&'static str> {
    let kind = infer::get(bytes)?;
    match kind.mime_type() {
        "image/png" | "image/jpeg" | "image/gif" | "image/webp" | "image/bmp" => {
            Some(kind.mime_type())
        }
        _ => None,
    }
}

async fn worktree_file(work_dir: &str, path: &str) -> ApiResult<PathBuf> {
    let relative = rel_path(path)?;
    let root = tokio::fs::canonicalize(work_dir).await?;
    let file = tokio::fs::canonicalize(root.join(relative))
        .await
        .map_err(|error| match error.kind() {
            std::io::ErrorKind::NotFound => AppError::not_found("file"),
            _ => error.into(),
        })?;
    if !file.starts_with(root) {
        return Err(AppError::bad_request("file is outside the worktree"));
    }
    if !tokio::fs::metadata(&file).await?.is_file() {
        return Err(AppError::bad_request("path is not a regular file"));
    }
    Ok(file)
}

/// Use the same MIME database for preview selection and raw responses.
fn content_type_for(path: &str) -> &'static str {
    mime_guess::from_path(path)
        .first_raw()
        .unwrap_or("application/octet-stream")
}

fn history_error(error: crate::history::PageError) -> AppError {
    match error {
        crate::history::PageError::BadRequest(message) => AppError::bad_request(message),
        crate::history::PageError::Internal(error) => error.into(),
    }
}

/// The `sessions.events.stream` operation — one session's event feed as it
/// happens. The durable half is `sessions.events.list`.
pub(super) async fn events_sse(
    State(st): State<AppState>,
    Extension(principal): Extension<Principal>,
    Query(input): Query<ops::events::stream::Input>,
) -> ApiResult<Sse<impl Stream<Item = Result<sse::Event, Infallible>>>> {
    let input =
        super::encodings::authorized::<ops::events::stream::Op>(&st, &principal, input).await?;
    let branch = require_branch(&st.db, &input.session).await?;
    let id = branch.id;
    let stream = BroadcastStream::new(st.bus.subscribe()).filter_map(move |result| {
        let event = result.ok()?;
        if event.branch_id != id {
            return None;
        }
        Some(Ok(sse::Event::default()
            .event(event.kind.clone())
            .json_data(&event)
            .unwrap_or_default()))
    });
    Ok(Sse::new(stream).keep_alive(KeepAlive::default()))
}

// ---------------------------------------------------------------------------
// Driving a session's terminal pane (send / interrupt / preview)
//
// One-shot HTTP primitives for an agent (or script) to drive a child session
// uniformly, distinct from the interactive terminal WebSocket: type a message,
// interrupt the current turn, or read back the pane.
// ---------------------------------------------------------------------------

/// Guard the pane-driving endpoints: the session must have a live terminal to type
/// into or capture. An orphaned/torn-down session returns 409 — and so does one
/// whose suspension is tearing that terminal down right now: a paste landing in
/// the dying supervisor would be silently lost.
async fn require_live_terminal(session: &Session) -> ApiResult<()> {
    if session.lifecycle_transition.as_deref() == Some("suspending") {
        return Err(AppError::conflict(format!(
            "session '{}' is suspending; wait for it to finish, then wake it to send",
            session.id
        )));
    }
    if backend::has_session(&session.term_session).await {
        Ok(())
    } else {
        Err(AppError::conflict(format!(
            "session '{}' has no live terminal to drive",
            session.id
        )))
    }
}

/// Type a message into a session's agent pane and, by default, submit it with
/// Enter to trigger an agent round. Every send is also a `nudge` events row
/// (the audit rule — every mutating action is an events row), attributed to
/// `by` (a watch name, or `manual` when absent).
pub(super) async fn send_session(
    State(st): State<AppState>,
    Path(key): Path<String>,
    Json(req): Json<SendReq>,
) -> ApiResult<Json<Value>> {
    let (session, branch) = require_sendable_session(&st, &key).await?;
    // A cross-session send must not sit behind an ordinary ACP turn indefinitely
    // or be discarded with an adapter's in-memory steer. Cancel and replace that
    // turn, while allowing a provider-owned compaction to finish before the
    // message starts, keeping the same audit either way.
    if session.protocol == "acp" {
        let handle = require_acp_task(&st, &session)?;
        let by = author_or_manual(req.by.as_deref());
        let ack = handle
            .stop_and_send(req.text.clone(), Some(by.clone()), Vec::new())
            .await
            .map_err(|e| AppError::conflict(e.to_string()))?;
        events::record(
            &st.db,
            &st.bus,
            &branch.id,
            "nudge",
            json!({ "by": by, "text": req.text }),
        )
        .await
        .ok();
        return Ok(Json(json!({
            "sent": true,
            "submitted": true,
            "queued": ack.queued,
            "turn": ack.turn,
        })));
    }
    require_live_terminal(&session).await?;
    backend::paste(&session.term_session, &req.text)
        .await
        .map_err(|e| AppError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    if req.submit {
        backend::send_enter(&session.term_session)
            .await
            .map_err(|e| AppError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    }
    let by = author_or_manual(req.by.as_deref());
    events::record(
        &st.db,
        &st.bus,
        &branch.id,
        "nudge",
        json!({ "by": by, "text": req.text }),
    )
    .await
    .ok();
    Ok(Json(json!({ "sent": true, "submitted": req.submit })))
}

// ---------------------------------------------------------------------------
// The ACP chat journal + drive routes (protocol='acp' sessions)
//
// The ACP session routes: the journaled transcript (`/chat`), its live delta
// stream (`/chat/stream`), and the drive routes a person or watch uses — a
// durable queueing send (`/prompt`), a permission answer
// (`/permissions/{request_id}`), and a mode change (`/mode`).
// ---------------------------------------------------------------------------

/// Guard: the route only applies to an ACP session; a terminal session 409s (it
/// has no chat journal — its transcript is the JSONL scrape at `/conversation`).
fn require_acp(session: &Session) -> ApiResult<()> {
    if session.protocol == "acp" {
        Ok(())
    } else {
        Err(AppError::conflict(format!(
            "session '{}' is a terminal session, not an ACP conversation",
            session.id
        )))
    }
}

/// The live ACP task handle for a session, or 409 while a provider handoff
/// pauses input or when no task is running. Adoption deliberately remains
/// driveable because setup-time permission requests must be answerable.
fn require_acp_task(st: &AppState, session: &Session) -> ApiResult<crate::acp::AcpHandle> {
    if session.lifecycle_transition.as_deref() == Some("handoff") {
        return Err(AppError::conflict(format!(
            "session '{}' is paused for handoff; wait for the transition to finish",
            session.id
        )));
    }
    // A suspension in flight is tearing the runtime down — a turn started now
    // would race the kill and read as an interrupted turn. The session can be
    // woken straight back afterwards.
    if session.lifecycle_transition.as_deref() == Some("suspending") {
        return Err(AppError::conflict(format!(
            "session '{}' is suspending; wait for it to finish, then wake it to send",
            session.id
        )));
    }
    st.acp.get(&session.id).ok_or_else(|| {
        if session_mod::is_suspended(&session.status) {
            // Name dormancy rather than the generic "no task": the runtime is
            // deliberately stopped, and the operator's move is Wake.
            AppError::conflict(format!(
                "session '{}' is suspended — `loom sessions wake {}` brings it back",
                session.id, session.id
            ))
        } else {
            AppError::conflict(format!(
                "session '{}' has no live ACP task to drive",
                session.id
            ))
        }
    })
}

/// Wake a suspended session before driving it; anything else passes through.
/// Every ingress a person or integration uses to reach a session — a sent
/// message, a queued channel note, a new prompt — goes through here first, so
/// dormancy costs nothing in reachability. The refreshed row is returned; the
/// ACP registry it repopulates is what `require_acp_task` then finds.
pub(super) async fn ensure_awake(st: &AppState, session: &Session) -> ApiResult<Session> {
    // Re-read rather than trust the caller's snapshot: an ingress that read
    // the row just before a suspend's CAS would otherwise pass through and
    // collide with the teardown instead of waking.
    let session = match crate::session::get(&st.db, &session.id).await? {
        Some(fresh) => fresh,
        None => session.clone(),
    };
    if !session_mod::is_suspended(&session.status) {
        if let Some(transition) = session.lifecycle_transition.as_deref() {
            if session_mod::TURN_FENCE_STOP_TRANSITIONS.contains(&transition) {
                // The runtime is being torn down under a stop transition:
                // not wakeable (its owner holds the row) and not drivable
                // (its supervisor is dying). Refuse with a retryable conflict
                // rather than letting an ingress attach to a runtime
                // disappearing underneath it.
                return Err(AppError::conflict(format!(
                    "the session is {transition} — try again in a few seconds"
                )));
            }
        }
        return Ok(session);
    }
    crate::lifecycle::wake(st, &session)
        .await
        .map_err(|error| {
            // A refusal names a state the caller can act on (another
            // transition owns the session, the profile lifetime moved); only
            // a genuine failure becomes the 500.
            if error.downcast_ref::<crate::lifecycle::Refusal>().is_some() {
                return AppError::from(error);
            }
            AppError::internal(
                format!(
                    "Could not wake suspended session {}. It stayed suspended; retry in a moment.",
                    session.id
                ),
                error,
            )
        })?;
    // The runtime is back; any queued terminal channel deliveries for this
    // session are picked up by the delivery sweep rather than here — the
    // drain re-enters this very send path, so inlining it would be a cycle.
    let (session, _) = require_session(&st.db, &session.id).await?;
    Ok(session)
}

/// The terminal lane's one rule: a terminal session takes a send only
/// when it is cleanly running. Anything else — dormant, or mid-lifecycle —
/// refuses with the remedy. Terminal sessions never queue and never
/// auto-wake; the manual Wake action is the only way back.
pub(super) fn require_drivable_terminal(session: &Session) -> ApiResult<()> {
    if session.status == "running" && session.lifecycle_transition.is_none() {
        return Ok(());
    }
    if let Some(transition) = session.lifecycle_transition.as_deref() {
        return Err(AppError::conflict(format!(
            "session '{}' is {transition} — retry once it settles",
            session.id
        )));
    }
    if session.status == "launching" {
        return Err(AppError::conflict(format!(
            "session '{}' is still launching — retry once it is running",
            session.id
        )));
    }
    Err(AppError::conflict(format!(
        "session '{}' is suspended — wake it first (`loom sessions wake {}` or the Wake action)",
        session.id, session.id
    )))
}

/// Resolve a session key to one that can take a direct send right now.
/// An ACP row is woken first — a direct send is one of its wake signals,
/// and its inbox lane makes the delivery durable. A terminal row must
/// already be cleanly running: the terminal lane has no queue and no
/// auto-wake, so anything else refuses with the wake remedy.
pub(super) async fn require_sendable_session(
    st: &AppState,
    key: &str,
) -> ApiResult<(Session, Branch)> {
    let (session, branch) = require_session(&st.db, key).await?;
    if session.protocol == "acp" {
        let session = ensure_awake(st, &session).await?;
        return Ok((session, branch));
    }
    require_drivable_terminal(&session)?;
    Ok((session, branch))
}

/// Permission posture captured when the persisted in-flight turn started. This
/// differs from `Session.current_mode` after a live config change: that selection
/// applies to the next prompt.
fn effective_turn_mode(session: &Session) -> Option<String> {
    session
        .acp_inflight
        .as_deref()
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
        .and_then(|v| v.get("mode").and_then(Value::as_str).map(str::to_string))
}

const CHAT_PAGE_SIZE: usize = 200;

/// The live SSE tail of the conversation, starting with a `snapshot` of the
/// task's uncommitted prose/tools, then `block` / `delta` / `tool` / `turn`
/// events (see [`crate::acp`]), plus `resync` when the bounded broadcast drops
/// frames. Subscribe before reading `sessions.chat` to avoid a gap. When no
/// task is running the stream stays open but silent (keep-alive).
pub(super) async fn chat_stream(
    State(st): State<AppState>,
    Extension(principal): Extension<Principal>,
    Query(input): Query<ops::chat::stream::Input>,
) -> ApiResult<impl IntoResponse> {
    let input =
        super::encodings::authorized::<ops::chat::stream::Op>(&st, &principal, input).await?;
    let (session, _) = require_session(&st.db, &input.session).await?;
    require_acp(&session)?;
    let boxed: Pin<Box<dyn Stream<Item = Result<sse::Event, Infallible>> + Send>> =
        match st.acp.get(&session.id) {
            Some(handle) => {
                let subscription = handle.subscribe_with_snapshot().await?;
                let events = tokio_stream::once(Ok(subscription.snapshot))
                    .chain(BroadcastStream::new(subscription.events));
                let stream = events.map(|result| {
                    let (event, data) = super::eventmux::chat_event_parts(result);
                    Ok(sse::Event::default()
                        .event(event)
                        .json_data(data)
                        .unwrap_or_default())
                });
                Box::pin(stream)
            }
            // No live task: hold the connection open (keep-alive) with no events.
            None => Box::pin(tokio_stream::pending()),
        };
    Ok(Sse::new(boxed).keep_alive(KeepAlive::default()))
}

async fn prompt_resources(work_dir: &str, files: &[String]) -> ApiResult<Vec<Value>> {
    use percent_encoding::{utf8_percent_encode, AsciiSet, CONTROLS};
    const FILE_URI_ENCODE: &AsciiSet = &CONTROLS
        .add(b' ')
        .add(b'"')
        .add(b'#')
        .add(b'%')
        .add(b'<')
        .add(b'>')
        .add(b'?')
        .add(b'`')
        .add(b'{')
        .add(b'}');

    let root = tokio::fs::canonicalize(work_dir).await?;
    let mut out = Vec::new();
    for requested in files {
        let relative = std::path::Path::new(requested);
        if relative.is_absolute()
            || relative
                .components()
                .any(|part| matches!(part, Component::ParentDir | Component::RootDir))
        {
            return Err(AppError::bad_request(format!(
                "invalid file reference '{requested}'"
            )));
        }
        let canonical = tokio::fs::canonicalize(root.join(relative))
            .await
            .map_err(|_| AppError::bad_request(format!("file '{requested}' does not exist")))?;
        if !canonical.starts_with(&root) || !canonical.is_file() {
            return Err(AppError::bad_request(format!(
                "file reference '{requested}' is outside the worktree"
            )));
        }
        let uri = format!(
            "file://{}",
            utf8_percent_encode(&canonical.to_string_lossy(), FILE_URI_ENCODE)
        );
        out.push(json!({
            "type": "resource_link",
            "name": requested,
            "uri": uri,
        }));
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Operation registry bindings
//
// The `sessions` bundle under `weaver_api::operations::sessions`.
// `sessions.summary.get` lives in the sibling `session_summary.rs` and is
// folded in below, and `sessions.github.access.list` is bound below to a
// handler in `github_access.rs`, beside the repository-access helpers it reads
// through. `sessions.context` also lives in a sibling file
// (`self_context.rs`), but the top-level registry (`web/operations.rs`)
// already wires `self_context::bound_operations()` in on its own and treats
// it as independent, so it is deliberately NOT re-added here; doing so would
// register `sessions.context` twice and panic the router on startup. Every
// other handler for the bundle lives here.
// ---------------------------------------------------------------------------

pub(super) fn bound_operations() -> Vec<Bound> {
    let mut bound = vec![
        register::<ops::list::Op, _, _>(op_list),
        register::<ops::summary::list::Op, _, _>(op_summary_list),
        register::<ops::summary::archived_counts::Op, _, _>(op_archived_counts),
        register::<ops::summary::archived_page::Op, _, _>(op_archived_page),
        register::<ops::get::Op, _, _>(op_get),
        register::<ops::launch::Op, _, _>(op_launch),
        register::<ops::launches::resolve::Op, _, _>(op_launches_resolve),
        register::<ops::send::Op, _, _>(op_send),
        register::<ops::interrupt::Op, _, _>(op_interrupt),
        register::<ops::preview::Op, _, _>(op_preview),
        register::<ops::events::list::Op, _, _>(op_events_list),
        register::<ops::events::create::Op, _, _>(op_events_create),
        register::<ops::history::list::Op, _, _>(op_history_list),
        register::<ops::history::search::Op, _, _>(op_history_search),
        register::<ops::status::get::Op, _, _>(op_status_get),
        register::<ops::status::set::Op, _, _>(op_status_set),
        register::<ops::tags::list::Op, _, _>(op_tags_list),
        register::<ops::tags::set::Op, _, _>(op_tags_set),
        register::<ops::tags::delete::Op, _, _>(op_tags_delete),
        register::<ops::tags::replace::Op, _, _>(op_tags_replace),
        register::<ops::adopt::Op, _, _>(op_adopt),
        register::<ops::archive::Op, _, _>(op_archive),
        register::<ops::recover::Op, _, _>(op_recover),
        register::<ops::suspend::Op, _, _>(op_suspend),
        register::<ops::wake::Op, _, _>(op_wake),
        register::<ops::handoff::Op, _, _>(op_handoff),
        register::<ops::chat::Op, _, _>(op_chat),
        register::<ops::conversation::Op, _, _>(op_conversation),
        register::<ops::files::Op, _, _>(op_files),
        register::<ops::file::Op, _, _>(op_file),
        register::<ops::mode::Op, _, _>(op_mode),
        register::<ops::url::Op, _, _>(op_url),
        register::<ops::ide_info::Op, _, _>(op_ide_info),
        register::<ops::shells::list::Op, _, _>(op_shells_list),
        register::<ops::shells::delete::Op, _, _>(op_shells_delete),
        register::<ops::update::Op, _, _>(op_update),
        register::<ops::delete::Op, _, _>(op_delete),
        register::<ops::config::set::Op, _, _>(op_config_set),
        register::<ops::conversation::block::Op, _, _>(op_conversation_block),
        register::<ops::github::refresh::Op, _, _>(op_github_refresh),
        register::<ops::github::set::Op, _, _>(op_github_set),
        register::<ops::github::clear::Op, _, _>(op_github_clear),
        register::<ops::github::labels::add::Op, _, _>(op_github_labels_add),
        register::<ops::github::access::list::Op, _, _>(
            super::github_access::list_github_access_operation,
        ),
        register::<ops::handoff::resolve::Op, _, _>(op_handoff_resolve),
        register::<ops::prompt::create::Op, _, _>(op_prompt_create),
        register::<ops::prompt::retract::Op, _, _>(op_prompt_retract),
        register::<ops::prompt::defer::Op, _, _>(op_prompt_defer),
        register::<ops::resumption_cue::get::Op, _, _>(op_resumption_cue_get),
        register::<ops::resumption_cue::ensure::Op, _, _>(op_resumption_cue_ensure),
        register::<ops::permissions::answer::Op, _, _>(op_permissions_answer),
        register::<ops::title::regenerate::Op, _, _>(op_title_regenerate),
        register::<ops::title::generation::set::Op, _, _>(op_title_generation_set),
    ];
    bound.extend(super::session_summary::bound_operations());
    bound.extend(super::changes::bound_operations());
    bound.extend(super::scratch::bound_operations());
    bound
}

/// `sessions.list` — the operation's `Input` is exactly `SearchSessionsOptions`'s
/// field set.
async fn op_list(
    context: OperationContext,
    input: ops::list::Input,
) -> ApiResult<Vec<SessionView>> {
    // `managed` is the operator inventory escape hatch, and the one filter on
    // this operation whose authority `actor`/`Scoped` cannot express: it is not
    // about which session the caller may reach but about whether a caller may
    // see a watcher's own infrastructure at all. A session credential that could
    // list warm sessions could recurse into one.
    if input.managed && !context.principal.is_human() {
        return Err(AppError::new(
            StatusCode::FORBIDDEN,
            "human grant required to list managed sessions",
        ));
    }
    collect_sessions(
        &context.state,
        input.managed,
        SessionCollectionFilter {
            archive: archive_filter(input.history, input.archived_only),
            automation: input.automation,
            search: Some(&input.q),
            status: input.status,
            attention: input.attention,
            creator: input.creator,
            viewer: &context.principal.username,
        },
    )
    .await
}

/// `sessions.summary.list` — the query's `q: Option<String>` is a plain
/// `String` operand here, and an empty one is passed as no needle at all —
/// where `search_needle` would have sent a blank `Some` anyway.
async fn op_summary_list(
    context: OperationContext,
    input: ops::summary::list::Input,
) -> ApiResult<Vec<SessionSummaryView>> {
    collect_session_summaries(
        &context.state,
        SessionCollectionFilter {
            archive: archive_filter(input.archived, input.archived_only),
            automation: input.automation,
            search: (!input.q.is_empty()).then_some(input.q.as_str()),
            status: input.status,
            attention: input.attention,
            creator: input.creator,
            viewer: &context.principal.username,
        },
    )
    .await
}

async fn op_archived_counts(
    context: OperationContext,
    _input: ops::summary::archived_counts::Input,
) -> ApiResult<weaver_api::ArchivedSessionCounts> {
    Ok(session_mod::archived_counts(&context.state.db, &context.principal.username).await?)
}

async fn op_archived_page(
    context: OperationContext,
    input: ops::summary::archived_page::Input,
) -> ApiResult<Vec<SessionSummaryView>> {
    let db = &context.state.db;
    let sessions = session_mod::archived_page(
        db,
        &context.principal.username,
        input.creator,
        input
            .order
            .unwrap_or(weaver_api::ArchivedSessionOrder::Created),
        input.offset,
        input.limit,
    )
    .await?;
    let mut views = Vec::with_capacity(sessions.len());
    for session in sessions {
        if let Some(branch) = branch_mod::get(db, &session.branch_id).await? {
            views.push(session_summary_view(db, &session, &branch).await?);
        }
    }
    Ok(views)
}

async fn op_get(context: OperationContext, input: ops::get::Input) -> ApiResult<SessionView> {
    let (session, branch) = require_session(&context.state.db, &input.session).await?;
    session_view(&context.state.db, &session, &branch).await
}

async fn op_launch(context: OperationContext, input: ops::launch::Input) -> ApiResult<SessionView> {
    let st = context.state;
    if let Some(repo_input) = input
        .repo
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        ensure_repo_registered(&st.db, repo_input).await?;
    }
    let delegated = input
        .parent_branch
        .as_deref()
        .map(str::trim)
        .is_some_and(|value| !value.is_empty());
    // `authorize()` has already refused an anonymous or automation grant for
    // this `actor = SessionSelf` operation, so `from_principal` cannot
    // actually return `None` here; fail closed rather than depend on that.
    let actor = crate::provision::Actor::from_principal(&context.principal, delegated).ok_or_else(
        || AppError::new(StatusCode::FORBIDDEN, "credential cannot launch a session"),
    )?;
    // An interactive launch returns as soon as the session exists in the
    // `launching` state; the clone/fetch, worktree build, and agent startup
    // run as a tracked server task, so the caller (and the New Session form)
    // is free immediately and provisioning failures surface on the session
    // row instead of a held-open request.
    let deferred = crate::provision::create_deferred(st.clone(), input, actor)
        .await
        .map_err(super::provision_error)?;
    let session = deferred.session().clone();
    let branch = deferred.branch().clone();
    let task_state = st.clone();
    let task_session_id = session.id.clone();
    let task_id = crate::tasks::registry().start(
        "session-launch",
        &format!("{} {} ({})", session.id, branch.branch, branch.repo_root),
    );
    st.live_launches.insert(&session.id).await;
    weaver_core::spawn_boxed(Box::pin(async move {
        // The guard closes the task record, settles the row, and drops the
        // liveness entry even when the provisioning future panics.
        let mut guard = LaunchTaskGuard {
            state: task_state,
            session_id: task_session_id,
            task_id,
            finished: false,
        };
        crate::provision::run_deferred(deferred).await;
        // The outcome is durable on the session row; this finish only feeds
        // the Debug page's task list.
        let (state, detail) = match crate::session::get(&guard.state.db, &guard.session_id).await {
            Ok(Some(row)) if row.status == "launching" => {
                ("error", "launch did not complete".to_string())
            }
            Ok(Some(row)) => ("done", format!("status {}", row.status)),
            Ok(None) => ("error", "session removed while launching".to_string()),
            Err(error) => ("error", format!("could not read session: {error}")),
        };
        crate::tasks::registry().finish(task_id, state, &detail);
        guard.finished = true;
    }));
    session_view(&st.db, &session, &branch).await
}

/// Close out a deferred launch's bookkeeping on any exit path. A provisioning
/// future that panics would otherwise strand the session row in `launching`
/// until the monitor's sweep and leave the task record `running` forever. The
/// settle is fenced — a task that completed, or an operator action that moved
/// the row, wins — and the liveness entry the monitor consults always goes.
struct LaunchTaskGuard {
    state: crate::AppState,
    session_id: String,
    task_id: u64,
    finished: bool,
}

impl Drop for LaunchTaskGuard {
    fn drop(&mut self) {
        let panicked = !self.finished;
        let state = self.state.clone();
        let session_id = std::mem::take(&mut self.session_id);
        if panicked {
            crate::tasks::registry().finish(
                self.task_id,
                "error",
                "provisioning task did not run to completion",
            );
        }
        // Drop cannot await: the tail work runs on a fresh task.
        weaver_core::spawn_boxed(Box::pin(async move {
            if panicked {
                // The settle needs the row's branch to stamp the blocked
                // handoff note atomically with the error flip; a row that
                // is already gone fences the settle on its own.
                if let Some(row) = session_mod::get(&state.db, &session_id)
                    .await
                    .ok()
                    .flatten()
                {
                    let note = "Launch did not complete — provisioning died mid-flight. Relaunch this session or remove it.";
                    if session_mod::settle_abandoned_launch(
                        &state.db,
                        &session_id,
                        &row.branch_id,
                        note,
                    )
                    .await
                    .unwrap_or(false)
                    {
                        // The row was still provisioning when the task died,
                        // so any runtime it started is unowned: mirror the
                        // abandon path's teardown (relay stop, supervisor
                        // kill) and the token revocation.
                        if row.protocol == "acp" {
                            state.acp.stop(&session_id);
                        }
                        if let Err(error) = backend::kill_session_and_wait(&row.term_session).await
                        {
                            tracing::warn!(session = %session_id, %error, "could not stop the runtime left by a panicked launch");
                        }
                        crate::auth::revoke_session_tokens(&state.db, &session_id)
                            .await
                            .ok();
                        tracing::warn!(session = %session_id, "provisioning task died mid-launch; settled as error");
                    }
                }
            }
            state.live_launches.remove(&session_id).await;
        }));
    }
}

/// Session credentials enqueue attributed updates; human sends remain immediate.
async fn op_send(
    context: OperationContext,
    mut input: ops::send::Input,
) -> ApiResult<SessionSendResult> {
    let st = &context.state;
    // Validate before waking: a rejected update must not pay a dormant
    // session's respawn. These are the session-grant-only rules below, hoisted.
    if let crate::auth::Grant::Session { .. } = &context.principal.grant {
        if input
            .idempotency_key
            .as_ref()
            .is_some_and(|key| key.trim().is_empty() || key.len() > 255)
        {
            return Err(AppError::bad_request(
                "idempotency_key must contain 1 to 255 bytes",
            ));
        }
        if input.text.trim().is_empty() {
            return Err(AppError::bad_request("message must not be empty"));
        }
    }
    let (session, branch) = require_sendable_session(st, &input.session).await?;
    let submit = input.submit.unwrap_or(true);
    if let crate::auth::Grant::Session {
        session_id: source, ..
    } = &context.principal.grant
    {
        if session.status == "archived" {
            return Err(AppError::conflict("session is archived"));
        }
        if session.protocol == "acp" {
            let key = crate::conversation_inbox::enqueue_session_update(
                &st.db,
                &session.id,
                source,
                &input.text,
                input.idempotency_key.as_deref(),
            )
            .await
            .map_err(|error| AppError::conflict(error.to_string()))?;
            if let Some(handle) = st.acp.get(&session.id) {
                if let Err(error) = handle.notify_queue().await {
                    tracing::debug!(session = %session.id, %error, "session update queued; wake deferred");
                }
            }
            let queued: bool = sqlx::query_scalar(
                "SELECT state = 'queued' FROM conversation_inbox WHERE delivery_key = ?",
            )
            .bind(&key)
            .fetch_one(&st.db)
            .await?;
            let turn: Option<i64> = sqlx::query_scalar(
                "SELECT turn FROM chat_blocks WHERE session_id = ? AND kind = 'user_message' AND ref_id = ?
                 ORDER BY turn DESC LIMIT 1",
            )
            .bind(&session.id)
            .bind(&key)
            .fetch_optional(&st.db)
            .await?;
            return Ok(SessionSendResult {
                sent: true,
                submitted: true,
                queued: Some(queued),
                turn,
            });
        }
        input.text = crate::conversation_inbox::session_update_text(source, &input.text);
        input.by = Some(format!("session:{source}"));
    }
    if session.protocol == "acp" {
        let handle = require_acp_task(st, &session)?;
        let by = author_or_manual(input.by.as_deref());
        let ack = handle
            .stop_and_send(input.text.clone(), Some(by.clone()), Vec::new())
            .await
            .map_err(|e| AppError::conflict(e.to_string()))?;
        events::record(
            &st.db,
            &st.bus,
            &branch.id,
            "nudge",
            json!({ "by": by, "text": input.text }),
        )
        .await
        .ok();
        return Ok(SessionSendResult {
            sent: true,
            submitted: true,
            queued: Some(ack.queued),
            turn: ack.turn,
        });
    }
    require_live_terminal(&session).await?;
    backend::paste(&session.term_session, &input.text)
        .await
        .map_err(|e| AppError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    if submit {
        backend::send_enter(&session.term_session)
            .await
            .map_err(|e| AppError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    }
    let by = author_or_manual(input.by.as_deref());
    events::record(
        &st.db,
        &st.bus,
        &branch.id,
        "nudge",
        json!({ "by": by, "text": input.text }),
    )
    .await
    .ok();
    Ok(SessionSendResult {
        sent: true,
        submitted: submit,
        queued: None,
        turn: None,
    })
}

async fn op_interrupt(
    context: OperationContext,
    input: ops::interrupt::Input,
) -> ApiResult<SessionInterruptResult> {
    let st = &context.state;
    let (session, _) = require_session(&st.db, &input.session).await?;
    if session.protocol == "acp" {
        let handle = require_acp_task(st, &session)?;
        handle
            .cancel()
            .await
            .map_err(|e| AppError::conflict(e.to_string()))?;
        return Ok(SessionInterruptResult { interrupted: true });
    }
    require_live_terminal(&session).await?;
    backend::send_key(&session.term_session, "Escape")
        .await
        .map_err(|e| AppError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(SessionInterruptResult { interrupted: true })
}

async fn op_preview(
    context: OperationContext,
    input: ops::preview::Input,
) -> ApiResult<SessionPreviewResult> {
    let st = &context.state;
    let (session, _) = require_session(&st.db, &input.session).await?;
    let lines = usize::try_from(input.lines).unwrap_or(0);
    if session.protocol == "acp" {
        let n = if lines == 0 { 40 } else { lines };
        let (blocks, _) = crate::chat::list_page(&st.db, &session.id, None, n).await?;
        let screen = crate::chat::preview_text(&blocks, n);
        return Ok(SessionPreviewResult { screen });
    }
    require_live_terminal(&session).await?;
    let screen = backend::capture(&session.term_session, lines)
        .await
        .map_err(|e| AppError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(SessionPreviewResult { screen })
}

async fn op_events_list(
    context: OperationContext,
    input: ops::events::list::Input,
) -> ApiResult<Vec<Event>> {
    let st = &context.state;
    let (_, branch) = require_session(&st.db, &input.session).await?;
    Ok(events::history(&st.db, &branch.id, 200).await?)
}

/// `sessions.events.create` — the session-scoped counterpart of
/// [`events_create_operation`](super::branches) (branches.rs, not ported
/// here): same escape-hatch semantics, resolved from a session id instead of
/// a branch key.
async fn op_events_create(
    context: OperationContext,
    input: ops::events::create::Input,
) -> ApiResult<Event> {
    let st = &context.state;
    let (_, branch) = require_session(&st.db, &input.session).await?;
    let kind = input.kind.trim();
    if kind.is_empty() {
        return Err(AppError::bad_request("event kind is required"));
    }
    let event = events::record(&st.db, &st.bus, &branch.id, kind, input.data).await?;
    tracing::info!(branch = %branch.id, kind = %kind, "session event created");
    Ok(event)
}

async fn op_history_list(
    context: OperationContext,
    input: ops::history::list::Input,
) -> ApiResult<HistoryPageView> {
    let st = &context.state;
    let (session, branch) = require_session(&st.db, &input.session).await?;
    crate::history::page(
        &st.db,
        &session,
        &branch,
        crate::history::PageOptions {
            offset: input.offset.unwrap_or_default(),
            role: input.role,
            limit: input.limit.and_then(|n| usize::try_from(n).ok()),
            kinds: input.kinds,
            query: None,
        },
    )
    .await
    .map_err(history_error)
}

async fn op_history_search(
    context: OperationContext,
    input: ops::history::search::Input,
) -> ApiResult<HistoryPageView> {
    let st = &context.state;
    let (session, branch) = require_session(&st.db, &input.session).await?;
    crate::history::page(
        &st.db,
        &session,
        &branch,
        crate::history::PageOptions {
            offset: input.offset.unwrap_or_default(),
            role: input.role,
            limit: input.limit.and_then(|n| usize::try_from(n).ok()),
            kinds: input.kinds,
            query: Some(input.q),
        },
    )
    .await
    .map_err(history_error)
}

/// A private, local twin of `branches.rs`'s `CALM_STATUS` — that one isn't
/// visible here, and status is small enough not to be worth sharing.
const CALM_STATUS: &str = "ok";

/// `sessions.status.get` — the session-scoped read `branches.rs`'s
/// `get_branch` already serves for a branch key; the attention level and
/// status message both live on `BranchView` (`tags` and `description`).
async fn op_status_get(
    context: OperationContext,
    input: ops::status::get::Input,
) -> ApiResult<BranchView> {
    let (_, branch) = require_session(&context.state.db, &input.session).await?;
    super::branch_view(&context.state.db, &branch).await
}

/// `sessions.status.set` — the same write `branches.status.set` performs,
/// resolved from a session id instead of a branch key.
async fn op_status_set(
    context: OperationContext,
    input: ops::status::set::Input,
) -> ApiResult<BranchView> {
    let st = &context.state;
    let (_, branch) = require_session(&st.db, &input.session).await?;
    let level = input.level.trim().to_ascii_lowercase();
    if level != CALM_STATUS && !tags::is_valid_value(tags::ATTENTION_KEY, &level) {
        return Err(AppError::bad_request(format!(
            "unknown status '{level}' — expected one of {CALM_STATUS}, {}",
            tags::ATTENTION_VALUES.join(", ")
        )));
    }
    let message = input
        .message
        .as_deref()
        .map(str::trim)
        .filter(|m| !m.is_empty());
    if let Some(message) = message {
        branch_mod::set_description(&st.db, &branch.id, message).await?;
    }
    let value = if level == CALM_STATUS {
        tags::clear(&st.db, &branch.id, tags::ATTENTION_KEY).await?;
        String::new()
    } else {
        tags::set(&st.db, &branch.id, tags::ATTENTION_KEY, &level, "", "agent").await?;
        level.clone()
    };
    events::record(
        &st.db,
        &st.bus,
        &branch.id,
        "tag",
        json!({
            "key": tags::ATTENTION_KEY,
            "value": value,
            "note": message.unwrap_or_default(),
            "by": "agent",
        }),
    )
    .await?;
    if let Some(channel_id) =
        crate::channels::session_channel_for_branch(&st.db, &branch.id).await?
    {
        let urgency = crate::channels::Urgency::from_status_level(&level);
        let author =
            crate::channels::Subject::new(crate::channels::SubjectKind::Session, &channel_id);
        crate::channels::append(
            &st.db,
            &channel_id,
            crate::channels::NewMessage {
                kind: crate::channels::MessageKind::Status,
                urgency,
                author: &author,
                body: message.unwrap_or(&level),
                payload: &json!({ "level": level }),
                reply_to: None,
                idempotency_key: None,
            },
        )
        .await?;
    }
    crate::slack::spawn_status_mirrors(st.clone(), branch.id.clone());
    let branch = branch_mod::get(&st.db, &branch.id)
        .await?
        .ok_or_else(|| AppError::not_found("branch"))?;
    super::branch_view(&st.db, &branch).await
}

/// `sessions.tags.list` — session tags live on the branch row, so the view is
/// `BranchView` (its `tags` field), not a bespoke tag list type.
async fn op_tags_list(
    context: OperationContext,
    input: ops::tags::list::Input,
) -> ApiResult<BranchView> {
    let (_, branch) = require_session(&context.state.db, &input.session).await?;
    super::branch_view(&context.state.db, &branch).await
}

async fn op_tags_set(
    context: OperationContext,
    input: ops::tags::set::Input,
) -> ApiResult<BranchView> {
    let st = &context.state;
    let (_, branch) = require_session(&st.db, &input.session).await?;
    let tag_key = input.key.as_str();
    let value = input.value.trim();
    if crate::github::is_reserved_tag(tag_key) {
        return Err(AppError::bad_request(format!(
            "'{tag_key}' is loom-internal bookkeeping — it can be cleared, not set by hand"
        )));
    }
    if tag_key == tags::GITHUB_KEY && crate::github::parse_wiring(value).is_none() {
        return Err(AppError::bad_request(format!(
            "invalid value '{value}' for '{tag_key}' — expected owner/name#number"
        )));
    }
    if !tags::is_valid_value(tag_key, value) {
        return Err(AppError::bad_request(if tags::is_loud(tag_key) {
            format!(
                "invalid value '{value}' for '{tag_key}' — expected one of {} (clear the tag to return to calm)",
                tags::ATTENTION_VALUES.join(", ")
            )
        } else {
            format!("invalid value '{value}' for '{tag_key}' — must be non-empty")
        }));
    }
    let by = author_or_manual(input.by.as_deref());
    let note = input.note.trim();
    tags::set(&st.db, &branch.id, tag_key, value, note, &by).await?;
    events::record_tag(&st.db, &st.bus, &branch.id, tag_key, value, note, &by)
        .await
        .ok();
    let branch = branch_mod::get(&st.db, &branch.id)
        .await?
        .ok_or_else(|| AppError::not_found("branch"))?;
    super::branch_view(&st.db, &branch).await
}

async fn op_tags_delete(
    context: OperationContext,
    input: ops::tags::delete::Input,
) -> ApiResult<BranchView> {
    let st = &context.state;
    let (_, branch) = require_session(&st.db, &input.session).await?;
    let by = author_or_manual(input.by.as_deref());
    tags::clear(&st.db, &branch.id, &input.key).await?;
    events::record_tag(&st.db, &st.bus, &branch.id, &input.key, "", "", &by)
        .await
        .ok();
    let branch = branch_mod::get(&st.db, &branch.id)
        .await?
        .ok_or_else(|| AppError::not_found("branch"))?;
    super::branch_view(&st.db, &branch).await
}

async fn op_launches_resolve(
    context: OperationContext,
    input: ops::launches::resolve::Input,
) -> ApiResult<ResolvedLaunchView> {
    let st = &context.state;
    let profile_name = match input.selection.profile.trim() {
        "" => crate::profile::DEFAULT_PROFILE,
        name => name,
    };
    // The profile permit keeps the capacity read serialized with admissions,
    // but a read-only preview must not queue on the resolver permit: a
    // deferred launch holds that one for its whole provisioning — clone,
    // handshake, worktree, and agent startup — and a preview blocked behind
    // it leaves the launch form blank until the other session's agent is
    // live. The launch op recomputes the revision under the permit anyway,
    // so a preview that races a registry edit only surfaces as the normal
    // 409 drift retry.
    let _profile_permit = st.launch_gate.acquire_profile(profile_name).await;
    Ok(super::launches::resolve_launch(
        st,
        &input.selection,
        &crate::launch::ResolveOptions::default(),
    )
    .await?
    .view)
}

async fn op_adopt(context: OperationContext, input: ops::adopt::Input) -> ApiResult<SessionView> {
    let st = &context.state;
    let (session, branch) = require_session(&st.db, &input.session).await?;
    adopt(st, &session, &branch).await?;
    let (session, branch) = require_session(&st.db, &session.id).await?;
    session_view(&st.db, &session, &branch).await
}

async fn op_archive(
    context: OperationContext,
    input: ops::archive::Input,
) -> ApiResult<SessionArchiveResult> {
    let st = &context.state;
    let (session, branch) = match require_session(&st.db, &input.session).await {
        Ok(found) => found,
        Err(error) if error.is_not_found() => {
            return op_archive_launch_attempt(st, &input.session).await;
        }
        Err(error) => return Err(error),
    };
    let outcome = archive(st, &session, &branch, input.children).await.map_err(|error| {
        // A refusal names a state the caller can act on (another transition
        // owns the session); only a genuine failure becomes the reassuring
        // 500.
        if error.downcast_ref::<crate::lifecycle::Refusal>().is_some() {
            return AppError::from(error);
        }
        AppError::internal(
            format!(
                "Could not finish archiving session {}. Its branch and conversation are safe; retry in a moment.",
                session.id
            ),
            error,
        )
    })?;
    Ok(SessionArchiveResult {
        archived: true,
        kind: "session".to_string(),
        branch: branch.branch,
        warnings: outcome.warnings,
        children_archived: outcome.children_archived,
    })
}

/// The `sessions.archive` fallback for a reservation that never became a
/// session, wired to this operation's own result type.
async fn op_archive_launch_attempt(
    st: &AppState,
    session_id: &str,
) -> ApiResult<SessionArchiveResult> {
    if crate::runs::list_for_session(&st.db, session_id)
        .await?
        .is_empty()
    {
        return Err(AppError::not_found("session"));
    }
    crate::runs::cancel_for_session_with_summary(
        &st.db,
        session_id,
        crate::runs::ARCHIVED_LAUNCH_SUMMARY,
    )
    .await?;
    teardown_launch_attempt(st, session_id).await
}

pub(super) async fn teardown_launch_attempt(
    st: &AppState,
    session_id: &str,
) -> ApiResult<SessionArchiveResult> {
    let warnings = crate::session_manager::teardown_reserved_runtime(session_id).await;
    st.ide.kill(session_id);
    crate::auth::revoke_session_tokens(&st.db, session_id)
        .await
        .ok();
    Ok(SessionArchiveResult {
        archived: true,
        kind: "launch_attempt".to_string(),
        branch: session_id.to_string(),
        warnings,
        children_archived: 0,
    })
}

async fn op_suspend(
    context: OperationContext,
    input: ops::suspend::Input,
) -> ApiResult<SessionSuspendResult> {
    let st = &context.state;
    let (session, branch) = require_session(&st.db, &input.session).await?;
    let warnings = crate::lifecycle::suspend(st, &session, &branch).await.map_err(|error| {
        if error.downcast_ref::<crate::lifecycle::Refusal>().is_some() {
            return AppError::from(error);
        }
        AppError::internal(
            format!(
                "Could not finish suspending session {}. Its branch and conversation are safe; retry in a moment.",
                session.id
            ),
            error,
        )
    })?;
    Ok(SessionSuspendResult {
        suspended: true,
        warnings,
    })
}

async fn op_wake(context: OperationContext, input: ops::wake::Input) -> ApiResult<SessionView> {
    let st = &context.state;
    let (session, _) = require_session(&st.db, &input.session).await?;
    crate::lifecycle::wake(st, &session)
        .await
        .map_err(|error| {
            if error.downcast_ref::<crate::lifecycle::Refusal>().is_some() {
                return AppError::from(error);
            }
            AppError::internal(
                format!(
                    "Could not finish waking session {}. It stayed suspended; retry in a moment.",
                    session.id
                ),
                error,
            )
        })?;
    let (session, branch) = require_session(&st.db, &session.id).await?;
    session_view(&st.db, &session, &branch).await
}

async fn op_recover(
    context: OperationContext,
    input: ops::recover::Input,
) -> ApiResult<SessionView> {
    let st = &context.state;
    let (session, branch) = require_session(&st.db, &input.session).await?;
    if session.status == "archived" {
        recover(st, &session, &branch).await?;
    } else {
        crate::lifecycle::recover_acp_runtime(st, &session).await?;
    }
    let (session, branch) = require_session(&st.db, &session.id).await?;
    session_view(&st.db, &session, &branch).await
}

async fn op_handoff(
    context: OperationContext,
    input: ops::handoff::Input,
) -> ApiResult<SessionView> {
    let st = &context.state;
    let (initial_session, _) = require_session(&st.db, &input.session).await?;
    let (session, branch) = crate::handoff::handoff_session(st, initial_session, input)
        .await
        .map_err(map_handoff_error)?;
    session_view(&st.db, &session, &branch).await
}

async fn op_chat(context: OperationContext, input: ops::chat::Input) -> ApiResult<SessionChatView> {
    let st = &context.state;
    let (session, _) = require_session(&st.db, &input.session).await?;
    require_acp(&session)?;
    let before = match (input.before_turn, input.before_seq) {
        (Some(turn), Some(seq)) => Some((turn, seq)),
        (None, None) => None,
        _ => {
            return Err(AppError::bad_request(
                "before_turn and before_seq must be supplied together",
            ));
        }
    };
    let (blocks, has_more) =
        crate::chat::list_page(&st.db, &session.id, before, CHAT_PAGE_SIZE).await?;
    let older_cursor = if has_more {
        blocks.first().map(|block| ChatCursorView {
            turn: block.turn,
            seq: block.seq,
        })
    } else {
        None
    };
    let metadata = match st.acp.get(&session.id) {
        Some(handle) => handle.metadata(),
        None => match session_mod::get_acp_metadata(&st.db, &session.id).await? {
            Some(raw) => serde_json::from_str(&raw)?,
            None => crate::acp::AcpMetadata::default(),
        },
    };
    Ok(SessionChatView {
        blocks,
        older_cursor,
        live_turn: session_mod::acp_inflight_turn(&session),
        effective_mode: effective_turn_mode(&session),
        pending_inputs: crate::conversation_inbox::pending_inputs(&st.db, &session.id).await?,
        metadata: AcpMetadataView {
            commands: metadata.commands,
            config_options: metadata.config_options,
            modes: metadata.modes,
            steering_supported: metadata.steering_supported,
        },
    })
}

async fn op_conversation(
    context: OperationContext,
    input: ops::conversation::Input,
) -> ApiResult<weaver_core::transcript::normalized::Log> {
    let st = &context.state;
    let (session, branch) = require_session(&st.db, &input.session).await?;
    crate::chatlog::conversation_preview(&st.db, &session, &branch)
        .await?
        .ok_or_else(|| AppError::not_found("conversation"))
}

async fn op_files(
    context: OperationContext,
    input: ops::files::Input,
) -> ApiResult<SessionFilesView> {
    let st = &context.state;
    let (session, _) = require_session(&st.db, &input.session).await?;
    let out = tokio::process::Command::new("git")
        .args([
            "ls-files",
            "--cached",
            "--others",
            "--exclude-standard",
            "-z",
        ])
        .current_dir(&session.work_dir)
        .output()
        .await
        .map_err(|e| AppError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    if !out.status.success() {
        return Err(AppError::new(
            StatusCode::BAD_GATEWAY,
            format!(
                "git ls-files failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ),
        ));
    }
    let needle = input.q.trim().to_ascii_lowercase();
    let mut files: Vec<String> = out
        .stdout
        .split(|b| *b == 0)
        .filter(|raw| !raw.is_empty())
        .filter_map(|raw| String::from_utf8(raw.to_vec()).ok())
        .filter(|path| needle.is_empty() || path.to_ascii_lowercase().contains(&needle))
        .collect();
    files.sort_by_key(|path| {
        let lower = path.to_ascii_lowercase();
        let name = lower.rsplit('/').next().unwrap_or(&lower);
        (
            !lower.starts_with(&needle),
            !name.starts_with(&needle),
            path.len(),
            lower,
        )
    });
    files.truncate(40);
    Ok(SessionFilesView { files })
}

async fn op_file(
    context: OperationContext,
    input: ops::file::Input,
) -> ApiResult<weaver_api::SessionFileView> {
    use tokio::io::AsyncReadExt;
    use weaver_api::FilePreviewKind;

    const MAX_PREVIEW_BYTES: u64 = 2 * 1024 * 1024;
    let (session, _) = require_session(&context.state.db, &input.session).await?;
    let file = worktree_file(&session.work_dir, &input.path).await?;
    let mime = content_type_for(&input.path);
    let mut kind = match mime {
        "text/markdown" | "text/x-markdown" => FilePreviewKind::Markdown,
        "text/html" => FilePreviewKind::Html,
        // PDF previews need a renderer that works inside the document sandbox.
        "application/pdf" => FilePreviewKind::Download,
        _ if mime.starts_with("image/") => FilePreviewKind::Image,
        _ => FilePreviewKind::Text,
    };
    let mut content = None;
    if matches!(
        kind,
        FilePreviewKind::Markdown | FilePreviewKind::Html | FilePreviewKind::Text
    ) {
        // Bound the read itself: a file may grow after a metadata check.
        let mut bytes = Vec::new();
        tokio::fs::File::open(file)
            .await?
            .take(MAX_PREVIEW_BYTES + 1)
            .read_to_end(&mut bytes)
            .await?;
        if bytes.len() as u64 > MAX_PREVIEW_BYTES || bytes.contains(&0) {
            kind = FilePreviewKind::Download;
        } else {
            match String::from_utf8(bytes) {
                Ok(text) => content = Some(text),
                Err(_) => kind = FilePreviewKind::Download,
            }
        }
    }
    Ok(weaver_api::SessionFileView {
        path: input.path,
        kind,
        content,
    })
}

async fn op_mode(
    context: OperationContext,
    input: ops::mode::Input,
) -> ApiResult<SessionModeResult> {
    let st = &context.state;
    let (session, branch) = require_session(&st.db, &input.session).await?;
    require_acp(&session)?;
    if session.policy_restricted && input.mode_id != "default" {
        return Err(AppError::new(
            StatusCode::FORBIDDEN,
            "restricted sessions cannot change permission mode",
        ));
    }
    let handle = require_acp_task(st, &session)?;
    let by = author_or_manual(input.by.as_deref());
    handle
        .set_mode(input.mode_id.clone(), Some(by.clone()))
        .await
        .map_err(|e| AppError::conflict(e.to_string()))?;
    events::record(
        &st.db,
        &st.bus,
        &branch.id,
        "nudge",
        json!({ "by": by, "mode": input.mode_id }),
    )
    .await
    .ok();
    Ok(SessionModeResult {
        mode_id: input.mode_id,
    })
}

/// `sessions.raw` — a worktree file's bytes, with a guessed content type.
///
/// The authorization already ran in [`super::encodings`], which is why this
/// takes the state and the input rather than a full `OperationContext`: an
/// `io = Download` operation needs a concrete `Response`, so its axum handler
/// lives beside the other non-JSON encodings and calls in here for the bytes.
pub(super) async fn raw_session_bytes(
    st: &AppState,
    input: &ops::raw::Input,
) -> ApiResult<Response> {
    let (session, _) = require_session(&st.db, &input.session).await?;
    let file = worktree_file(&session.work_dir, &input.path).await?;
    let bytes = match tokio::fs::read(file).await {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(AppError::not_found("file"));
        }
        Err(e) => return Err(e.into()),
    };
    Ok((
        [
            (header::CONTENT_TYPE, content_type_for(&input.path)),
            (header::CONTENT_DISPOSITION, "inline"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            // MIME detection also recognizes scripts; session files must not be
            // executable resources on another site's page.
            (header::HeaderName::from_static("cross-origin-resource-policy"), "same-origin"),
            // Raw HTML/SVG must not acquire Loom's origin when opened directly.
            (header::CONTENT_SECURITY_POLICY, "sandbox allow-scripts; default-src 'none'; img-src data: http: https:; style-src 'unsafe-inline'; script-src 'unsafe-inline'"),
        ],
        bytes,
    )
        .into_response())
}

/// `sessions.image` — an image file's bytes for inline images in agent-authored
/// markdown, addressed by a worktree path. The path is confined to the
/// requesting session's own worktree — the same boundary `sessions.raw` holds —
/// so the endpoint grants no reach beyond what the session already has; it
/// accepts either spelling, workdir-relative or absolute. Only bytes that
/// sniff as a supported raster are served, so the response is always inert
/// image content.
///
/// Like [`raw_session_bytes`], the authorization already ran in
/// [`super::encodings`]; what is left here is the bytes.
pub(super) async fn image_session_bytes(
    st: &AppState,
    input: &ops::image::Input,
    if_none_match: Option<&header::HeaderValue>,
) -> ApiResult<Response> {
    let (session, _) = require_session(&st.db, &input.session).await?;
    let path = image_path(&input.path)?;
    // Canonicalize resolves symlinks on both sides, so a link planted inside
    // the worktree still counts as wherever it lands. `join` with an absolute
    // path replaces the base, so one spelling covers both forms. A missing
    // worktree (an archived session's transcript, say) is a clean 404.
    let root = tokio::fs::canonicalize(&session.work_dir)
        .await
        .map_err(|error| match error.kind() {
            std::io::ErrorKind::NotFound => AppError::not_found("session worktree"),
            _ => error.into(),
        })?;
    let file = tokio::fs::canonicalize(root.join(&path))
        .await
        .map_err(|error| match error.kind() {
            std::io::ErrorKind::NotFound => AppError::not_found("image"),
            std::io::ErrorKind::PermissionDenied => {
                AppError::new(StatusCode::FORBIDDEN, "image is not readable")
            }
            _ => error.into(),
        })?;
    if !file.starts_with(&root) {
        return Err(AppError::bad_request(
            "path is outside the session worktree",
        ));
    }
    // Open once and read through the handle — its metadata is the post-open
    // truth, and the bounded read caps a file grown mid-flight. `O_NONBLOCK`
    // keeps a FIFO from parking the thread; `O_NOFOLLOW` catches a symlink
    // raced in since the canonicalize.
    let handle = tokio::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(&file)
        .await
        .map_err(|error| {
            // `O_NOFOLLOW` firing means a symlink was planted between the
            // canonicalize and this open — the same refusal as a non-file.
            if error.raw_os_error() == Some(libc::ELOOP) {
                return AppError::bad_request("path is not a regular file");
            }
            match error.kind() {
                std::io::ErrorKind::NotFound => AppError::not_found("image"),
                std::io::ErrorKind::PermissionDenied => {
                    AppError::new(StatusCode::FORBIDDEN, "image is not readable")
                }
                _ => error.into(),
            }
        })?;
    let meta = handle.metadata().await?;
    if !meta.is_file() {
        return Err(AppError::bad_request("path is not a regular file"));
    }
    if meta.len() > MAX_HOST_IMAGE_BYTES {
        return Err(AppError::bad_request("image exceeds the size limit"));
    }
    // Long transcripts re-enter these URLs as the list virtualizes; the tag
    // changes when the file does, so a rewrite is picked up on reload. The
    // comparison happens before the read, so a re-entry costs one open and a
    // stat, not the whole file.
    let etag = format!("\"{:x}-{:x}\"", meta.len(), meta_mtime_nanos(&meta));
    if if_none_match
        .map(|value| value.as_bytes() == etag.as_bytes())
        .unwrap_or(false)
    {
        return Ok((
            [
                (header::ETAG, etag.as_str()),
                (header::CACHE_CONTROL, "private, no-cache"),
            ],
            StatusCode::NOT_MODIFIED,
        )
            .into_response());
    }
    let mut bytes = Vec::with_capacity(meta.len().min(1024 * 1024) as usize);
    use tokio::io::AsyncReadExt as _;
    handle
        .take(MAX_HOST_IMAGE_BYTES + 1)
        .read_to_end(&mut bytes)
        .await?;
    if bytes.len() as u64 > MAX_HOST_IMAGE_BYTES {
        return Err(AppError::bad_request("image exceeds the size limit"));
    }
    let mime = sniff_image(&bytes).ok_or_else(|| AppError::not_found("image"))?;
    Ok((
        [
            (header::CONTENT_TYPE, mime),
            (header::CONTENT_DISPOSITION, "inline"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (
                header::HeaderName::from_static("cross-origin-resource-policy"),
                "same-origin",
            ),
            (header::ETAG, etag.as_str()),
            (header::CACHE_CONTROL, "private, no-cache"),
        ],
        bytes,
    )
        .into_response())
}

/// The mtime of a file's metadata, as nanoseconds since the epoch — the
/// freshness half of the image ETag.
fn meta_mtime_nanos(meta: &std::fs::Metadata) -> u128 {
    meta.modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

async fn op_url(context: OperationContext, input: ops::url::Input) -> ApiResult<SessionUrlView> {
    let st = &context.state;
    let (session, _) = require_session(&st.db, &input.session).await?;
    let base = super::auth::public_base(st, &header::HeaderMap::new()).await;
    let mut url = crate::links::session_url(&base, &session.id);
    if let Some(path) = input.path {
        use percent_encoding::{utf8_percent_encode, NON_ALPHANUMERIC};
        rel_path(&path)?;
        let encoded = path
            .split('/')
            .map(|part| utf8_percent_encode(part, NON_ALPHANUMERIC).to_string())
            .collect::<Vec<_>>()
            .join("/");
        url.push_str(&format!("/files/{encoded}"));
    }
    Ok(SessionUrlView { url })
}

async fn op_ide_info(
    context: OperationContext,
    _input: ops::ide_info::Input,
) -> ApiResult<SessionIdeInfoView> {
    let editor = context.state.editor_state();
    let info = crate::ide::info(axum::extract::State(editor)).await.0;
    let value = serde_json::to_value(info)?;
    Ok(serde_json::from_value(value)?)
}

async fn op_shells_list(
    context: OperationContext,
    input: ops::shells::list::Input,
) -> ApiResult<Vec<u32>> {
    let (session, _) = require_session(&context.state.db, &input.session).await?;
    Ok(crate::shell::list_debug(&session.id).await)
}

/// `sessions.shells.delete` — idempotent: a missing shell is a no-op.
/// Returns the indices still live, so the tab strip refreshes without a
/// second call.
async fn op_shells_delete(
    context: OperationContext,
    input: ops::shells::delete::Input,
) -> ApiResult<Vec<u32>> {
    let (session, _) = require_session(&context.state.db, &input.session).await?;
    crate::shell::kill_debug(&session.id, input.index).await;
    Ok(crate::shell::list_debug(&session.id).await)
}

async fn op_update(context: OperationContext, input: ops::update::Input) -> ApiResult<SessionView> {
    let st = &context.state;
    let (initial_session, _) = require_session(&st.db, &input.session).await?;
    let _source_permit = st.launch_gate.acquire_session(&initial_session.id).await;
    let _lifecycle = crate::runtime::LIFECYCLE_LOCK.lock().await;
    let Some((session, branch)) = session_mod::with_branch(&st.db, &initial_session.id).await?
    else {
        return Err(AppError::conflict(
            "session changed while the update was waiting; review it again",
        ));
    };
    if let Some(title) = &input.title {
        let title = branch_mod::sanitize_user_title(title)
            .ok_or_else(|| AppError::bad_request("title must not be empty"))?;
        let expected_title = input.expected_title.as_deref().ok_or_else(|| {
            AppError::bad_request("expected_title is required when renaming a session")
        })?;
        let expected_provenance = input
            .expected_title_provenance
            .as_deref()
            .ok_or_else(|| {
                AppError::bad_request(
                    "expected_title_provenance is required when renaming a session",
                )
            })?
            .parse::<TitleProvenance>()
            .map_err(AppError::bad_request)?;
        match branch_mod::replace_title(
            &st.db,
            &branch.id,
            expected_title,
            expected_provenance,
            &title,
            TitleProvenance::User,
        )
        .await?
        {
            TitleUpdate::Applied(_) => {
                crate::channels::update_branch_channel_names(&st.db, &branch.id, &title).await?;
            }
            TitleUpdate::Stale(current) => {
                return Err(AppError::conflict(
                    "the task label changed while it was being edited; review it and retry",
                )
                .with_fields(json!({ "branch": super::branch_view(&st.db, &current).await? })));
            }
            TitleUpdate::Missing => return Err(AppError::not_found("branch")),
        }
    }
    if let Some(goal) = &input.goal {
        branch_mod::set_goal(&st.db, &branch.id, goal, "user").await?;
        session_mod::bump_mutation_revision(&st.db, &session.id).await?;
        crate::channels::update_session_goal(&st.db, &session.id, goal).await?;
        tokio::fs::write(db::run_dir(&session.id).join("goal.txt"), goal)
            .await
            .ok();
    }
    if let Some(description) = &input.description {
        branch_mod::set_description(&st.db, &branch.id, description).await?;
    }
    if let Some(notes) = &input.notes {
        session_mod::set_notes(&st.db, &session.id, notes).await?;
    }
    if let Some(status) = &input.status {
        if !session_mod::STATUSES.contains(&status.as_str()) {
            return Err(AppError::bad_request(format!("invalid status '{status}'")));
        }
        // Dormancy is lifecycle-owned. A plain status write can neither
        // fabricate `suspended` (a live session labelled dormant — the
        // monitor and the repair loop would both treat its live runtime as
        // fine) nor undo it (a dormant row flipped to `running` reads as an
        // orphan on the next tick, replacing the Wake affordance with
        // Adopt). The suspend/wake verbs own the transition, teardown and
        // all — and the undo side is enforced atomically, so a suspend that
        // commits between the read above and this write still wins.
        if status == "suspended" {
            return Err(AppError::bad_request(
                "status 'suspended' is reached through `loom sessions suspend`, not a plain status update",
            ));
        }
        // Provisioning is task-owned the same way: a launch enters
        // `launching` and its provisioning task exits it, so a plain write
        // cannot put a row there. Moving one *out* of `launching` is left to
        // the fence — the task notices at its next checkpoint, abandons, and
        // the abandonment revokes the token — which is what recovery state
        // fabrication relies on.
        if status == "launching" {
            return Err(AppError::bad_request(
                "status 'launching' is owned by session provisioning; a launch enters it and its task exits it",
            ));
        }
        if !session_mod::set_status_unless_suspended(&st.db, &session.id, status).await? {
            return Err(AppError::conflict(
                "the session is suspended — `loom sessions wake` changes its lifecycle state",
            ));
        }
        events::record(
            &st.db,
            &st.bus,
            &branch.id,
            "status",
            json!({ "status": status, "source": "manual" }),
        )
        .await
        .ok();
    }
    let (session, branch) = require_session(&st.db, &session.id).await?;
    session_view(&st.db, &session, &branch).await
}

async fn op_delete(
    context: OperationContext,
    input: ops::delete::Input,
) -> ApiResult<ops::delete::DeleteResult> {
    let st = &context.state;
    let (session, _) = match require_session(&st.db, &input.session).await {
        Ok(found) => found,
        Err(error) if error.is_not_found() => {
            return op_delete_launch_attempt(st, &input.session).await;
        }
        Err(error) => return Err(error),
    };
    let warnings = remove(st, &session.id, input.keep_branch, RemovalReason::User).await?;
    Ok(ops::delete::DeleteResult {
        deleted: true,
        kind: "session".to_string(),
        warnings,
    })
}

/// The `sessions.delete` fallback for a launch attempt: same escape hatch
/// [`op_archive_launch_attempt`] uses for `sessions.archive`, wired to this
/// operation's own result type.
async fn op_delete_launch_attempt(
    st: &AppState,
    session_id: &str,
) -> ApiResult<ops::delete::DeleteResult> {
    if crate::runs::list_for_session(&st.db, session_id)
        .await?
        .is_empty()
    {
        return Err(AppError::not_found("session"));
    }
    crate::runs::cancel_for_session_with_summary(
        &st.db,
        session_id,
        "launch attempt removed by user",
    )
    .await?;
    let warnings = crate::session_manager::teardown_reserved_runtime(session_id).await;
    st.ide.kill(session_id);
    crate::auth::revoke_session_tokens(&st.db, session_id)
        .await
        .ok();
    crate::runs::delete_for_session(&st.db, session_id).await?;
    Ok(ops::delete::DeleteResult {
        deleted: true,
        kind: "launch_attempt".to_string(),
        warnings,
    })
}

async fn op_config_set(
    context: OperationContext,
    input: ops::config::set::Input,
) -> ApiResult<ops::config::set::ConfigOptionResult> {
    let st = &context.state;
    let (session, _) = require_session(&st.db, &input.session).await?;
    require_acp(&session)?;
    let handle = require_acp_task(st, &session)?;
    let metadata = handle
        .set_config_option(input.config_id.clone(), input.value.clone())
        .await
        .map_err(|e| AppError::conflict(e.to_string()))?;
    Ok(ops::config::set::ConfigOptionResult {
        config_id: input.config_id,
        value: input.value,
        metadata: AcpMetadataView {
            commands: metadata.commands,
            config_options: metadata.config_options,
            modes: metadata.modes,
            steering_supported: metadata.steering_supported,
        },
    })
}

async fn op_conversation_block(
    context: OperationContext,
    input: ops::conversation::block::Input,
) -> ApiResult<weaver_core::transcript::normalized::Block> {
    let st = &context.state;
    let (session, branch) = require_session(&st.db, &input.session).await?;
    crate::chatlog::conversation_block(&st.db, &session, &branch, input.message, input.block)
        .await
        .map_err(|error| {
            if error.is::<crate::chatlog::TranscriptChanged>() {
                AppError::conflict(error.to_string())
            } else {
                error.into()
            }
        })?
        .ok_or_else(|| AppError::not_found("conversation block"))
}

async fn op_github_refresh(
    context: OperationContext,
    input: ops::github::refresh::Input,
) -> ApiResult<SessionView> {
    let st = &context.state;
    let (session, branch) = require_session(&st.db, &input.session).await?;
    github::refresh(st, &session, &branch, false)
        .await
        .map_err(|e| github_request_error("refresh this pull request", e))?;
    let (session, branch) = require_session(&st.db, &session.id).await?;
    session_view(&st.db, &session, &branch).await
}

async fn op_github_set(
    context: OperationContext,
    input: ops::github::set::Input,
) -> ApiResult<SessionView> {
    let st = &context.state;
    let (session, branch) = require_session(&st.db, &input.session).await?;
    if input.pr_number <= 0 {
        return Err(AppError::bad_request("PR number must be positive"));
    }
    let repo_root = PathBuf::from(&branch.repo_root);
    let snap = github::fetch_pr(st, &repo_root, input.pr_number)
        .await
        .map_err(|e| github_request_error("find this pull request", e))?
        .ok_or_else(|| {
            AppError::bad_request(format!("pull request #{} was not found", input.pr_number))
        })?;
    github::set_mapping(&st.db, &branch.id, input.pr_number).await?;
    github::apply_snapshot(st, &session, &branch, &snap, false).await?;
    let (session, branch) = require_session(&st.db, &session.id).await?;
    session_view(&st.db, &session, &branch).await
}

async fn op_github_clear(
    context: OperationContext,
    input: ops::github::clear::Input,
) -> ApiResult<SessionView> {
    let st = &context.state;
    let (session, branch) = require_session(&st.db, &input.session).await?;
    github::clear_mapping(&st.db, &branch.id).await?;
    github::clear_status(&st.db, &branch.id).await?;
    if let Err(e) = github::refresh(st, &session, &branch, false).await {
        tracing::debug!(branch = %branch.branch, error = %e, "automatic PR refresh after clearing mapping failed");
    }
    let (session, branch) = require_session(&st.db, &session.id).await?;
    session_view(&st.db, &session, &branch).await
}

async fn op_github_labels_add(
    context: OperationContext,
    input: ops::github::labels::add::Input,
) -> ApiResult<ops::github::labels::add::AddLabelsResult> {
    let st = &context.state;
    let (_, branch) = require_session(&st.db, &input.session).await?;
    if input.labels.is_empty() || input.labels.len() > 10 {
        return Err(AppError::bad_request(
            "GitHub labels must contain between 1 and 10 entries",
        ));
    }
    let labels = input
        .labels
        .into_iter()
        .map(|label| label.trim().to_string())
        .collect::<Vec<_>>();
    if labels
        .iter()
        .any(|label| label.is_empty() || label.len() > 100)
    {
        return Err(AppError::bad_request(
            "each GitHub label must contain between 1 and 100 bytes",
        ));
    }
    let status = github::get_status(&st.db, &branch.id)
        .await?
        .ok_or_else(|| AppError::bad_request("session has no associated pull request"))?;
    let repo_root = PathBuf::from(&branch.repo_root);
    let slug = crate::repo::github_slug_for_root(&st.db, &repo_root)
        .await?
        .ok_or_else(|| AppError::bad_request("session repository has no GitHub identity"))?;
    let repo = crate::repo::parse_slug(&slug)
        .map_err(|_| AppError::bad_request("session GitHub repository is invalid"))?;
    let app = super::configured_github_app(st).await?;
    app.add_thread_labels(&repo, status.pr_number, &labels)
        .await
        .map_err(|e| github_request_error("label this pull request", e))?;
    Ok(ops::github::labels::add::AddLabelsResult {
        number: status.pr_number,
        labels,
    })
}

async fn op_handoff_resolve(
    context: OperationContext,
    input: ops::handoff::resolve::Input,
) -> ApiResult<ResolvedLaunchView> {
    let st = &context.state;
    let (session, _) = require_session(&st.db, &input.session).await?;
    crate::handoff::resolve_session_handoff(st, &session, &input.selection)
        .await
        .map_err(map_handoff_error)
}

/// `sessions.prompt.create` — `by` is not read from the caller — see the
/// operation's own doc comment. Provenance is derived from the credential the
/// same way `set_issue_tag_operation` in `web/issues.rs` derives its `by`:
/// `manual` for a human operator, `agent` otherwise.
async fn op_prompt_create(
    context: OperationContext,
    input: ops::prompt::create::Input,
) -> ApiResult<ops::prompt::create::PromptResult> {
    let st = &context.state;
    if input.delivery_key.is_some() && !input.force_queued {
        return Err(AppError::bad_request("delivery_key requires force_queued"));
    }
    // The protocol gate comes before the wake: a prompt aimed at a
    // terminal session is rejected without paying the respawn first.
    let (session, branch) = require_session(&st.db, &input.session).await?;
    require_acp(&session)?;
    let session = ensure_awake(st, &session).await?;
    let handle = require_acp_task(st, &session)?;
    let by = if context.principal.is_human() {
        "manual"
    } else {
        "agent"
    }
    .to_string();
    let audit_text = if input.force_queued {
        crate::conversation_inbox::pending_inputs(&st.db, &session.id)
            .await?
            .into_iter()
            .find(|queued| {
                input
                    .delivery_key
                    .as_ref()
                    .is_none_or(|key| &queued.delivery_key == key)
            })
            .ok_or_else(|| AppError::conflict("this input is no longer queued"))?
            .text
    } else {
        input.text.clone()
    };
    let ack = if input.force_queued {
        handle.force_pending(input.delivery_key.clone()).await
    } else {
        let resources = prompt_resources(&session.work_dir, &input.files).await?;
        if input.send_now {
            handle
                .stop_and_send(input.text.clone(), Some(by.clone()), resources)
                .await
        } else {
            handle
                .prompt(input.text.clone(), Some(by.clone()), resources)
                .await
        }
    }
    .map_err(|e| AppError::conflict(e.to_string()))?;
    events::record(
        &st.db,
        &st.bus,
        &branch.id,
        "nudge",
        json!({
            "by": by,
            "text": audit_text,
            "send_now": input.send_now,
            "promoted_queue": input.force_queued,
            "delivery_key": input.delivery_key,
        }),
    )
    .await
    .ok();
    Ok(ops::prompt::create::PromptResult {
        queued: ack.queued,
        turn: ack.turn,
    })
}

async fn op_prompt_retract(
    context: OperationContext,
    input: ops::prompt::retract::Input,
) -> ApiResult<ops::prompt::retract::RetractResult> {
    let st = &context.state;
    let (session, _) = require_session(&st.db, &input.session).await?;
    require_acp(&session)?;
    let handle = require_acp_task(st, &session)?;
    let text = handle
        .retract_pending(input.delivery_key)
        .await
        .map_err(|e| AppError::conflict(e.to_string()))?;
    Ok(ops::prompt::retract::RetractResult { text })
}

async fn op_prompt_defer(
    context: OperationContext,
    input: ops::prompt::defer::Input,
) -> ApiResult<ops::prompt::defer::DeferResult> {
    let st = &context.state;
    let (session, _) = require_session(&st.db, &input.session).await?;
    require_acp(&session)?;
    let handle = require_acp_task(st, &session)?;
    handle
        .defer_pending(input.delivery_key.clone())
        .await
        .map_err(|e| AppError::conflict(e.to_string()))?;
    Ok(ops::prompt::defer::DeferResult {
        delivery_key: input.delivery_key,
    })
}

async fn op_resumption_cue_get(
    context: OperationContext,
    input: ops::resumption_cue::get::Input,
) -> ApiResult<ResumptionCueView> {
    let st = &context.state;
    let (session, branch) = require_session(&st.db, &input.session).await?;
    Ok(crate::metadata_assist::current_cue(&st.db, &session, &branch).await?)
}

async fn op_resumption_cue_ensure(
    context: OperationContext,
    input: ops::resumption_cue::ensure::Input,
) -> ApiResult<ResumptionCueView> {
    let st = &context.state;
    let (session, branch) = require_session(&st.db, &input.session).await?;
    Ok(crate::metadata_assist::ensure_cue(&st.db, &st.acp, &session, &branch, input.force).await?)
}

async fn op_permissions_answer(
    context: OperationContext,
    input: ops::permissions::answer::Input,
) -> ApiResult<ops::permissions::answer::AnswerPermissionResult> {
    let st = &context.state;
    let (session, branch) = require_session(&st.db, &input.session).await?;
    require_acp(&session)?;
    let handle = require_acp_task(st, &session)?;
    let by = author_or_manual(input.by.as_deref());
    match handle
        .answer_permission(
            input.request_id.clone(),
            input.option_id.clone(),
            by.clone(),
        )
        .await
        .map_err(|e| AppError::conflict(e.to_string()))?
    {
        crate::acp::PermAnswer::Ok => {
            events::record(
                &st.db,
                &st.bus,
                &branch.id,
                "permission",
                json!({ "by": by, "request_id": input.request_id, "option_id": input.option_id }),
            )
            .await
            .ok();
            Ok(ops::permissions::answer::AnswerPermissionResult {
                resolved: true,
                option_id: input.option_id,
            })
        }
        crate::acp::PermAnswer::NotFound => Err(AppError::not_found("permission request")),
        crate::acp::PermAnswer::AlreadyResolved => {
            Err(AppError::conflict("permission request already resolved"))
        }
    }
}

async fn op_title_regenerate(
    context: OperationContext,
    input: ops::title::regenerate::Input,
) -> ApiResult<SessionView> {
    let st = &context.state;
    let (session, branch) = require_session(&st.db, &input.session).await?;
    crate::metadata_assist::spawn_title_generation(
        st.db.clone(),
        st.bus.clone(),
        st.acp.clone(),
        session.clone(),
        branch,
        true,
    )
    .await?;
    let (session, branch) = require_session(&st.db, &session.id).await?;
    session_view(&st.db, &session, &branch).await
}

async fn op_title_generation_set(
    context: OperationContext,
    input: ops::title::generation::set::Input,
) -> ApiResult<SessionView> {
    let st = &context.state;
    let (session, _) = require_session(&st.db, &input.session).await?;
    crate::metadata_assist::set_title_enabled(&st.db, &session.id, input.enabled).await?;
    let (session, branch) = require_session(&st.db, &session.id).await?;
    session_view(&st.db, &session, &branch).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sniffs_only_supported_raster_magic() {
        assert_eq!(sniff_image(b"\x89PNG\r\n\x1a\nrest"), Some("image/png"));
        assert_eq!(sniff_image(b"\xFF\xD8\xFF\xE0junk"), Some("image/jpeg"));
        assert_eq!(sniff_image(b"GIF89a1"), Some("image/gif"));
        assert_eq!(
            sniff_image(b"RIFF\x24\x00\x00\x00WEBPVP8 "),
            Some("image/webp")
        );
        // infer's BMP matcher is the two-byte `BM` check: any `BM`-prefixed
        // bytes sniff as image/bmp.
        let bmp = [
            b'B', b'M', 0x36, 0x00, 0x00, 0x00, 0, 0, 0, 0, 0x36, 0x00, 0x00, 0x00,
        ];
        assert_eq!(sniff_image(&bmp), Some("image/bmp"));
        assert_eq!(sniff_image(b"BM\x36\x00"), Some("image/bmp"));
        assert_eq!(sniff_image(b"BM"), Some("image/bmp"));
        // Formats infer detects but the allow-list omits stay refused.
        assert_eq!(sniff_image(b"\x00\x00\x01\x00icon"), None); // ICO
                                                                // Anything a browser could treat as active content — or nothing at
                                                                // all — is refused, not guessed from the extension.
        assert_eq!(
            sniff_image(b"<svg xmlns=\"http://www.w3.org/2000/svg\"/>"),
            None
        );
        assert_eq!(sniff_image(b"%PDF-1.4 not really"), None);
        assert_eq!(sniff_image(b""), None);
        assert_eq!(sniff_image(b"RIFF\x24\x00\x00\x00"), None); // truncated before the form tag
    }

    /// A polyglot — raster magic followed by an HTML/script payload — is still
    /// sniffed as inert image bytes: the content type is fixed by the magic,
    /// and `nosniff` pins it, so a browser never reinterprets the tail as
    /// markup however it is fetched.
    #[test]
    fn a_raster_polyglot_sniffs_as_inert_image_bytes() {
        let polyglot: Vec<u8> = b"\x89PNG\r\n\x1a\n<script>alert(1)</script><img src=x>".to_vec();
        assert_eq!(sniff_image(&polyglot), Some("image/png"));
    }

    #[test]
    fn image_paths_may_be_relative_or_absolute_but_not_ambiguous() {
        assert!(image_path("/tmp/shot.png").is_ok());
        assert!(image_path("shot.png").is_ok());
        assert!(image_path(".agents/scratch/shot.png").is_ok());
        assert!(image_path("").is_err());
        assert!(image_path("C:\\shot.png").is_err());
        assert!(image_path("/tmp\0shot.png").is_err());
        assert!(image_path("shot\0.png").is_err());
    }
}
