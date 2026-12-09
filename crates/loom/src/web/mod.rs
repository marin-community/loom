//! axum REST API + SSE. The Vue SPA is the primary consumer.
//!
//! ## The router is derived from declarations
//!
//! Almost every endpoint here is a **registered operation**: it is declared
//! once in `weaver_api::operations`, and its route, method, input schema,
//! actor policy, CLI command and MCP tool all fall out of that one
//! declaration. The path is mechanical — `issues.list` is
//! `POST /api/issues/list`, `sessions.shells.terminal` is
//! `GET /api/sessions/shells/terminal` — with no separate route table to
//! maintain.
//!
//! Two functions build the router:
//!
//! * `operations::mount` serves every operation whose response is JSON — the
//!   overwhelming majority — through one dispatcher. Arguments arrive as a JSON
//!   body matching the operation's `Input`; operands are fields, not URL
//!   parameters or query strings. The three `io = Session` operations route
//!   through the same dispatcher: their body is JSON, differing only in the
//!   `Set-Cookie` header, which is why they mount beside the auth routes.
//! * `encodings::mount` serves every `io = Stream | Duplex` operation with
//!   custom handlers — axum requires concrete SSE or websocket-upgrade response
//!   types. Operands arrive in the query string, the only place these
//!   operations differ from the JSON dispatcher in how they're encoded.
//!
//! Eighteen routes mount by hand, each with its reason written beside it below:
//! the code-server proxy, the liveness and readiness probes, the metrics scrape,
//! the GitHub webhook, the browser OAuth redirects, the three `io = Session`
//! operations, and the four registry-discovery endpoints. Nothing else belongs
//! here — an endpoint that carries a JSON contract and a Loom principal is an
//! `#[operation]`, and its route is derived from its id.
//!
//! Outside `/api`, `root_router` mounts the metrics scrape and the remote MCP
//! connector: the Streamable HTTP endpoint at `/mcp` and the OAuth 2.1
//! authorization server (`/oauth/*` and the `/.well-known/oauth-*` documents)
//! that issues its credentials. They are a transport and protocol endpoints
//! whose paths and shapes the MCP and OAuth standards fix; every tool call
//! still runs a registered operation through the same authorization.
//!
//! Response encoding is the only thing an operation's declaration varies about
//! its transport; see the response-encoding table in `docs/ARCHITECTURE.md`.
//!
//! ### SessionView payload
//!
//! The session-scoped endpoints return a `SessionView`:
//!
//! ```json
//! {
//!   "id": "<session id>",
//!   "status": "running",            // lifecycle: created|launching|running|orphaned|suspended|done|error
//!   "work_dir": "/path/to/.worktrees/foo",
//!   "term_session": "weaver-abcd1234",
//!   "agent_kind": "claude",
//!   "github_repo": null,
//!   "last_activity_at": "...",
//!   "created_at": "...",
//!   "updated_at": "...",
//!   "branch": {
//!     "id": "<branch id>",
//!     "name": "feature-x",            // short label (weaver/<slug> with prefix stripped)
//!     "title": "...",
//!     "goal": "...",
//!     "description": "...",         // current-state message (loom status)
//!     "tags": [                     // every (key, value) annotation on the branch
//!       { "key": "attention", "value": "blocked", "note": "...",
//!         "set_by": "agent", "set_at": "..." }
//!     ],
//!     "repo_root": "/path/to/repo",
//!     "branch": "weaver/feature-x",
//!     "base_branch": "main",
//!     "created_at": "...",
//!     "updated_at": "...",
//!     "open_issue_count": 0
//!   }
//! }
//! ```
//!
//! A branch's status axes — the agent's self-reported `attention` and a
//! watch's `triage` — are **tags**: well-known keys under `tags`, set through
//! `sessions.tags.set` and cleared through `sessions.tags.delete`. Absence is
//! the calm state; there is no stored `ok` tag.

mod agents;
mod artifacts;
mod auth;
mod automation;
mod branches;
mod changes;
pub(crate) mod channels;
mod deployment;
mod diagnostics;
mod discussion;
mod encodings;
mod env;
mod eventmux;
mod github_access;
pub(crate) mod github_rules;
mod issues;
mod launches;
mod logview;
mod mcp;
mod mcps;
mod oauth;
mod operations;
mod permission_requests;
mod profiles;
mod repo_env;
mod repos;
mod restricted_github;
mod reviews;
pub(crate) mod scheduled;
mod scope;
mod scratch;
mod self_context;
mod session_layout;
mod session_summary;
pub(crate) mod sessions;
mod settings;
mod watches;

use artifacts::*;
use auth::*;
use automation::*;
use channels::*;
use diagnostics::*;
use github_access::*;
use issues::*;
use operations::*;
use repos::*;
use restricted_github::*;
pub(crate) use scope::{require_branch_access, require_repo_access, require_session_access};

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use axum::{
    body::HttpBody as _,
    extract::{DefaultBodyLimit, Request, State},
    http::{header, HeaderValue, Method, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use serde_json::{json, Value};
use tower_http::compression::CompressionLayer;
use tower_http::cors::CorsLayer;
use tower_http::services::{ServeDir, ServeFile};
use tracing::Instrument;

use crate::config;
use crate::db::Db;
use crate::github;
use crate::session::{self as session_mod, Session};
use crate::AppState;
use weaver_api::{
    BranchSummaryView, BranchView, McpPolicySnapshot, SessionMcpPolicyView, SessionSummaryView,
    SessionView,
};
use weaver_core::branch as branch_mod;
use weaver_core::branch::Branch;

pub(super) async fn configured_github_app(
    st: &AppState,
) -> ApiResult<&crate::github_app::GithubApp> {
    let app = st.trigger.app().ok_or_else(|| {
        AppError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "GitHub App credential is unavailable",
        )
    })?;
    if !app.is_configured().await {
        return Err(AppError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "GitHub App credential is unavailable",
        ));
    }
    Ok(app)
}
use weaver_core::tags;

// ---------------------------------------------------------------------------
// Error handling
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub struct AppError {
    status: StatusCode,
    message: String,
    /// Boxed so `AppError` stays well under clippy's `result_large_err`
    /// threshold: `serde_json::Value` is 64 bytes in a `preserve_order`
    /// build (the `agent-client-protocol` dependency enables it workspace-
    /// wide), and two inline `Option<Value>`s pushed the error past 200
    /// bytes — every `ApiResult`-returning function in the web layer would
    /// otherwise trip the lint. Errors are rare; the indirection is free.
    details: Option<Box<Value>>,
    /// Extra keys merged into the body alongside `error` (top-level, not
    /// nested under `details`) — for callers whose response body is a flat
    /// object, e.g. the artifact write-conflict `{ "error", "latest" }`.
    fields: Option<Box<Value>>,
    /// For an internal error built from an `anyhow::Error`: the full cause chain
    /// (and backtrace, when `RUST_BACKTRACE` is set), logged server-side so an
    /// operator sees *why* — the client still gets only the concise `message`.
    source_chain: Option<String>,
}

impl AppError {
    fn new(status: StatusCode, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
            details: None,
            fields: None,
            source_chain: None,
        }
    }
    fn bad_request(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, message)
    }
    fn conflict(message: impl Into<String>) -> Self {
        Self::new(StatusCode::CONFLICT, message)
    }
    fn not_found(what: &str) -> Self {
        Self::new(StatusCode::NOT_FOUND, format!("{what} not found"))
    }
    fn internal(message: impl Into<String>, error: impl Into<anyhow::Error>) -> Self {
        let error = error.into();
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: message.into(),
            details: None,
            fields: None,
            source_chain: Some(format!("{error:?}")),
        }
    }
    fn with_details(mut self, details: Value) -> Self {
        self.details = Some(Box::new(details));
        self
    }
    /// Merge `fields` (must be a JSON object) into the response body
    /// top-level, alongside `error`.
    fn with_fields(mut self, fields: Value) -> Self {
        self.fields = Some(Box::new(fields));
        self
    }
    pub fn message(&self) -> &str {
        &self.message
    }
    fn is_not_found(&self) -> bool {
        self.status == StatusCode::NOT_FOUND
    }
    /// The HTTP status this error will render with — callers that need to
    /// distinguish a refusal (409: the operation never started) from a
    /// transport failure (5xx: it may have partially happened).
    pub fn status(&self) -> StatusCode {
        self.status
    }
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        if self.status.is_server_error() {
            // Log the full cause chain (and backtrace when captured), not just the
            // top-level message, so the log says *why* the request 500'd.
            tracing::error!(
                status = %self.status.as_u16(),
                error = %self.source_chain.as_deref().unwrap_or(&self.message),
                "request failed"
            );
        } else {
            tracing::warn!(status = %self.status.as_u16(), message = %self.message, "request rejected");
        }
        let mut body = json!({ "error": self.message });
        if let Some(details) = &self.details {
            body["details"] = details.as_ref().clone();
        }
        if let Some(Value::Object(fields)) = self.fields.as_deref() {
            if let Value::Object(map) = &mut body {
                map.extend(fields.clone());
            }
        }
        (self.status, Json(body)).into_response()
    }
}

impl<E: Into<anyhow::Error>> From<E> for AppError {
    fn from(err: E) -> Self {
        let err = err.into();
        // A lifecycle transition that refused for a reason the caller could have
        // avoided carries the status it means; anything else is a real 500.
        let status = match err.downcast_ref::<crate::lifecycle::Refusal>() {
            Some(crate::lifecycle::Refusal::Conflict(_)) => StatusCode::CONFLICT,
            Some(crate::lifecycle::Refusal::Invalid(_)) => StatusCode::BAD_REQUEST,
            None if err.is::<weaver_core::watch::ExecutionChangeConflict>() => StatusCode::CONFLICT,
            None => StatusCode::INTERNAL_SERVER_ERROR,
        };
        Self {
            status,
            message: err.to_string(),
            details: None,
            fields: None,
            // `{err:?}` renders anyhow's full cause chain plus the backtrace when
            // one was captured (`RUST_BACKTRACE=1`); `to_string()` above is
            // the top-level message the client sees.
            source_chain: Some(format!("{err:?}")),
        }
    }
}

fn provision_error(error: crate::provision::ProvisionError) -> AppError {
    use crate::provision::ProvisionError::*;
    let (status, message, preview, session_id) = match error {
        Invalid(message, preview) => (
            StatusCode::BAD_REQUEST,
            message,
            preview.map(|preview| *preview),
            None,
        ),
        Forbidden(message) => (StatusCode::FORBIDDEN, message, None, None),
        NotFound(message) => (StatusCode::NOT_FOUND, message, None, None),
        Conflict(message, preview) => (
            StatusCode::CONFLICT,
            message,
            preview.map(|preview| *preview),
            None,
        ),
        CredentialRequired(message) => (StatusCode::PRECONDITION_REQUIRED, message, None, None),
        ExternalFailure(message, session_id) => {
            (StatusCode::BAD_GATEWAY, message, None, session_id)
        }
        Internal(error) => return error.into(),
    };
    let mut fields = serde_json::Map::new();
    if let Some(preview) = preview {
        fields.insert("preview".to_string(), json!(preview));
    }
    if let Some(session_id) = session_id {
        fields.insert("session_id".to_string(), json!(session_id));
    }
    let mapped = AppError::new(status, message);
    if fields.is_empty() {
        mapped
    } else {
        mapped.with_fields(Value::Object(fields))
    }
}

pub(crate) type ApiResult<T> = Result<T, AppError>;

// ---------------------------------------------------------------------------
// View payloads
//
// The response types (`BranchView`, `SessionView`, `IssueView`, …) live in
// `weaver-api` — the one definition the server, the CLI, and the Python binding
// share. The async builders below gather the parts the daemon owns (open-issue
// counts, GitHub snapshots, run history) and hand them to the `from_parts`
// constructors. The DB access stays here; the type stays there.
// ---------------------------------------------------------------------------

/// Build a [`BranchView`] for a branch, joining its tags, the denormalized
/// open-issue count, and the latest GitHub snapshot from the database.
pub(crate) async fn branch_view(db: &Db, branch: &Branch) -> ApiResult<BranchView> {
    // Every tag (the agent's `attention`, a watch's `triage`, any free-form
    // key) the dashboard resolves into a badge or a pill.
    let tags = tags::list(db, &branch.id).await?;
    // The badge counts the work this branch has claimed, not the whole repo.
    let open = weaver_core::issue::open_count_for_branch(db, &branch.repo_root, &branch.branch)
        .await
        .unwrap_or(0);
    // Best-effort: a missing/erroring snapshot renders as no GitHub info.
    let github = github::get_status(db, &branch.id).await.ok().flatten();
    let github_pr = github::get_mapping(db, &branch.id).await.ok().flatten();
    Ok(BranchView::from_parts(
        branch, &tags, open, github, github_pr,
    ))
}

/// Build a [`SessionView`] for a session + its branch.
pub(crate) async fn session_view(
    db: &Db,
    session: &Session,
    branch: &Branch,
) -> ApiResult<SessionView> {
    let bv = branch_view(db, branch).await?;
    let github_issue = if let Some(id) = session.tracking_issue_id {
        weaver_core::issue::get(db, id).await?.and_then(|issue| {
            match (issue.github_repo, issue.github_issue) {
                (Some(repo), Some(number)) => Some(weaver_api::GithubIssueRef { repo, number }),
                _ => None,
            }
        })
    } else {
        None
    };
    let doc_artifact = crate::profile::get_including_retired(db, &session.profile)
        .await?
        .map(|profile| profile.doc_artifact)
        .unwrap_or_default();
    // The latest usage block is a cheap indexed query; `None` for a terminal
    // session (or an ACP session before the agent reports usage).
    let usage = if session.protocol == "acp" {
        crate::chat::latest_usage(db, &session.id).await?
    } else {
        None
    };
    let mcp_policy = serde_json::from_str::<McpPolicySnapshot>(&session.policy_mcp_access)
        .map(|snapshot| SessionMcpPolicyView::from(&snapshot))
        .map_err(|error| {
            AppError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("invalid session MCP policy snapshot: {error}"),
            )
        })?;
    let resolved_launch = if session.launch_snapshot.trim().is_empty() {
        None
    } else {
        Some(
            crate::launch::deserialize_snapshot(&session.launch_snapshot)
                .map_err(|error| {
                    AppError::new(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        format!("invalid session launch snapshot: {error}"),
                    )
                })?
                .view,
        )
    };
    let placement = crate::session_layout::placement(db, &session.id).await?;
    let legacy_park = placement.as_ref().and_then(|placement| {
        (placement.group_system_key.as_deref() == Some("later")).then_some("parked".to_string())
    });
    let legacy_sort_order = placement.as_ref().map(|placement| placement.rank as f64);
    let title_generation =
        crate::metadata_assist::title_view(db, &session.id, branch.title_provenance).await?;
    Ok(SessionView {
        id: session.id.clone(),
        status: session.status.clone(),
        transition: session_transition_view(session),
        work_dir: session.work_dir.clone(),
        term_session: session.term_session.clone(),
        agent_kind: session.agent_kind.clone(),
        model: session.model.clone(),
        effort: session.effort.clone(),
        github_repo: session.github_repo.clone(),
        github_issue,
        last_activity_at: session_activity_at(session).to_owned(),
        created_at: session.created_at.clone(),
        updated_at: branch.updated_at.clone(),
        title_generation,
        parent_id: session.parent_branch_id.clone(),
        parent_session_id: session.parent_session_id.clone(),
        created_by: session.created_by.clone(),
        origin: session.origin.clone(),
        class: session.class.clone(),
        turn_count: session.turn_count,
        notes: session.notes.clone(),
        tracking_issue: session.tracking_issue_id,
        park: legacy_park,
        sort_order: legacy_sort_order,
        protocol: session.protocol.clone(),
        acp_session_id: session.acp_session_id.clone(),
        current_mode: session.current_mode.clone(),
        usage,
        profile: session.profile.clone(),
        profile_revision: session.profile_revision,
        profile_lifetime: session.profile_lifetime,
        doc_artifact,
        policy_strict: session.policy_strict,
        mutation_revision: session.mutation_revision,
        launch_mode: session.launch_mode.clone(),
        mcp_policy,
        resolved_launch,
        placement,
        branch: bv,
    })
}

/// Build the compact [`SessionSummaryView`] for the fleet list and search.
///
/// Unlike [`session_view`], this deliberately does not deserialize launch
/// snapshots, MCP policy, or title-generation state. Large goal text remains
/// available to server-side search through the source `Branch`, but reaches
/// the client only when it requests the session detail endpoint.
pub(crate) async fn session_summary_view(
    db: &Db,
    session: &Session,
    branch: &Branch,
) -> ApiResult<SessionSummaryView> {
    let branch = branch_view(db, branch).await?;
    let github_issue = if let Some(id) = session.tracking_issue_id {
        weaver_core::issue::get(db, id).await?.and_then(|issue| {
            match (issue.github_repo, issue.github_issue) {
                (Some(repo), Some(number)) => Some(weaver_api::GithubIssueRef { repo, number }),
                _ => None,
            }
        })
    } else {
        None
    };
    let usage = if session.protocol == "acp" {
        crate::chat::latest_usage(db, &session.id).await?
    } else {
        None
    };
    let placement = crate::session_layout::placement(db, &session.id).await?;
    Ok(SessionSummaryView {
        id: session.id.clone(),
        status: session.status.clone(),
        protocol: session.protocol.clone(),
        transition: session_transition_view(session),
        github_repo: session.github_repo.clone(),
        github_issue,
        last_activity_at: session_activity_at(session).to_owned(),
        created_at: session.created_at.clone(),
        parent_id: session.parent_branch_id.clone(),
        parent_session_id: session.parent_session_id.clone(),
        created_by: session.created_by.clone(),
        origin: session.origin.clone(),
        class: session.class.clone(),
        tracking_issue: session.tracking_issue_id,
        profile: session.profile.clone(),
        usage,
        placement,
        branch: BranchSummaryView::from(&branch),
    })
}

fn session_activity_at(session: &Session) -> &str {
    session
        .last_activity_at
        .as_deref()
        .unwrap_or(&session.created_at)
}

fn session_transition_view(session: &Session) -> Option<weaver_api::SessionTransitionView> {
    Some(weaver_api::SessionTransitionView {
        kind: session.lifecycle_transition.clone()?,
        step: session.lifecycle_step.clone().unwrap_or_default(),
        started_at: session
            .lifecycle_transition_started_at
            .clone()
            .unwrap_or_default(),
    })
}

/// Resolve a session key (session id, branch id, branch name, or `repo:branch`)
/// to `(Session, Branch)`, as [`session_mod::resolve_key`] does. A 404 only when
/// the key names nothing, or names a branch with no session.
pub(crate) async fn require_session(db: &Db, key: &str) -> ApiResult<(Session, Branch)> {
    session_mod::resolve_key(db, key)
        .await?
        .ok_or_else(|| AppError::not_found("session"))
}

pub(crate) async fn require_branch(db: &Db, key: &str) -> ApiResult<Branch> {
    if let Some(branch) = branch_mod::resolve_key(db, key).await? {
        return Ok(branch);
    }
    if let Some((_, branch)) = session_mod::with_branch(db, key).await? {
        return Ok(branch);
    }
    Err(AppError::not_found("branch"))
}

/// The author of a mutation: the trimmed `by`, or `manual` when absent or
/// all-whitespace (an empty author never reaches the audit trail).
pub(crate) fn author_or_manual(by: Option<&str>) -> String {
    by.map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("manual")
        .to_string()
}

// ---------------------------------------------------------------------------
// Caching middleware
// ---------------------------------------------------------------------------

/// Whether `path` (the `/api`-stripped path) is an embedded-editor proxy route
/// — `/sessions/<id>/ide` or `/sessions/<id>/ide/…` — which must bypass the
/// ETag middleware: buffering code-server's stream to hash it truncates assets
/// past the 16 MB cap. Excludes the small `ide-info` JSON probe, which is fine
/// to ETag. The middleware sees the nest-stripped `/sessions/…` form, but this
/// also strips an optional leading `/api` so the exclusion survives if that
/// layer is ever hoisted to the outer router.
pub(super) fn is_ide_proxy_path(path: &str) -> bool {
    let path = path.strip_prefix("/api").unwrap_or(path);
    let Some(rest) = path.strip_prefix("/sessions/") else {
        return false;
    };
    match rest.split_once('/') {
        Some((_id, after)) => after == "ide" || after.starts_with("ide/"),
        None => false,
    }
}

/// Add `ETag` + `Cache-Control: no-cache` to JSON API GET responses and serve
/// `304 Not Modified` when the client's `If-None-Match` matches.
///
/// Skips non-200 responses, SSE streams, WebSocket upgrades, and the
/// embedded-editor proxy so they pass through untouched.
/// Largest response body buffered to compute an ETag. Anything bigger is served
/// unhashed rather than buffered — see [`api_etag_middleware`].
const ETAG_MAX_BODY_BYTES: u64 = 16 * 1024 * 1024;

async fn api_etag_middleware(request: Request<axum::body::Body>, next: Next) -> Response {
    // The embedded-editor reverse proxy streams arbitrary code-server traffic
    // (assets, its own API, WebSockets). Buffering it to hash an ETag is both
    // wasteful and, past the 16 MB cap below, corrupting — so skip it entirely.
    if is_ide_proxy_path(request.uri().path()) {
        return next.run(request).await;
    }
    let if_none_match = request.headers().get(header::IF_NONE_MATCH).cloned();
    let response = next.run(request).await;

    if response.status() != StatusCode::OK {
        return response;
    }
    // Skip streaming responses (SSE, WebSocket upgrades).
    if let Some(ct) = response.headers().get(header::CONTENT_TYPE) {
        if ct.as_bytes().starts_with(b"text/event-stream") {
            return response;
        }
    }
    if response.headers().contains_key(header::UPGRADE) {
        return response;
    }

    let (mut parts, body) = response.into_parts();
    // An ETag is an optimization; buffering to compute one must never be able to
    // damage the response. A body whose known length is over the cap streams
    // straight through unhashed — a long agent transcript is exactly the payload
    // that outgrows this, and silently serving it as an empty 200 renders as a
    // blank conversation with no error anywhere.
    if body
        .size_hint()
        .exact()
        .is_some_and(|len| len > ETAG_MAX_BODY_BYTES)
    {
        return Response::from_parts(parts, body);
    }
    let bytes = match axum::body::to_bytes(body, ETAG_MAX_BODY_BYTES as usize).await {
        Ok(b) => b,
        // Unknown-length body that outgrew the cap. `to_bytes` has already
        // consumed it, so it cannot be forwarded — fail loudly instead of
        // handing the client a truncated success.
        Err(_) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": "response too large to serve" })),
            )
                .into_response()
        }
    };

    let mut hasher = DefaultHasher::new();
    bytes.hash(&mut hasher);
    let etag = format!("\"loom-{:016x}\"", hasher.finish());
    let etag_val: axum::http::HeaderValue = etag.parse().unwrap();

    parts.headers.insert(header::ETAG, etag_val.clone());
    parts
        .headers
        .entry(header::CACHE_CONTROL)
        .or_insert_with(|| "no-cache".parse().unwrap());

    if if_none_match.is_some_and(|v| v == etag_val) {
        parts.status = StatusCode::NOT_MODIFIED;
        return Response::from_parts(parts, axum::body::Body::empty());
    }

    Response::from_parts(parts, axum::body::Body::from(bytes))
}

/// Set `Cache-Control` on static asset responses:
/// - Content-hashed assets (filename contains an 8-hex-char segment, e.g.
///   `app.a1b2c3d4.js`) get `max-age=31536000, immutable` — the hash guarantees
///   the content never changes for that URL.
/// - Everything else (`index.html`, icons, etc.) gets `no-store`. In particular,
///   the SPA shell must never 304 against a rapid rebuild and keep pointing at
///   an obsolete JS/CSS hash.
async fn static_cache_middleware(request: Request<axum::body::Body>, next: Next) -> Response {
    let path = request.uri().path().to_owned();
    let response = next.run(request).await;

    // API responses have their own ETag/no-cache policy. This layer is mounted
    // on the whole application router, so leave that policy intact.
    if path == "/api"
        || path.starts_with("/api/")
        || !matches!(response.status(), StatusCode::OK | StatusCode::NOT_MODIFIED)
    {
        return response;
    }

    let cache_control = if is_immutable_asset(&path) {
        "max-age=31536000, immutable"
    } else {
        "no-store, max-age=0"
    };

    let (mut parts, body) = response.into_parts();
    parts
        .headers
        .insert(header::CACHE_CONTROL, cache_control.parse().unwrap());
    Response::from_parts(parts, body)
}

/// True for content-hashed static assets produced by rspack.
/// Matches filenames like `app.a1b2c3d4.js` — any path component that is
/// exactly 8 lowercase hex characters surrounded by dots.
fn is_immutable_asset(path: &str) -> bool {
    let filename = path.rsplit('/').next().unwrap_or("");
    filename
        .split('.')
        .any(|seg| seg.len() == 8 && seg.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// Outermost middleware: open a per-request tracing span carrying the method and
/// path, so *every* log line emitted while the request is handled — an auth
/// rejection, a validation `warn`, an internal `error` — is tagged with which
/// request produced it. Without it a bare `authentication required status=401`
/// tells an operator nothing about *what* was being accessed. The span's fields
/// are folded into each line by [`crate::logs::CaptureLayer`].
async fn request_context_span(request: Request<axum::body::Body>, next: Next) -> Response {
    let span = tracing::info_span!(
        "http",
        method = %request.method(),
        path = %request.uri().path(),
    );
    let is_api = request.uri().path().starts_with("/api/");
    async move {
        let start = Instant::now();
        let response = next.run(request).await;
        let elapsed = start.elapsed();
        if is_api && elapsed >= Duration::from_millis(500) {
            tracing::warn!(
                status = response.status().as_u16(),
                elapsed_ms = elapsed.as_millis(),
                "slow API request"
            );
        }
        response
    }
    .instrument(span)
    .await
}

// ---------------------------------------------------------------------------
// Router
// ---------------------------------------------------------------------------

fn static_dir() -> PathBuf {
    if let Ok(p) = std::env::var("WEAVER_STATIC_DIR") {
        return PathBuf::from(p);
    }
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("static")
        .join("dist")
}

const BROWSER_API_PATHS: &[&str] = &[
    "/api/auth/me",
    "/api/sessions/launch",
    "/api/sessions/get",
    "/api/sessions/url",
    "/api/sessions/chat",
    "/api/sessions/chat/stream",
    "/api/sessions/prompt/create",
    "/api/sessions/interrupt",
    "/api/sessions/recover",
    "/api/sessions/permissions/answer",
];

fn browser_origin_allowed(configured: &str, origin: &HeaderValue) -> bool {
    let Ok(origin) = origin.to_str() else {
        return false;
    };
    configured
        .split(',')
        .map(str::trim)
        .filter(|candidate| !candidate.is_empty())
        .any(|candidate| candidate == origin && browser_origin_is_safe(candidate))
}

fn browser_origin_is_safe(origin: &str) -> bool {
    let Ok(parsed) = reqwest::Url::parse(origin) else {
        return false;
    };
    if parsed.origin().ascii_serialization() != origin
        || parsed.path() != "/"
        || parsed.query().is_some()
        || parsed.fragment().is_some()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
    {
        return false;
    }
    match parsed.scheme() {
        "https" => true,
        "http" => {
            parsed.port().is_some()
                && matches!(parsed.host_str(), Some("127.0.0.1" | "[::1]" | "::1"))
        }
        _ => false,
    }
}

fn browser_request_headers_allowed(value: Option<&HeaderValue>) -> bool {
    value.is_none_or(|value| {
        value.to_str().is_ok_and(|headers| {
            headers
                .split(',')
                .map(str::trim)
                .all(|name| name.eq_ignore_ascii_case("content-type"))
        })
    })
}

fn add_browser_cors_headers(response: &mut Response, origin: HeaderValue, preflight: bool) {
    response
        .headers_mut()
        .insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin);
    response.headers_mut().insert(
        header::ACCESS_CONTROL_ALLOW_CREDENTIALS,
        HeaderValue::from_static("true"),
    );
    response
        .headers_mut()
        .append(header::VARY, HeaderValue::from_static("Origin"));
    if preflight {
        response.headers_mut().insert(
            header::ACCESS_CONTROL_ALLOW_METHODS,
            HeaderValue::from_static("GET, POST"),
        );
        response.headers_mut().insert(
            header::ACCESS_CONTROL_ALLOW_HEADERS,
            HeaderValue::from_static("Content-Type"),
        );
    }
}

async fn browser_cors(State(state): State<AppState>, request: Request, next: Next) -> Response {
    if !BROWSER_API_PATHS.contains(&request.uri().path()) {
        return next.run(request).await;
    }
    let Some(origin) = request.headers().get(header::ORIGIN).cloned() else {
        return next.run(request).await;
    };
    let configured = config::get(&state.db, "browser.allowed_origins")
        .await
        .unwrap_or_default();
    if !browser_origin_allowed(&configured, &origin) {
        return next.run(request).await;
    }
    if request.method() == Method::OPTIONS {
        let requested_method = request
            .headers()
            .get(header::ACCESS_CONTROL_REQUEST_METHOD)
            .and_then(|value| value.to_str().ok());
        let requested_headers = request
            .headers()
            .get(header::ACCESS_CONTROL_REQUEST_HEADERS);
        if !matches!(requested_method, Some("GET" | "POST"))
            || !browser_request_headers_allowed(requested_headers)
        {
            return next.run(request).await;
        }
        let mut response = StatusCode::NO_CONTENT.into_response();
        add_browser_cors_headers(&mut response, origin, true);
        return response;
    }
    if request.method() != Method::GET && request.method() != Method::POST {
        return next.run(request).await;
    }
    let mut response = next.run(request).await;
    add_browser_cors_headers(&mut response, origin, false);
    response
}

fn registered_api_router() -> Router<AppState> {
    // Declarations and handlers must be the same set, and the moment to find
    // out is boot — not the first request to a descriptor nothing serves.
    operations::assert_registry_is_complete();
    let router = operations::mount(Router::new());
    // The non-JSON half of the same registry: SSE feeds and terminal
    // websockets, mounted at their derived paths off the same declarations.
    let router = encodings::mount(router);
    // The IDE proxy: the one hand-mounted route among the authenticated ones.
    // It forwards an arbitrary sub-path into a container and streams back
    // whatever comes out — it has no operation declaration and will not get one.
    router
        .route("/sessions/{id}/ide", axum::routing::any(crate::ide::proxy))
        .route("/sessions/{id}/ide/", axum::routing::any(crate::ide::proxy))
        .route(
            "/sessions/{id}/ide/{*rest}",
            axum::routing::any(crate::ide::proxy),
        )
        // Registry discovery. Operations describing operations would be
        // circular, so these four stay routes.
        .route("/meta", get(api_meta))
        .route("/operations", get(list_operations))
        .route("/operations/{id}", get(get_operation))
        .route("/openapi.json", get(openapi))
}

/// The unauthenticated route table.
///
/// Split out from [`router`] so the whole route table can be built — and
/// therefore checked for overlapping routes — without a database. See the
/// tests below.
fn public_api_router() -> Router<AppState> {
    // Public routes: the liveness probe and the login flow itself. No
    // middleware — these must work for an unauthenticated caller, since they are
    // how one *becomes* authenticated.
    Router::new()
        // `/health` remains the compatibility liveness probe. `/health/live`
        // names it explicitly; readiness checks DB + migration state.
        .route("/health", get(liveness))
        .route("/health/live", get(liveness))
        .route("/ready", get(readiness))
        .route("/health/ready", get(readiness))
        // The three `io = Session` operations. They are declared, authorized and
        // dispatched like any other; they mount here because their response must
        // carry a `Set-Cookie`, which the generic dispatcher cannot emit. The
        // path is the one their id derives, so this is the same route either way.
        .route("/auth/login", post(auth_login))
        .route("/auth/logout", post(auth_logout))
        .route("/auth/federate", post(federate))
        // Browser OAuth: a 303 and a cookie, never a JSON body.
        .route("/auth/github/login", get(github_login))
        .route("/auth/github/callback", get(github_callback))
        // The inbound GitHub webhook. Deliberately OUTSIDE `require_auth`: it is
        // authenticated cryptographically by the HMAC signature it carries, not
        // by a loom principal. The handler is the untrusted-input boundary.
        .route("/github/webhook", post(github_webhook))
}

/// The authenticated route table: every registered operation plus the
/// hand-written routes that are not operations yet.
///
/// Takes no state for the same reason [`public_api_router`] does not — building
/// it is how route overlaps are detected, and that must not need a database.
fn protected_api_router() -> Router<AppState> {
    // Every endpoint here requires an authenticated principal — a bearer token, a
    // session cookie, or a trusted-loopback request — gated by `require_auth`.
    //
    // There is nothing to add to this function. Adding an endpoint means
    // declaring an operation in `weaver-api` and binding it with
    // `register::<O>(handler)`; the route follows from the id.
    registered_api_router()
}

/// Routes outside `/api`, each a transport or a protocol endpoint whose shape a
/// standard fixes rather than an operation.
///
/// Built without state for the same reason as [`public_api_router`]: the
/// route-overlap test constructs it.
fn root_router() -> Router<AppState> {
    Router::new()
        // Conventional root scrape endpoint. The public edge may block it
        // while a same-host metrics agent scrapes the loopback listener.
        .route("/metrics", get(metrics))
        // The remote MCP endpoint (Streamable HTTP) and the OAuth 2.1
        // authorization server that issues its credentials. MCP clients find
        // them at these fixed, root-level paths, and each authenticates on its
        // own terms — a bearer token, the login cookie plus consent, or client
        // credentials — so they sit outside `require_auth`. All answer 404
        // unless `connector.enabled` is on.
        .route(oauth::MCP_PATH, post(mcp::post_mcp))
        .route(
            "/.well-known/oauth-protected-resource",
            get(oauth::protected_resource),
        )
        .route(
            oauth::PROTECTED_RESOURCE_METADATA_PATH,
            get(oauth::protected_resource),
        )
        .route(
            "/.well-known/oauth-authorization-server",
            get(oauth::authorization_server),
        )
        .route(
            oauth::AUTHORIZE_PATH,
            get(oauth::authorize).post(oauth::decide),
        )
        .route(oauth::TOKEN_PATH, post(oauth::token))
}

pub fn router(state: AppState) -> Router {
    let protected = protected_api_router()
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            require_auth,
        ))
        // Scratch uploads can carry images / logs; lift the default 2 MB cap.
        .layer(DefaultBodyLimit::max(64 * 1024 * 1024));

    let api = public_api_router()
        .merge(protected)
        // ETag/304 short-circuit for cacheable GETs — applied across the whole
        // HTTP API (public + protected) before the state is sealed in.
        .layer(axum::middleware::from_fn(api_etag_middleware))
        .with_state(state.clone());

    let index = static_dir().join("index.html");
    root_router()
        .nest("/api", api)
        .fallback_service(ServeDir::new(static_dir()).fallback(ServeFile::new(index)))
        .layer(axum::middleware::from_fn(static_cache_middleware))
        .layer(CompressionLayer::new())
        // Preserve Loom's existing non-credentialed wildcard CORS behavior.
        // The outer browser_cors layer replaces those headers with an exact
        // origin only for the explicitly configured embedding surface.
        .layer(CorsLayer::permissive())
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            browser_cors,
        ))
        // Outermost, so it wraps auth and every other layer: tag each request's log
        // lines with its method + path (see `request_context_span`).
        .layer(axum::middleware::from_fn(request_context_span))
        .with_state(state)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn internal_error_separates_user_message_from_operator_context() {
        let error = AppError::internal(
            "Could not finish archiving session abc. Retry in a moment.",
            anyhow::anyhow!("docker removal failed"),
        );

        assert_eq!(error.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(
            error.message(),
            "Could not finish archiving session abc. Retry in a moment."
        );
        assert!(error
            .source_chain
            .as_deref()
            .unwrap()
            .contains("docker removal failed"));
    }

    #[test]
    fn embedded_browser_origins_require_https_or_loopback_http() {
        for origin in [
            "https://marina.example",
            "https://marina.example:8443",
            "http://127.0.0.1:8080",
            "http://[::1]:8080",
        ] {
            assert!(browser_origin_is_safe(origin), "{origin}");
        }
        for origin in [
            "null",
            "*",
            "http://marina.example",
            "https://marina.example/",
            "https://marina.example/path",
            "https://user@marina.example",
        ] {
            assert!(!browser_origin_is_safe(origin), "{origin}");
        }
    }

    #[test]
    fn is_immutable_asset_matches_rspack_content_hashed_files() {
        assert!(is_immutable_asset("/app.a1b2c3d4.js"));
        assert!(is_immutable_asset("/chunk.00ff1234.js"));
        assert!(is_immutable_asset("/styles.deadbeef.css"));
    }

    #[test]
    fn is_immutable_asset_rejects_non_hashed_paths() {
        assert!(!is_immutable_asset("/index.html"));
        assert!(!is_immutable_asset("/app.js"));
        assert!(!is_immutable_asset("/favicon.ico"));
        // Hash segment must be exactly 8 hex chars.
        assert!(!is_immutable_asset("/app.abc.js"));
        assert!(!is_immutable_asset("/app.abc123def.js")); // 9 chars
    }

    #[test]
    fn is_ide_proxy_path_matches_proxy_and_subpaths_in_both_forms() {
        // Nest-stripped form (what the middleware actually sees) …
        assert!(is_ide_proxy_path("/sessions/abc/ide"));
        assert!(is_ide_proxy_path("/sessions/abc/ide/"));
        assert!(is_ide_proxy_path("/sessions/abc/ide/static/out/main.js"));
        // … and the `/api`-prefixed form, in case the layer ever moves outward.
        assert!(is_ide_proxy_path("/api/sessions/abc/ide"));
        assert!(is_ide_proxy_path(
            "/api/sessions/abc/ide/static/out/main.js"
        ));
    }

    #[test]
    fn is_ide_proxy_path_rejects_siblings_and_non_ide_routes() {
        // `ide-info` is JSON that *should* be ETagged — not the proxy.
        assert!(!is_ide_proxy_path("/sessions/abc/ide-info"));
        assert!(!is_ide_proxy_path("/api/sessions/abc/ide-info"));
        assert!(!is_ide_proxy_path("/sessions/abc/log"));
        assert!(!is_ide_proxy_path("/sessions/abc"));
        assert!(!is_ide_proxy_path("/sessions"));
        assert!(!is_ide_proxy_path("/repos/issues"));
    }
}

#[cfg(test)]
mod route_table_tests {
    /// The whole route table builds.
    ///
    /// axum panics at `.route()` when two handlers claim the same method and
    /// path, so *constructing* the router is the check — and it covers every
    /// overlap, including a hand-mounted route that happens to equal an
    /// operation's derived route, which a hand-maintained route list would miss.
    #[test]
    fn the_route_table_has_no_overlapping_routes() {
        let _ = super::public_api_router();
        let _ = super::protected_api_router();
        // The merge is where a public route can collide with a protected one.
        let _ = super::public_api_router().merge(super::protected_api_router());
        let _ = super::root_router();
    }
}
