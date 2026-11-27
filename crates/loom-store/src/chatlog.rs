//! Capturing and serving a session's agent conversation.
//!
//! Archiving tears down a session's worktree, but its agent's conversation
//! transcript lives outside the worktree (`~/.claude/projects/…`,
//! `~/.codex/sessions/…`) and survives. At archive time [`capture`] locates that
//! transcript, converts it to the [normalized format](weaver_core::transcript::normalized),
//! and writes two files under `<log_dir>/<branch>/`:
//!
//! * `chat.json` — the normalized log (machine-readable, re-renderable).
//! * `chat.md` — a readable markdown render for review.
//!
//! [`conversation_preview`] loads the normalized transcript for the dashboard's Conversation
//! view, working for both a live session (parse the transcript fresh) and an
//! archived one (the live transcript usually still exists; the captured
//! `chat.json` is the durable fallback if it's been cleaned up).
//!
//! `log_dir` is the `session.log_dir` setting, defaulting to
//! `~/.iris/logs/sessions`. Capture is best-effort: a failure returns a warning
//! and never blocks the archive.

use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use futures_util::TryStreamExt;
use serde_json::{json, Value};
use tokio::io::{AsyncWriteExt, BufWriter};
use weaver_core::branch::Branch;
use weaver_core::transcript;
use weaver_core::transcript::normalized::{self, Block, Log, Message, Role};

use crate::chat::{kind, ChatBlockRow, ChatBlockView};
use crate::db::Db;
use crate::session::Session;

/// Resolve the directory conversation logs are captured under: the
/// `session.log_dir` setting, or `~/.iris/logs/sessions` when unset. `None` only
/// when the default is needed but `$HOME` is unset.
pub async fn log_dir(db: &Db) -> Option<PathBuf> {
    let configured = weaver_core::config::get(db, "session.log_dir")
        .await
        .filter(|s| !s.trim().is_empty());
    match configured {
        Some(dir) => Some(PathBuf::from(dir.trim())),
        None => std::env::var_os("HOME")
            .map(|h| PathBuf::from(h).join(".iris").join("logs").join("sessions")),
    }
}

/// A filesystem-safe single-component name for a branch: `weaver/fix-thing` →
/// `weaver-fix-thing`. Mirrors the session-socket sanitizer — alphanumerics and
/// `-`/`_`/`.` survive, everything else becomes `-`.
fn branch_slug(branch: &Branch) -> String {
    let s: String = branch
        .branch
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '-'
            }
        })
        .collect();
    if s.is_empty() {
        branch.id.clone()
    } else {
        s
    }
}

/// Whether `agent_kind` produces a conversation transcript worth looking for.
/// A custom agent or bare shell has none, so its missing transcript is expected,
/// not a problem to warn about.
fn produces_transcript(agent_kind: &str) -> bool {
    agent_kind != "antigravity" && crate::agent_kind::is_builtin_agent_kind(agent_kind)
}

/// Whether `agent_kind` could have a Codex transcript. Only Codex is worth the
/// `~/.codex` directory walk; every other agent skips it.
fn maybe_codex(agent_kind: &str) -> bool {
    agent_kind == "codex"
}

/// Locate a session's live agent transcript files (oldest first). Claude's are a
/// cheap path lookup, so always try them; Codex needs a `~/.codex` directory
/// walk, so only fall back to it for an agent that could be Codex ([`maybe_codex`]).
/// Empty when none are found.
pub(crate) fn locate(session: &Session) -> Vec<PathBuf> {
    let work_dir = PathBuf::from(&session.work_dir);
    let files = transcript::claude_transcripts_for(&work_dir);
    if !files.is_empty() {
        return files;
    }
    if !maybe_codex(&session.agent_kind) {
        return Vec::new();
    }
    transcript::codex_transcripts_for(&work_dir)
}

#[derive(Clone, PartialEq, Eq)]
struct FileStamp {
    path: PathBuf,
    len: u64,
    modified: Option<SystemTime>,
}

#[derive(Clone)]
struct CachedTranscript {
    checked_at: Instant,
    last_used_at: Instant,
    files: Vec<FileStamp>,
    log: Option<Arc<Log>>,
}

static TRANSCRIPT_CACHE: OnceLock<Mutex<HashMap<String, CachedTranscript>>> = OnceLock::new();
const TRANSCRIPT_CACHE_TTL: Duration = Duration::from_secs(2);
const TRANSCRIPT_CACHE_CAPACITY: usize = 8;
const TRANSCRIPT_CACHE_SOURCE_BYTES: u64 = 32 * 1024 * 1024;

fn file_stamps(files: &[PathBuf]) -> Vec<FileStamp> {
    files
        .iter()
        .map(|path| {
            let metadata = path.metadata().ok();
            FileStamp {
                path: path.clone(),
                len: metadata.as_ref().map_or(0, std::fs::Metadata::len),
                modified: metadata.and_then(|m| m.modified().ok()),
            }
        })
        .collect()
}

fn transcript_cache() -> MutexGuard<'static, HashMap<String, CachedTranscript>> {
    TRANSCRIPT_CACHE
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Reuse small parsed transcripts. Retain only the ordered file stamps for a
/// larger preview so its block indices can still be checked.
fn cached_terminal_conversation(session: &Session) -> Option<Arc<Log>> {
    if let Some(hit) = transcript_cache().get_mut(&session.id) {
        hit.last_used_at = Instant::now();
        if let Some(log) = &hit.log {
            if hit.checked_at.elapsed() < TRANSCRIPT_CACHE_TTL {
                return Some(log.clone());
            }
        }
    }

    let files = locate(session);
    let stamps = file_stamps(&files);
    if let Some(hit) = transcript_cache().get_mut(&session.id) {
        if hit.files == stamps {
            if let Some(log) = &hit.log {
                hit.checked_at = Instant::now();
                hit.last_used_at = Instant::now();
                return Some(log.clone());
            }
        }
    }

    let Some(log) = transcript::parse_files(&files) else {
        transcript_cache().remove(&session.id);
        return None;
    };
    let log = Arc::new(log);
    let cacheable =
        stamps.iter().map(|file| file.len).sum::<u64>() <= TRANSCRIPT_CACHE_SOURCE_BYTES;
    let mut cache = transcript_cache();
    if !cache.contains_key(&session.id) && cache.len() >= TRANSCRIPT_CACHE_CAPACITY {
        if let Some(oldest) = cache
            .iter()
            .min_by_key(|(_, entry)| entry.last_used_at)
            .map(|(id, _)| id.clone())
        {
            cache.remove(&oldest);
        }
    }
    cache.insert(
        session.id.clone(),
        CachedTranscript {
            checked_at: Instant::now(),
            last_used_at: Instant::now(),
            files: stamps,
            log: cacheable.then(|| log.clone()),
        },
    );
    Some(log)
}

#[derive(Debug)]
pub struct TranscriptChanged;

impl std::fmt::Display for TranscriptChanged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            "The terminal transcript changed. Refresh the conversation before looking up a block.",
        )
    }
}

impl std::error::Error for TranscriptChanged {}

fn terminal_block(
    session: &Session,
    message: usize,
    block: usize,
) -> anyhow::Result<Option<Option<Block>>> {
    let preview = transcript_cache().get_mut(&session.id).map(|entry| {
        entry.last_used_at = Instant::now();
        entry.clone()
    });
    if let Some(log) = preview.as_ref().and_then(|entry| entry.log.as_ref()) {
        return Ok(Some(
            log.messages
                .get(message)
                .and_then(|msg| msg.blocks.get(block))
                .cloned(),
        ));
    }
    let files = locate(session);
    if preview
        .as_ref()
        .is_some_and(|entry| file_stamps(&files) != entry.files)
    {
        return Err(TranscriptChanged.into());
    }
    let Some((_, messages)) = transcript::messages_from_files(&files).ok().flatten() else {
        return if preview.is_some() {
            Err(TranscriptChanged.into())
        } else {
            Ok(None)
        };
    };
    let mut found = None;
    for (index, msg) in messages.enumerate() {
        let Ok(msg) = msg else {
            return if preview.is_some() {
                Err(TranscriptChanged.into())
            } else {
                Ok(None)
            };
        };
        if index == message {
            found = msg.blocks.into_iter().nth(block);
            break;
        }
    }
    if preview
        .as_ref()
        .is_some_and(|entry| file_stamps(&files) != entry.files)
    {
        return Err(TranscriptChanged.into());
    }
    Ok(Some(found))
}

/// Path to the saved `<log_dir>/<branch>/chat.json`, whether or not it exists.
pub async fn captured_json_path(db: &Db, branch: &Branch) -> Option<PathBuf> {
    Some(
        log_dir(db)
            .await?
            .join(branch_slug(branch))
            .join("chat.json"),
    )
}

/// Bytes of an oversized tool payload kept inline by [`elide_tool_payloads`].
pub const TOOL_PREVIEW_BYTES: usize = 256;

/// Truncate `s` to at most `max` bytes without splitting a UTF-8 character.
fn clip(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// Replace oversized tool payloads with a short preview plus a pointer to the
/// block's own URL.
///
/// Tool I/O is effectively all of a long transcript — on one real session,
/// `tool_call` blocks were 99.3% of 27.5 MB, the worst single one a 4.5 MB
/// lockfile dump — and the whole log is served in a single response, so a busy
/// session grows an unbounded payload (94 MB was observed). Prose and thinking
/// are left alone: they are the conversation, and they are tiny by comparison.
///
/// Indices address a block because they are the one handle both backings share:
/// an ACP session's blocks are `chat_blocks` rows, a terminal session's are
/// parsed out of a transcript file with no id of their own. Logs only ever grow
/// at the end, so a given `(message, block)` pair keeps pointing at the same
/// content.
pub fn elide_tool_payloads(log: &mut Log, session_id: &str) {
    for (m, message) in log.messages.iter_mut().enumerate() {
        elide_message_payloads(message, session_id, m);
    }
}

fn elide_message_payloads(message: &mut Message, session_id: &str, m: usize) {
    for (b, block) in message.blocks.iter_mut().enumerate() {
        // The pointer names the operation and operands, reachable the same way
        // from the HTTP API, the `loom` CLI, or an MCP tool.
        let full =
            format!("sessions.conversation.block session={session_id} message={m} block={b}");
        match block {
            Block::ToolUse { input, .. } => {
                let rendered = input.to_string();
                if rendered.len() <= TOOL_PREVIEW_BYTES {
                    continue;
                }
                *input = json!({
                    "elided": {
                        "preview": clip(&rendered, TOOL_PREVIEW_BYTES),
                        "bytes": rendered.len(),
                        "full": full,
                    }
                });
            }
            Block::ToolResult { output, .. } => {
                if output.len() <= TOOL_PREVIEW_BYTES {
                    continue;
                }
                let bytes = output.len();
                *output = format!(
                    "{}\n[elided {bytes} bytes; {full} for the full output]",
                    clip(output, TOOL_PREVIEW_BYTES)
                );
            }
            _ => {}
        }
    }
}

/// The whole-conversation response with tool payloads elided as soon as the
/// records are read or copied.
pub async fn conversation_preview(
    db: &Db,
    session: &Session,
    branch: &Branch,
) -> anyhow::Result<Option<Log>> {
    let log = if session.protocol == "acp" {
        if let Some(log) = journal_to_log(db, session).await {
            return Ok(Some(log));
        }
        captured_log(db, branch).await
    } else {
        terminal_conversation(db, session, branch).await
    };
    let Some(log) = log else {
        return Ok(None);
    };
    let session_id = session.id.clone();
    let preview = tokio::task::spawn_blocking(move || match Arc::try_unwrap(log) {
        Ok(mut log) => {
            elide_tool_payloads(&mut log, &session_id);
            log
        }
        Err(log) => Log {
            source: log.source.clone(),
            session_id: log.session_id.clone(),
            model: log.model.clone(),
            cwd: log.cwd.clone(),
            messages: log
                .messages
                .iter()
                .enumerate()
                .map(|(index, message)| {
                    let mut message = message.clone();
                    elide_message_payloads(&mut message, &session_id, index);
                    message
                })
                .collect(),
        },
    })
    .await?;
    Ok(Some(preview))
}

/// Prefer the provider's transcript and use the captured normalized transcript as fallback.
pub async fn terminal_conversation(
    db: &Db,
    session: &Session,
    branch: &Branch,
) -> Option<Arc<Log>> {
    // Codex discovery walks its rollout tree and conversion parses potentially
    // large JSONL files. Never run that synchronous filesystem/CPU work on an
    // async request worker: one long chat must not stall artifacts or health.
    let terminal = session.clone();
    match tokio::task::spawn_blocking(move || cached_terminal_conversation(&terminal)).await {
        Ok(Some(log)) => return Some(log),
        Ok(None) => {}
        Err(error) => {
            tracing::warn!(
                session_id = %session.id,
                %error,
                "terminal conversation loader failed"
            );
        }
    }
    captured_log(db, branch).await
}

async fn captured_log(db: &Db, branch: &Branch) -> Option<Arc<Log>> {
    let path = captured_json_path(db, branch).await?;
    tokio::task::spawn_blocking(move || {
        let file = std::fs::File::open(path).ok()?;
        serde_json::from_reader(std::io::BufReader::new(file))
            .ok()
            .map(Arc::new)
    })
    .await
    .ok()?
}

// Only rows that produce a message count toward the public message index.
static CONVERSATION_MESSAGE_KINDS: LazyLock<String> = LazyLock::new(|| {
    json!([
        kind::USER_MESSAGE,
        kind::AGENT_MESSAGE,
        kind::THOUGHT,
        kind::TOOL_CALL,
        kind::PLAN,
        kind::PERMISSION_REQUEST,
        kind::MODE_CHANGE,
        kind::USAGE,
        kind::HANDOFF,
    ])
    .to_string()
});

pub async fn conversation_block(
    db: &Db,
    session: &Session,
    branch: &Branch,
    message: u32,
    block: u32,
) -> anyhow::Result<Option<Block>> {
    if session.protocol == "acp" && crate::chat::max_turn_seq(db, &session.id).await?.is_some() {
        let query = format!("{CONVERSATION_MESSAGE_ROWS} LIMIT 1 OFFSET ?");
        let row = sqlx::query_as::<_, ChatBlockRow>(&query)
            .bind(&session.id)
            .bind(CONVERSATION_MESSAGE_KINDS.as_str())
            .bind(i64::from(message))
            .fetch_optional(db)
            .await?;
        return Ok(row
            .map(journal_message)
            .and_then(|message| message.blocks.into_iter().nth(block as usize)));
    }
    if session.protocol != "acp" {
        let terminal = session.clone();
        let native = tokio::task::spawn_blocking(move || {
            terminal_block(&terminal, message as usize, block as usize)
        })
        .await??;
        if let Some(block) = native {
            return Ok(block);
        }
    }
    let Some(path) = captured_json_path(db, branch).await else {
        return Ok(None);
    };
    Ok(tokio::task::spawn_blocking(move || {
        let file = std::fs::File::open(path).ok()?;
        let mut found = None;
        normalized::read_messages(std::io::BufReader::new(file), &mut |index, msg| {
            if index == message as usize {
                found = msg.blocks.get(block as usize).cloned();
            }
        })
        .ok()?;
        found
    })
    .await?)
}

/// Map an ACP session's chat journal ([`crate::chat`]) to a normalized [`Log`].
/// Blocks map as: `user_message` → User/Text, `agent_message` → Assistant/Text,
/// `thought` → Assistant/Thinking, `tool_call` → Assistant ToolUse+ToolResult.
/// ACP-only kinds (`plan`, `permission_request`, `mode_change`, `usage`,
/// `handoff`) flatten to Context notes. `turn_end` is dropped. Returns `None` if
/// the journal is empty.
async fn journal_to_log(db: &Db, session: &Session) -> Option<Log> {
    crate::chat::max_turn_seq(db, &session.id).await.ok()??;
    let mut log = journal_log(session);
    let mut rows = sqlx::query_as::<_, ChatBlockRow>(CONVERSATION_MESSAGE_ROWS)
        .bind(&session.id)
        .bind(CONVERSATION_MESSAGE_KINDS.as_str())
        .fetch(db);
    while let Some(row) = rows.try_next().await.ok()? {
        let mut message = journal_message(row);
        elide_message_payloads(&mut message, &session.id, log.messages.len());
        log.messages.push(message);
    }
    Some(log)
}

const CONVERSATION_MESSAGE_ROWS: &str =
    "SELECT turn, seq, kind, payload, created_at FROM chat_blocks
    WHERE session_id = ? AND kind IN (SELECT value FROM json_each(?)) ORDER BY turn, seq";

// Each row selected by CONVERSATION_MESSAGE_ROWS produces exactly one message.
fn journal_message(row: ChatBlockRow) -> Message {
    let b: ChatBlockView = row.into();
    let ts = Some(b.created_at);
    let p = &b.payload;
    let text = |key: &str| {
        p.get(key)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    };
    match b.kind.as_str() {
        kind::USER_MESSAGE => Message::new(Role::User, ts, vec![Block::text(text("text"))]),
        kind::AGENT_MESSAGE => Message::new(Role::Assistant, ts, vec![Block::text(text("text"))]),
        kind::THOUGHT => Message::new(Role::Assistant, ts, vec![Block::thinking(text("text"))]),
        kind::TOOL_CALL => {
            let name = match p
                .get("name")
                .and_then(Value::as_str)
                .filter(|name| !name.is_empty())
                .or_else(|| p.get("title").and_then(Value::as_str))
            {
                Some(t) if !t.is_empty() => t.to_string(),
                _ => p
                    .get("tool_kind")
                    .and_then(Value::as_str)
                    .unwrap_or("tool")
                    .to_string(),
            };
            let input = p
                .get("input")
                .filter(|input| !input.is_null())
                .cloned()
                .unwrap_or_else(|| {
                    json!({
                        "tool_kind": p.get("tool_kind").cloned().unwrap_or(Value::Null),
                        "content": p.get("content").cloned().unwrap_or(Value::Null),
                        "locations": p.get("locations").cloned().unwrap_or(Value::Null),
                    })
                });
            let is_error = p.get("status").and_then(Value::as_str) == Some("failed");
            let output = tool_content_text(p.get("content"));
            Message::new(
                Role::Assistant,
                ts,
                vec![
                    Block::ToolUse { name, input },
                    Block::tool_result(output, is_error),
                ],
            )
        }
        _ => Message::new(
            Role::Context,
            ts,
            vec![Block::text(context_note(&b.kind, p))],
        ),
    }
}

fn journal_log(session: &Session) -> Log {
    Log {
        source: "acp".to_string(),
        session_id: session.acp_session_id.clone(),
        model: None,
        cwd: Some(session.work_dir.clone()),
        messages: Vec::new(),
    }
}

/// Flatten a `tool_call` block's `content` array into readable result text: text
/// parts verbatim, diff parts as a compact `path` + `- old` / `+ new` snippet.
pub(crate) fn tool_content_text(content: Option<&Value>) -> String {
    let Some(arr) = content.and_then(Value::as_array) else {
        return String::new();
    };
    let mut parts: Vec<String> = Vec::new();
    for c in arr {
        match c.get("type").and_then(Value::as_str) {
            Some("text") => {
                if let Some(t) = c.get("text").and_then(Value::as_str) {
                    parts.push(t.to_string());
                }
            }
            Some("diff") => {
                let path = c.get("path").and_then(Value::as_str).unwrap_or("");
                let old = c.get("old").and_then(Value::as_str).unwrap_or("");
                let new = c.get("new").and_then(Value::as_str).unwrap_or("");
                parts.push(format!("{path}\n- {old}\n+ {new}"));
            }
            _ => {}
        }
    }
    parts.join("\n")
}

/// A one-line note for an ACP-only block kind in the normalized export.
pub(crate) fn context_note(kind: &str, p: &Value) -> String {
    match kind {
        kind::PLAN => {
            let entries = p.get("entries").and_then(Value::as_array);
            let lines: Vec<String> = entries
                .into_iter()
                .flatten()
                .map(|e| {
                    let status = e.get("status").and_then(Value::as_str).unwrap_or("");
                    let content = e.get("content").and_then(Value::as_str).unwrap_or("");
                    format!("- [{status}] {content}")
                })
                .collect();
            format!("plan:\n{}", lines.join("\n"))
        }
        kind::PERMISSION_REQUEST => {
            let title = p.get("title").and_then(Value::as_str).unwrap_or("");
            let outcome = p
                .get("outcome")
                .and_then(|o| o.get("option_id"))
                .and_then(Value::as_str)
                .unwrap_or("pending");
            format!("permission: {title} ({outcome})")
        }
        kind::MODE_CHANGE => {
            let mode = p.get("mode_id").and_then(Value::as_str).unwrap_or("");
            format!("mode changed to {mode}")
        }
        kind::USAGE => {
            let used = p.get("used").and_then(Value::as_i64).unwrap_or(0);
            let size = p.get("size").and_then(Value::as_i64).unwrap_or(0);
            format!("context usage: {used}/{size}")
        }
        kind::HANDOFF => {
            let from = p.get("from").and_then(Value::as_str).unwrap_or("agent");
            let to = p.get("to").and_then(Value::as_str).unwrap_or("agent");
            let summary = p
                .get("summary")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty());
            match summary {
                Some(summary) => format!("agent handoff: {from} -> {to}\n\n{summary}"),
                None => format!("agent handoff: {from} -> {to}"),
            }
        }
        _ => kind.to_string(),
    }
}

/// Capture `session`'s conversation log to `<log_dir>/<branch>/`. Returns any
/// warnings (no transcript found, write failure) — never an error, so a capture
/// problem can't abort the archive. Returns the written markdown path on success
/// for logging.
pub async fn capture(
    db: &Db,
    session: &Session,
    branch: &Branch,
) -> (Option<PathBuf>, Vec<String>) {
    // ACP archives stream the chat journal into the same capture files.
    if session.protocol == "acp" {
        return capture_acp(db, session, branch).await;
    }
    let mut warnings = Vec::new();
    let terminal = session.clone();
    let (files, log) = match tokio::task::spawn_blocking(move || {
        let files = locate(&terminal);
        let log = transcript::parse_files(&files);
        (files, log)
    })
    .await
    {
        Ok(result) => result,
        Err(error) => {
            warnings.push(format!("conversation parser task failed: {error}"));
            return (None, warnings);
        }
    };
    if files.is_empty() {
        // Missing transcript for an agent that produces one is worth a warning;
        // for a custom agent or bare shell it's expected, so stay quiet.
        if produces_transcript(&session.agent_kind) {
            warnings.push(format!(
                "no agent transcript found for {}",
                session.work_dir
            ));
        }
        return (None, warnings);
    }
    let Some(log) = log else {
        warnings.push(format!(
            "found {} transcript file(s) but none parsed",
            files.len()
        ));
        return (None, warnings);
    };

    let Some(dir) = log_dir(db).await else {
        warnings.push("cannot resolve session log dir (HOME unset)".to_string());
        return (None, warnings);
    };
    let dest = dir.join(branch_slug(branch));
    let source = log.source.clone();
    let messages = log.messages.len();
    match write_terminal_log(&dest, log).await {
        Ok(md_path) => {
            tracing::info!(
                branch = %branch.branch, %source, messages, path = %md_path.display(),
                "captured conversation log"
            );
            (Some(md_path), warnings)
        }
        Err(e) => {
            warnings.push(format!("writing session log to {}: {e}", dest.display()));
            (None, warnings)
        }
    }
}

/// Capture an ACP session's conversation from its chat journal.
/// Best-effort like [`capture`]: an empty journal is a quiet no-op (nothing to
/// warn about), a write failure a warning.
async fn capture_acp(
    db: &Db,
    session: &Session,
    branch: &Branch,
) -> (Option<PathBuf>, Vec<String>) {
    let mut warnings = Vec::new();
    match crate::chat::max_turn_seq(db, &session.id).await {
        Ok(None) => return (None, warnings),
        Err(error) => return (None, vec![format!("reading session journal: {error}")]),
        Ok(Some(_)) => {}
    }
    let Some(dir) = log_dir(db).await else {
        warnings.push("cannot resolve session log dir (HOME unset)".to_string());
        return (None, warnings);
    };
    let dest = dir.join(branch_slug(branch));
    match write_journal(db, session, &dest).await {
        Ok((md_path, messages)) => {
            tracing::info!(
                branch = %branch.branch, messages, path = %md_path.display(),
                "captured acp conversation journal"
            );
            (Some(md_path), warnings)
        }
        Err(e) => {
            warnings.push(format!("writing session log to {}: {e}", dest.display()));
            (None, warnings)
        }
    }
}

async fn write_journal(
    db: &Db,
    session: &Session,
    dest: &Path,
) -> anyhow::Result<(PathBuf, usize)> {
    // Use one snapshot for the Markdown header and both exports. Until both
    // files are ready, a cancelled or failed export leaves earlier captures intact.
    let mut snapshot = db.begin().await?;
    let (count, first, last): (i64, Option<String>, Option<String>) = sqlx::query_as(
        "WITH messages AS (
             SELECT created_at, turn, seq FROM chat_blocks
             WHERE session_id = ? AND kind IN (SELECT value FROM json_each(?))
         )
         SELECT count(*),
            (SELECT created_at FROM messages ORDER BY turn, seq LIMIT 1),
            (SELECT created_at FROM messages ORDER BY turn DESC, seq DESC LIMIT 1)
         FROM messages",
    )
    .bind(&session.id)
    .bind(CONVERSATION_MESSAGE_KINDS.as_str())
    .fetch_one(&mut *snapshot)
    .await?;

    tokio::fs::create_dir_all(dest).await?;
    let staging = tempfile::tempdir_in(dest)?;
    let json_path = staging.path().join("chat.json");
    let md_path = staging.path().join("chat.md");
    let mut json_file = BufWriter::new(tokio::fs::File::create(&json_path).await?);
    let mut markdown = BufWriter::new(tokio::fs::File::create(&md_path).await?);
    let header = journal_log(session).to_json();
    let prefix = header
        .strip_suffix("[]\n}")
        .ok_or_else(|| anyhow::anyhow!("invalid empty conversation export header"))?;
    json_file.write_all(prefix.as_bytes()).await?;
    json_file.write_all(b"[").await?;
    markdown
        .write_all(
            normalized::markdown_header(
                "acp",
                None,
                count as usize,
                first.as_deref().zip(last.as_deref()),
            )
            .as_bytes(),
        )
        .await?;
    let mut previous = None;
    let mut rendered = String::new();
    {
        let mut rows = sqlx::query_as::<_, ChatBlockRow>(CONVERSATION_MESSAGE_ROWS)
            .bind(&session.id)
            .bind(CONVERSATION_MESSAGE_KINDS.as_str())
            .fetch(&mut *snapshot);
        while let Some(row) = rows.try_next().await? {
            let message = journal_message(row);
            if previous.is_some() {
                json_file.write_all(b",").await?;
            }
            let message_json = serde_json::to_string_pretty(&message)?;
            for line in message_json.lines() {
                json_file.write_all(b"\n    ").await?;
                json_file.write_all(line.as_bytes()).await?;
            }
            normalized::render_message(&mut rendered, &message, previous);
            markdown.write_all(rendered.as_bytes()).await?;
            rendered.clear();
            previous = Some(message.role);
        }
    }
    snapshot.commit().await?;
    if previous.is_some() {
        json_file.write_all(b"\n  ").await?;
    }
    json_file.write_all(b"]\n}").await?;
    json_file.flush().await?;
    markdown.flush().await?;
    let md = publish_capture(staging.path(), dest).await?;
    Ok((md, count as usize))
}

async fn write_terminal_log(dest: &Path, log: Log) -> anyhow::Result<PathBuf> {
    tokio::fs::create_dir_all(dest).await?;
    let staging = tempfile::tempdir_in(dest)?;
    let staging = tokio::task::spawn_blocking(move || {
        write_log(staging.path(), &log)?;
        Ok::<_, std::io::Error>(staging)
    })
    .await??;
    Ok(publish_capture(staging.path(), dest).await?)
}

async fn publish_capture(staging: &Path, dest: &Path) -> std::io::Result<PathBuf> {
    tokio::fs::rename(staging.join("chat.json"), dest.join("chat.json")).await?;
    let md = dest.join("chat.md");
    tokio::fs::rename(staging.join("chat.md"), &md).await?;
    Ok(md)
}

/// Write the normalized transcript JSON and rendered markdown into `dest`, returning the markdown
/// path.
fn write_log(dest: &Path, log: &Log) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(dest)?;
    let mut json = std::io::BufWriter::new(std::fs::File::create(dest.join("chat.json"))?);
    serde_json::to_writer_pretty(&mut json, log)?;
    json.flush()?;
    let md_path = dest.join("chat.md");
    let mut markdown = std::io::BufWriter::new(std::fs::File::create(&md_path)?);
    markdown.write_all(log.markdown_header().as_bytes())?;
    let mut previous = None;
    let mut rendered = String::new();
    for message in &log.messages {
        normalized::render_message(&mut rendered, message, previous);
        markdown.write_all(rendered.as_bytes())?;
        rendered.clear();
        previous = Some(message.role);
    }
    markdown.flush()?;
    Ok(md_path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn elides_only_oversized_tool_payloads() {
        let big = "x".repeat(TOOL_PREVIEW_BYTES * 4);
        let mut log = Log {
            source: "claude".to_string(),
            messages: vec![Message::new(
                Role::Assistant,
                None,
                vec![
                    Block::text(big.clone()),
                    Block::tool_result("short output", false),
                    Block::tool_result(big.clone(), false),
                    Block::ToolUse {
                        name: "run".to_string(),
                        input: json!({ "cmd": "ls" }),
                    },
                    Block::ToolUse {
                        name: "run".to_string(),
                        input: json!({ "cmd": big }),
                    },
                ],
            )],
            ..Default::default()
        };
        elide_tool_payloads(&mut log, "sess1234");
        let blocks = &log.messages[0].blocks;

        // Prose is the conversation — never touched, however long.
        match &blocks[0] {
            Block::Text { text } => assert_eq!(text.len(), TOOL_PREVIEW_BYTES * 4),
            other => panic!("expected text, got {other:?}"),
        }
        // Small payloads pass through byte-for-byte.
        match &blocks[1] {
            Block::ToolResult { output, .. } => assert_eq!(output, "short output"),
            other => panic!("expected tool result, got {other:?}"),
        }
        match &blocks[3] {
            Block::ToolUse { input, .. } => assert_eq!(input["cmd"], "ls"),
            other => panic!("expected tool use, got {other:?}"),
        }
        // Oversized ones keep a preview and point at their own block URL.
        match &blocks[2] {
            Block::ToolResult { output, .. } => {
                assert!(output.starts_with(&"x".repeat(TOOL_PREVIEW_BYTES)));
                assert!(output.contains("elided 1024 bytes"));
                assert!(output
                    .contains("sessions.conversation.block session=sess1234 message=0 block=2"));
            }
            other => panic!("expected tool result, got {other:?}"),
        }
        match &blocks[4] {
            Block::ToolUse { input, .. } => {
                // 1024 x's plus the `{"cmd":"…"}` envelope.
                assert_eq!(input["elided"]["bytes"], 1034);
                assert_eq!(
                    input["elided"]["full"],
                    "sessions.conversation.block session=sess1234 message=0 block=4"
                );
            }
            other => panic!("expected tool use, got {other:?}"),
        }
    }

    #[test]
    fn clip_never_splits_a_utf8_character() {
        // A 4-byte emoji straddling the cut must be dropped whole.
        let s = format!("{}🎉tail", "a".repeat(TOOL_PREVIEW_BYTES - 2));
        let out = clip(&s, TOOL_PREVIEW_BYTES);
        assert_eq!(out.len(), TOOL_PREVIEW_BYTES - 2);
        assert!(std::str::from_utf8(out.as_bytes()).is_ok());
    }

    fn branch(name: &str) -> Branch {
        Branch {
            id: "abc12345".to_string(),
            repo_root: "/repo".to_string(),
            branch: name.to_string(),
            base_branch: "main".to_string(),
            goal: String::new(),
            title: String::new(),
            title_provenance: weaver_core::branch::TitleProvenance::User,
            description: String::new(),
            created_at: String::new(),
            updated_at: String::new(),
        }
    }

    #[test]
    fn branch_slug_is_a_safe_single_component() {
        assert_eq!(branch_slug(&branch("weaver/fix-thing")), "weaver-fix-thing");
        assert_eq!(branch_slug(&branch("feature/a_b.c")), "feature-a_b.c");
    }

    #[tokio::test]
    async fn log_dir_honors_the_setting_and_defaults_under_iris() {
        let db = crate::db::connect_in_memory().await.unwrap();
        // Unset → default under $HOME/.iris.
        let def = log_dir(&db).await.unwrap();
        assert!(def.ends_with("logs/sessions"), "default: {}", def.display());
        assert!(def.to_string_lossy().contains(".iris"));

        // Set → used verbatim.
        weaver_core::config::apply(&db, &[("session.log_dir".into(), Some("/tmp/logs".into()))])
            .await
            .unwrap();
        assert_eq!(log_dir(&db).await.unwrap(), PathBuf::from("/tmp/logs"));
    }

    #[tokio::test]
    async fn write_log_produces_both_files() {
        let tmp = std::env::temp_dir().join(format!("chatlog-test-{}", std::process::id()));
        let log = transcript::Log {
            source: "claude".into(),
            session_id: Some("s1".into()),
            model: None,
            cwd: None,
            messages: vec![transcript::Message::new(
                transcript::Role::User,
                None,
                vec![transcript::Block::text("hi")],
            )],
        };
        let md = write_terminal_log(&tmp, log).await.unwrap();
        assert!(md.ends_with("chat.md"));
        let md_body = tokio::fs::read_to_string(&md).await.unwrap();
        assert!(md_body.contains("# Conversation log"));
        let json = tokio::fs::read_to_string(tmp.join("chat.json"))
            .await
            .unwrap();
        assert!(json.contains("\"source\": \"claude\""));
        tokio::fs::remove_dir_all(&tmp).await.ok();
    }
}
