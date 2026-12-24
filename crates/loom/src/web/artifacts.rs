use std::collections::HashMap;

use axum::{
    http::{header, HeaderValue},
    response::{IntoResponse, Response},
};
use base64::Engine as _;
use serde_json::json;
use weaver_api::operations::artifacts::{
    archive, delete, get, history, list, raw, restore, threads, url, write,
};
use weaver_api::{
    AnchorDto, ArtifactMeta, ArtifactRefs, ArtifactVersion, ArtifactView, CommentDto,
    IssueRefStatus, SessionUrlView, ThreadDto,
};
use weaver_core::artifact::{self, Artifact};
use weaver_core::branch as branch_mod;
use weaver_core::branch::Branch;
use weaver_core::discussion;

use crate::db::Db;
use crate::events;

use super::operations::{register, Bound, OperationContext};
use super::require_branch;
use super::{ApiResult, AppError, AppState};

// ---------------------------------------------------------------------------
// Artifacts — named, versioned documents stored in weaver.db. The GET resolves
// the content's references against the repo's issues (via smartdoc) and
// returns the resolved reference map alongside, so the SPA chips and
// `loom artifacts get` render the same join. Structure in the doc, state in
// the DB. See docs/artifacts.md.
// ---------------------------------------------------------------------------

const MAX_ARTIFACT_IMAGE_BYTES: usize = 10 * 1024 * 1024;

/// The branch-scoped artifact that carries the session goal. It is the session's
/// charter — restart, handoff, and summary read it — so it is never a document a
/// session may retire.
const GOAL_ARTIFACT: &str = "goal";

/// Pull a standalone image data URI out of artifact content: the explicit
/// `image` kind stores it directly, the markdown fallback covers artifacts
/// under the older envelope. Kind is current metadata, not versioned, so this
/// also covers old revisions after a kind change.
fn artifact_image_uri(content: &str) -> Option<&str> {
    let content = content.trim();
    if content.starts_with("data:image/") {
        return Some(content);
    }
    if !content.starts_with("![") || !content.ends_with(')') {
        return None;
    }
    let start = content.rfind("](data:image/")? + 2;
    Some(&content[start..content.len() - 1])
}

/// Decode the bounded image data-URI formats accepted by `loom artifacts
/// write`. The MIME whitelist prevents a caller from using an artifact as an
/// arbitrary same-origin response.
fn decode_artifact_image(content: &str) -> Option<(&'static str, Vec<u8>)> {
    let uri = artifact_image_uri(content)?;
    let (metadata, payload) = uri.strip_prefix("data:")?.split_once(',')?;
    let mime = metadata.strip_suffix(";base64")?;
    let mime = match mime {
        "image/png" => "image/png",
        "image/jpeg" => "image/jpeg",
        "image/gif" => "image/gif",
        "image/webp" => "image/webp",
        "image/svg+xml" => "image/svg+xml",
        "image/avif" => "image/avif",
        "image/bmp" => "image/bmp",
        "image/x-icon" => "image/x-icon",
        _ => return None,
    };
    // Refuse an oversized encoded payload before allocating its decoded form.
    let max_encoded = MAX_ARTIFACT_IMAGE_BYTES.div_ceil(3) * 4;
    if payload.len() > max_encoded {
        return None;
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(payload)
        .ok()?;
    (bytes.len() <= MAX_ARTIFACT_IMAGE_BYTES).then_some((mime, bytes))
}

/// The JSON metadata for an artifact envelope.
pub(super) fn artifact_meta(a: &Artifact) -> ArtifactMeta {
    ArtifactMeta {
        id: a.id,
        name: a.name.clone(),
        kind: a.kind.clone(),
        title: a.title.clone(),
        branch_id: a.branch_id.clone(),
        rev: a.rev,
        archived_at: a.archived_at.clone(),
        created_at: a.created_at.clone(),
        updated_at: a.updated_at.clone(),
    }
}

/// Resolve an artifact's content references to their live status, as
/// [`ArtifactRefs`]. Probes each `#N` against the repo's issues and joins via
/// [`smartdoc::project`]; an unresolved reference is omitted from the map.
async fn project_artifact_refs(db: &Db, repo_root: &str, content: &str) -> ArtifactRefs {
    let doc = smartdoc::parse(content);
    // Probe each distinct reference against weaver-core. Best-effort: a probe
    // miss (unknown issue, wrong repo, read error) leaves that ref absent from
    // the status map, which `project` renders as a muted, non-existent chip.
    let mut status: HashMap<smartdoc::Ref, smartdoc::RefStatus> = HashMap::new();
    for r in smartdoc::refs(&doc) {
        if let smartdoc::Ref::Issue(n) = &r {
            if let Ok(Some(issue)) = weaver_core::issue::get(db, *n as i64).await {
                if issue.repo_root == repo_root {
                    status.insert(
                        r.clone(),
                        smartdoc::RefStatus {
                            exists: true,
                            title: issue.title,
                            status: issue.status,
                            claimed_branch: issue.claimed_branch,
                        },
                    );
                }
            }
        }
    }
    // Join, then build the map of resolved issue refs, keyed by id.
    let mut refs = ArtifactRefs::default();
    for pr in smartdoc::project(&doc, &status).refs {
        if let smartdoc::Ref::Issue(n) = pr.reference {
            if pr.status.exists {
                refs.issues.insert(
                    n.to_string(),
                    IssueRefStatus {
                        id: n as i64,
                        title: pr.status.title,
                        status: pr.status.status,
                        claimed_branch: pr.status.claimed_branch,
                    },
                );
            }
        }
    }
    refs
}

/// Build the full [`ArtifactView`] for an artifact at a given revision (default
/// latest): envelope, content, version list, and the resolved reference map.
///
/// `branch_id` is the caller's branch, used only to name the branch copy that
/// shadows a repo-shared artifact — the read resolution itself already happened
/// before this is called.
async fn artifact_view(
    db: &Db,
    repo_root: &str,
    branch_id: &str,
    a: &Artifact,
    rev: Option<i64>,
) -> ApiResult<ArtifactView> {
    let version = match rev {
        Some(r) => artifact::version(db, a.id, r).await?,
        None => artifact::latest_version(db, a.id).await?,
    }
    .ok_or_else(|| AppError::not_found("artifact revision"))?;
    let versions = artifact::history(db, a.id)
        .await?
        .into_iter()
        .map(|v| weaver_api::ArtifactVersion {
            rev: v.rev,
            author: v.author,
            created_at: v.created_at,
        })
        .collect();
    let refs = project_artifact_refs(db, repo_root, &version.content).await;
    // Only the repo-shared scope can be hidden: a branch copy of the same name
    // is what every branch read resolves instead.
    let shadowed_by = match a.branch_id {
        None => artifact::get_scoped(db, repo_root, branch_id, &a.name)
            .await?
            .map(|s| artifact_meta(&s)),
        Some(_) => None,
    };
    Ok(ArtifactView {
        meta: artifact_meta(a),
        content: version.content,
        versions,
        refs,
        shadowed_by,
    })
}

/// `artifacts.raw` — an image artifact's decoded bytes for an `<img src>`.
///
/// Markdown documents can use `![alt](artifact:<name>)`; the renderer maps that
/// source to this route, so the browser depends only on loom's artifact store
/// and never on an agent-local path. `?rev=N` pins an older image revision;
/// omitted means latest.
///
/// Mounted by hand in [`super::encodings`] because `Io::Download` answers with
/// bytes and a content type rather than a JSON envelope. Authorization is not
/// hand-written: the caller there runs the same `authorized` path every JSON
/// operation does, and what is left for this function is the bytes.
pub(super) async fn raw_artifact_bytes(st: &AppState, input: &raw::Input) -> ApiResult<Response> {
    let branch = require_branch(&st.db, &input.branch).await?;
    let a = artifact::get(&st.db, &branch.repo_root, &branch.id, &input.name)
        .await?
        .ok_or_else(|| AppError::not_found("artifact"))?;
    let version = match input.rev {
        Some(rev) => artifact::version(&st.db, a.id, rev).await?,
        None => artifact::latest_version(&st.db, a.id).await?,
    }
    .ok_or_else(|| AppError::not_found("artifact revision"))?;
    let (mime, bytes) = decode_artifact_image(&version.content)
        .ok_or_else(|| AppError::bad_request("artifact is not a valid image"))?;

    let mut response = bytes.into_response();
    response
        .headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static(mime));
    response.headers_mut().insert(
        header::CONTENT_DISPOSITION,
        HeaderValue::from_static("inline"),
    );
    response.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    Ok(response)
}

// ---------------------------------------------------------------------------
// Operation registry — `artifacts.*` and `artifacts.threads.*`, bound onto
// `weaver_api::operations::artifacts`. `branch` resolves to a branch id, a
// branch name, or an active session's branch, and authorization happens once,
// centrally, in `web/operations.rs`. `write` creates the artifact if absent,
// with authorship derived from the credential (`user` for a human, `agent`
// for a session) rather than the body. Thread operations duplicate the small
// mapping/resolution helpers in `web/discussion.rs` instead of reaching into
// that sibling module's private items; the domain calls
// (`weaver_core::discussion`) are the same.
// ---------------------------------------------------------------------------

pub(super) fn bound_operations() -> Vec<Bound> {
    vec![
        register::<list::Op, _, _>(list_operation),
        register::<get::Op, _, _>(get_operation),
        register::<write::Op, _, _>(write_operation),
        register::<archive::Op, _, _>(archive_operation),
        register::<restore::Op, _, _>(restore_operation),
        register::<delete::Op, _, _>(delete_operation),
        register::<history::Op, _, _>(history_operation),
        register::<threads::list::Op, _, _>(threads_list_operation),
        register::<threads::comment::Op, _, _>(threads_comment_operation),
        register::<threads::resolve::Op, _, _>(threads_resolve_operation),
        register::<url::Op, _, _>(url_operation),
    ]
}

async fn list_operation(context: OperationContext, input: list::Input) -> ApiResult<list::Output> {
    let st = context.state;
    let branch = require_branch(&st.db, &input.branch).await?;
    let artifacts = if input.repo {
        artifact::list_for_repo(&st.db, &branch.repo_root, input.all).await?
    } else {
        artifact::list_for_session(&st.db, &branch.repo_root, &branch.id, input.all).await?
    };
    Ok(artifacts.iter().map(artifact_meta).collect())
}

/// `artifacts.get`. Returns the envelope, content, version list, and resolved
/// reference map (issue chips) via [`artifact_view`].
async fn get_operation(context: OperationContext, input: get::Input) -> ApiResult<get::Output> {
    let st = context.state;
    let branch = require_branch(&st.db, &input.branch).await?;
    let a = if input.repo {
        artifact::get_shared(&st.db, &branch.repo_root, &input.name).await?
    } else {
        artifact::get(&st.db, &branch.repo_root, &branch.id, &input.name).await?
    }
    .ok_or_else(|| AppError::not_found("artifact"))?;
    artifact_view(&st.db, &branch.repo_root, &branch.id, &a, input.rev).await
}

/// `artifacts.write` — unified operation for session-scoped and branch-scoped writes.
///
/// `content` is an ordinary string field in the request body (see `write.rs`);
/// the `#[operand(from_file)]` attribute is a CLI-only convenience over the
/// same JSON body and has no effect here.
async fn write_operation(
    context: OperationContext,
    input: write::Input,
) -> ApiResult<write::Output> {
    let st = context.state.clone();
    let branch = require_branch(&st.db, &input.branch).await?;
    let existing = if input.repo {
        artifact::get_shared(&st.db, &branch.repo_root, &input.name).await?
    } else {
        artifact::get(&st.db, &branch.repo_root, &branch.id, &input.name).await?
    };
    // Archive is a state, not a filter: writing to a retired document has to go
    // through `artifacts.restore` first, so a stray write cannot quietly put it
    // back in front of every session in the repo.
    if let Some(a) = existing.as_ref().filter(|a| a.archived_at.is_some()) {
        return Err(AppError::conflict(format!(
            "artifact '{}' is archived — restore it with `loom artifacts restore {}`",
            a.name, a.name
        ))
        .with_fields(json!({ "artifact": a.id, "rev": a.rev })));
    }
    // Optimistic-concurrency guard: this checks business state (a concurrent write),
    // which authorize() has no way to express.
    if let Some(base_rev) = input.base_rev {
        let latest = existing.as_ref().map_or(0, |a| a.rev);
        if base_rev != latest {
            return Err(AppError::conflict("stale").with_fields(json!({ "latest": latest })));
        }
    }
    let title = input
        .title
        .clone()
        .or_else(|| existing.as_ref().map(|a| a.title.clone()))
        .unwrap_or_default();
    let author = if context.principal.is_human() {
        "user"
    } else {
        "agent"
    };
    // `repo: true` writes the repo-shared scope explicitly; otherwise write
    // into the scope the name already resolves to — the caller's own branch
    // copy, else the repo-shared one (a shared artifact edited from a branch
    // writes a new shared revision, not a branch copy), defaulting to this
    // branch's own scope for a brand-new name. `existing` was resolved the same
    // way a read resolves it, so the write always lands on the document the
    // caller was looking at; a branch copy of a shared name is never minted by
    // accident.
    let scope: Option<String> = if input.repo {
        None
    } else {
        match existing.as_ref() {
            Some(a) => a.branch_id.clone(),
            None => Some(branch.id.clone()),
        }
    };
    // Omitting `kind` keeps whatever the artifact already is; only a new
    // artifact falls back to markdown.
    let kind = input
        .kind
        .clone()
        .or_else(|| existing.as_ref().map(|a| a.kind.clone()))
        .unwrap_or_else(|| "markdown".to_string());
    let a = artifact::write(
        &st.db,
        &artifact::NewRevision {
            repo_root: &branch.repo_root,
            branch_id: scope.as_deref(),
            name: &input.name,
            kind: &kind,
            title: &title,
            content: &input.content,
            author,
        },
    )
    .await?;
    // `goal` is the canonical goal artifact — keep the denormalized
    // `branches.goal` cache column in sync with what was just written.
    if a.name == "goal" {
        branch_mod::sync_goal_cache(&st.db, &branch.id).await?;
    }
    if existing.is_none() {
        tracing::info!(artifact = %a.name, rev = a.rev, "artifact created");
    } else {
        tracing::info!(artifact = %a.name, rev = a.rev, "artifact updated");
    }
    events::record(
        &st.db,
        &st.bus,
        &branch.id,
        "artifact_written",
        json!({ "name": a.name, "rev": a.rev, "title": a.title }),
    )
    .await
    .ok();
    if author == "user" && a.branch_id.as_deref() == Some(branch.id.as_str()) {
        // The revision is saved; a failed message must not fail the write.
        if let Err(error) = tell_agent_of_doc_edit(&st, &branch.id, &a).await {
            tracing::warn!(artifact = %a.name, rev = a.rev, %error, "doc edit message failed");
        }
    }
    // A wired thread's status card links the session's documents — refresh it so
    // a new doc appears there without waiting for a status write.
    crate::slack::spawn_status_mirrors(st.clone(), branch.id.clone());
    artifact_view(&st.db, &branch.repo_root, &branch.id, &a, None).await
}

/// A person's revision of a session's doc (the artifact its profile names as
/// `doc_artifact`) goes to the agent as a message that it takes when it next
/// waits. The agent's own revisions never do.
async fn tell_agent_of_doc_edit(
    st: &AppState,
    branch_id: &str,
    a: &Artifact,
) -> anyhow::Result<()> {
    let Some(session) = crate::session::active_for_branch(&st.db, branch_id).await? else {
        return Ok(());
    };
    // Only an ACP session has an inbox that holds the message until it waits.
    if session.protocol != "acp" {
        return Ok(());
    }
    let Some(profile) = crate::profile::get_including_retired(&st.db, &session.profile).await?
    else {
        return Ok(());
    };
    if profile.doc_artifact.is_empty() || profile.doc_artifact != a.name {
        return Ok(());
    }
    crate::conversation_inbox::enqueue_doc_edit(&st.db, &session.id, &a.name, a.rev).await?;
    if let Some(handle) = st.acp.get(&session.id) {
        if let Err(error) = handle.notify_queue().await {
            tracing::debug!(session = %session.id, %error, "doc edit queued; wake deferred");
        }
    }
    Ok(())
}

async fn delete_operation(
    context: OperationContext,
    input: delete::Input,
) -> ApiResult<delete::Output> {
    let st = context.state;
    let branch = require_branch(&st.db, &input.branch).await?;
    let a = if input.repo {
        artifact::get_shared(&st.db, &branch.repo_root, &input.name).await?
    } else {
        artifact::get(&st.db, &branch.repo_root, &branch.id, &input.name).await?
    }
    .ok_or_else(|| AppError::not_found("artifact"))?;
    discussion::delete_for_artifact(&st.db, a.id).await?;
    artifact::delete(&st.db, a.id).await?;
    tracing::info!(artifact = %a.name, "artifact deleted");
    events::record(
        &st.db,
        &st.bus,
        &branch.id,
        "artifact_deleted",
        json!({ "name": a.name, "branch_id": a.branch_id }),
    )
    .await
    .ok();
    // A wired thread's status card lists the session's documents — refresh it so
    // a deleted doc stops appearing there.
    crate::slack::spawn_status_mirrors(st.clone(), branch.id.clone());
    Ok(weaver_api::ArtifactDeleteResult {
        deleted: true,
        name: a.name,
    })
}

/// Shared body for `artifacts.archive` / `artifacts.restore`: resolve the row
/// (branch-scoped first, then shared, as `get` does), flip its archive flag, and
/// project the refreshed view.
async fn set_archived_operation(
    st: AppState,
    branch: &Branch,
    name: &str,
    repo: bool,
    archived: bool,
) -> ApiResult<ArtifactView> {
    if name == GOAL_ARTIFACT {
        return Err(AppError::bad_request(
            "the goal artifact cannot be archived — it is this session's charter",
        ));
    }
    let a = if repo {
        artifact::get_shared(&st.db, &branch.repo_root, name).await?
    } else {
        artifact::get(&st.db, &branch.repo_root, &branch.id, name).await?
    }
    .ok_or_else(|| AppError::not_found("artifact"))?;
    let a = artifact::set_archived(&st.db, a.id, archived)
        .await?
        .ok_or_else(|| AppError::not_found("artifact"))?;
    let kind = if archived {
        "artifact_archived"
    } else {
        "artifact_restored"
    };
    tracing::info!(artifact = %a.name, archived, "artifact archive state changed");
    events::record(
        &st.db,
        &st.bus,
        &branch.id,
        kind,
        json!({ "name": a.name, "branch_id": a.branch_id }),
    )
    .await
    .ok();
    // A wired thread's status card lists the session's documents — refresh it so
    // a retired doc drops off and a restored one comes back.
    crate::slack::spawn_status_mirrors(st.clone(), branch.id.clone());
    artifact_view(&st.db, &branch.repo_root, &branch.id, &a, None).await
}

async fn archive_operation(
    context: OperationContext,
    input: archive::Input,
) -> ApiResult<archive::Output> {
    let st = context.state;
    let branch = require_branch(&st.db, &input.branch).await?;
    set_archived_operation(st, &branch, &input.name, input.repo, true).await
}

async fn restore_operation(
    context: OperationContext,
    input: restore::Input,
) -> ApiResult<restore::Output> {
    let st = context.state;
    let branch = require_branch(&st.db, &input.branch).await?;
    set_archived_operation(st, &branch, &input.name, input.repo, false).await
}

/// `artifacts.history` — standalone version list query for a caller that wants
/// versions without re-fetching the latest content.
async fn history_operation(
    context: OperationContext,
    input: history::Input,
) -> ApiResult<history::Output> {
    let st = context.state;
    let branch = require_branch(&st.db, &input.branch).await?;
    let a = if input.repo {
        artifact::get_shared(&st.db, &branch.repo_root, &input.name).await?
    } else {
        artifact::get(&st.db, &branch.repo_root, &branch.id, &input.name).await?
    }
    .ok_or_else(|| AppError::not_found("artifact"))?;
    let versions = artifact::history(&st.db, a.id)
        .await?
        .into_iter()
        .map(|v| ArtifactVersion {
            rev: v.rev,
            author: v.author,
            created_at: v.created_at,
        })
        .collect();
    Ok(versions)
}

/// Map a domain [`discussion::Thread`] to its [`ThreadDto`] response.
/// Duplicated from the private `thread_dto` in `web/discussion.rs`, which
/// isn't visible to a sibling module.
fn thread_dto(t: &discussion::Thread) -> ThreadDto {
    ThreadDto {
        id: t.id,
        base_rev: t.base_rev,
        anchor: AnchorDto {
            quote: t.anchor_quote.clone(),
            prefix: t.anchor_prefix.clone(),
            suffix: t.anchor_suffix.clone(),
        },
        status: t.status.clone(),
        created_at: t.created_at.clone(),
        resolved_at: t.resolved_at.clone(),
        comments: t
            .comments
            .iter()
            .map(|c| CommentDto {
                seq: c.seq,
                author: c.author.clone(),
                body: c.body.clone(),
                created_at: c.created_at.clone(),
            })
            .collect(),
    }
}

/// Resolve `{branch, name}` to the artifact a branch-scoped thread operation
/// targets — branch-scoped first, then repo-shared, the same resolution
/// `artifacts.get` does.
async fn thread_artifact(
    st: &AppState,
    branch_key: &str,
    name: &str,
) -> ApiResult<(Branch, Artifact)> {
    let branch = require_branch(&st.db, branch_key).await?;
    let a = artifact::get(&st.db, &branch.repo_root, &branch.id, name)
        .await?
        .ok_or_else(|| AppError::not_found("artifact"))?;
    Ok((branch, a))
}

/// `artifacts.threads.list`. The `open_only` flag (inverse of `all`) defaults
/// to true: listing open threads only unless the caller requests all statuses.
async fn threads_list_operation(
    context: OperationContext,
    input: threads::list::Input,
) -> ApiResult<threads::list::Output> {
    let st = context.state;
    let (_, a) = thread_artifact(&st, &input.branch, &input.name).await?;
    // `open_only` narrows; the default lists resolved threads too.
    let threads = discussion::list_for_artifact(&st.db, a.id, !input.open_only).await?;
    Ok(threads.iter().map(thread_dto).collect())
}

/// `artifacts.threads.comment` — open a thread (`New`) or reply to one
/// (`Reply`) in a single operation. Author is always `"agent"`: this is a
/// session-actor, MCP-reachable operation, not the dashboard's own edits.
/// Output is the full [`ThreadDto`] for both targets, so the reply path
/// re-fetches the thread after appending, matching what the new-thread path
/// already returns.
async fn threads_comment_operation(
    context: OperationContext,
    input: threads::comment::Input,
) -> ApiResult<threads::comment::Output> {
    let st = context.state;
    let (branch, a) = thread_artifact(&st, &input.branch, &input.name).await?;
    let thread = match input.target {
        threads::comment::CommentTarget::New { base_rev, anchor } => {
            let thread = discussion::create_thread(
                &st.db,
                &discussion::NewThread {
                    artifact_id: a.id,
                    base_rev,
                    anchor_quote: &anchor.quote,
                    anchor_prefix: &anchor.prefix,
                    anchor_suffix: &anchor.suffix,
                    author: "agent",
                    body: &input.body,
                },
            )
            .await?;
            tracing::info!(artifact = %input.name, thread = thread.id, "comment posted");
            events::record(
                &st.db,
                &st.bus,
                &branch.id,
                "comment_added",
                json!({ "artifact": input.name, "thread": thread.id, "seq": 1, "author": "agent" }),
            )
            .await
            .ok();
            thread
        }
        threads::comment::CommentTarget::Reply { thread_id } => {
            let thread = discussion::get_thread(&st.db, thread_id)
                .await?
                .filter(|t| t.artifact_id == a.id)
                .ok_or_else(|| AppError::not_found("thread"))?;
            let comment = discussion::add_comment(&st.db, thread.id, "agent", &input.body).await?;
            tracing::info!(artifact = %input.name, thread = thread.id, seq = comment.seq, "comment posted");
            events::record(
                &st.db,
                &st.bus,
                &branch.id,
                "comment_added",
                json!({ "artifact": input.name, "thread": thread.id, "seq": comment.seq, "author": "agent" }),
            )
            .await
            .ok();
            discussion::get_thread(&st.db, thread.id)
                .await?
                .ok_or_else(|| AppError::not_found("thread"))?
        }
    };
    Ok(thread_dto(&thread))
}

/// `artifacts.threads.resolve`. Output is the full [`ThreadDto`], so this
/// re-fetches the thread after resolving rather than returning a bare
/// acknowledgement.
async fn threads_resolve_operation(
    context: OperationContext,
    input: threads::resolve::Input,
) -> ApiResult<threads::resolve::Output> {
    let st = context.state;
    let (branch, a) = thread_artifact(&st, &input.branch, &input.name).await?;
    let thread = discussion::get_thread(&st.db, input.thread_id)
        .await?
        .filter(|t| t.artifact_id == a.id)
        .ok_or_else(|| AppError::not_found("thread"))?;
    discussion::resolve(&st.db, thread.id).await?;
    events::record(
        &st.db,
        &st.bus,
        &branch.id,
        "comment_resolved",
        json!({ "artifact": input.name, "thread": thread.id }),
    )
    .await
    .ok();
    let resolved = discussion::get_thread(&st.db, thread.id)
        .await?
        .ok_or_else(|| AppError::not_found("thread"))?;
    Ok(thread_dto(&resolved))
}

/// `artifacts.url`. The dispatcher hands handlers typed input rather than a
/// raw request, so — same as `sessions.url` — this resolves the URL from the
/// configured `auth.base_url` or the address the server is bound to; it has
/// no way to read a browser's own Host header.
async fn url_operation(context: OperationContext, input: url::Input) -> ApiResult<SessionUrlView> {
    let st = context.state;
    // Resolve first so a bad key 404s rather than minting a link to nothing,
    // and so the link always keys off the canonical branch id even when the
    // caller named the branch some other way `require_branch` also accepts.
    let branch = require_branch(&st.db, &input.branch).await?;
    let base = super::auth::public_base(&st, &header::HeaderMap::new()).await;
    Ok(SessionUrlView {
        url: crate::links::artifact_url(&base, &branch.id, &input.name),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::{AuthVia, Grant, Principal};
    use crate::db::Db;

    /// A session credential, for authorship-derivation tests.
    fn session_context(state: AppState, branch_id: &str) -> OperationContext {
        OperationContext::new(
            state,
            Principal {
                username: "agent".to_string(),
                github_login: None,
                via: AuthVia::Token,
                grant: Grant::Session {
                    session_id: "session".to_string(),
                    branch_id: branch_id.to_string(),
                    capabilities: None,
                },
                automation_context: None,
            },
        )
    }

    fn test_state(db: Db) -> AppState {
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
        }
    }

    #[test]
    fn decodes_typed_and_legacy_image_artifacts() {
        let png = "data:image/png;base64,aGVsbG8=";
        let (mime, bytes) = decode_artifact_image(png).expect("typed image");
        assert_eq!(mime, "image/png");
        assert_eq!(bytes, b"hello");

        let legacy = format!("![Screenshot]({png})\n");
        let (mime, bytes) = decode_artifact_image(&legacy).expect("legacy image wrapper");
        assert_eq!(mime, "image/png");
        assert_eq!(bytes, b"hello");
    }

    #[test]
    fn rejects_non_image_and_non_standalone_artifacts() {
        assert!(decode_artifact_image("# Notes\n\nNot an image.").is_none());
        assert!(
            decode_artifact_image("Before\n\n![Screenshot](data:image/png;base64,aGVsbG8=)")
                .is_none()
        );
        assert!(decode_artifact_image("data:text/html;base64,aGVsbG8=").is_none());
        assert!(decode_artifact_image("data:image/png;base64,not!base64").is_none());
    }

    #[tokio::test]
    async fn write_creates_then_appends_a_guarded_revision() {
        let db = crate::db::connect_in_memory().await.unwrap();
        let st = test_state(db.clone());
        let branch = branch_mod::upsert(&db, "/r", "weaver/a", "main")
            .await
            .unwrap();

        let view = write_operation(
            session_context(st.clone(), &branch.id),
            write::Input {
                name: "plan".to_string(),
                content: "v1".to_string(),
                title: Some("The Plan".to_string()),
                kind: None,
                base_rev: None,
                repo: false,
                branch: branch.id.clone(),
            },
        )
        .await
        .unwrap();
        assert_eq!(view.content, "v1");
        assert_eq!(view.meta.rev, 1);
        assert_eq!(view.meta.branch_id.as_deref(), Some(branch.id.as_str()));

        // Appends a revision; still attributed to `agent` (a session credential).
        let view = write_operation(
            session_context(st.clone(), &branch.id),
            write::Input {
                name: "plan".to_string(),
                content: "v2".to_string(),
                title: None,
                kind: None,
                base_rev: Some(1),
                repo: false,
                branch: branch.id.clone(),
            },
        )
        .await
        .unwrap();
        assert_eq!(view.content, "v2");
        assert_eq!(view.meta.rev, 2);
        assert_eq!(view.meta.title, "The Plan", "title carries over unset");
        assert_eq!(view.versions[0].author, "agent");

        let stale = write_operation(
            session_context(st, &branch.id),
            write::Input {
                name: "plan".to_string(),
                content: "stale edit".to_string(),
                title: None,
                kind: None,
                base_rev: Some(1),
                repo: false,
                branch: branch.id,
            },
        )
        .await
        .unwrap_err();
        assert_eq!(stale.status, axum::http::StatusCode::CONFLICT);
        assert_eq!(stale.fields.unwrap()["latest"], 2);
    }

    /// A write without `repo` to a name that exists only repo-shared appends a
    /// shared revision — it does not mint a branch copy that would shadow the
    /// shared document from then on.
    #[tokio::test]
    async fn write_to_a_shared_name_stays_shared() {
        let db = crate::db::connect_in_memory().await.unwrap();
        let st = test_state(db.clone());
        let branch = branch_mod::upsert(&db, "/r", "weaver/a", "main")
            .await
            .unwrap();
        artifact::write(
            &db,
            &artifact::NewRevision {
                repo_root: "/r",
                branch_id: None,
                name: "spec",
                kind: "markdown",
                title: "Spec",
                content: "v1",
                author: "agent",
            },
        )
        .await
        .unwrap();

        let view = write_operation(
            session_context(st, &branch.id),
            write::Input {
                name: "spec".to_string(),
                content: "v2".to_string(),
                title: None,
                kind: None,
                base_rev: None,
                repo: false,
                branch: branch.id.clone(),
            },
        )
        .await
        .unwrap();

        assert_eq!(view.content, "v2");
        assert_eq!(view.meta.rev, 2);
        assert!(view.meta.branch_id.is_none(), "the shared row was extended");
        assert!(
            artifact::get_scoped(&db, "/r", &branch.id, "spec")
                .await
                .unwrap()
                .is_none(),
            "no branch copy was forked"
        );
        assert!(view.shadowed_by.is_none());
        // The branch still reads the shared document it just wrote.
        let read = artifact::get(&db, "/r", &branch.id, "spec")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(read.id, view.meta.id);
    }

    /// A `repo` write succeeds even when this branch owns a copy of the name,
    /// but reports the copy that keeps shadowing it — the write is not lost,
    /// just invisible from this branch until the copy is removed.
    #[tokio::test]
    async fn repo_write_reports_the_branch_copy_that_shadows_it() {
        let db = crate::db::connect_in_memory().await.unwrap();
        let st = test_state(db.clone());
        let branch = branch_mod::upsert(&db, "/r", "weaver/a", "main")
            .await
            .unwrap();
        // A repo-shared document and this branch's own copy of the same name.
        artifact::write(
            &db,
            &artifact::NewRevision {
                repo_root: "/r",
                branch_id: None,
                name: "spec",
                kind: "markdown",
                title: "Spec",
                content: "shared v1",
                author: "agent",
            },
        )
        .await
        .unwrap();
        artifact::write(
            &db,
            &artifact::NewRevision {
                repo_root: "/r",
                branch_id: Some(&branch.id),
                name: "spec",
                kind: "markdown",
                title: "Spec",
                content: "branch v1",
                author: "user",
            },
        )
        .await
        .unwrap();

        let view = write_operation(
            session_context(st, &branch.id),
            write::Input {
                name: "spec".to_string(),
                content: "shared v2".to_string(),
                title: None,
                kind: None,
                base_rev: None,
                repo: true,
                branch: branch.id.clone(),
            },
        )
        .await
        .unwrap();

        assert_eq!(view.content, "shared v2");
        assert_eq!(view.meta.rev, 2);
        assert!(view.meta.branch_id.is_none(), "the shared row was extended");
        let shadow = view.shadowed_by.expect("the branch copy is named");
        assert_eq!(shadow.branch_id.as_deref(), Some(branch.id.as_str()));
        assert_eq!(shadow.rev, 1);

        // The branch's own read still resolves its copy, which is why the
        // caller has to be told rather than left with a silent success.
        let read = artifact::get(&db, "/r", &branch.id, "spec")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(read.branch_id.as_deref(), Some(branch.id.as_str()));
        assert_eq!(read.rev, 1);
    }
}
