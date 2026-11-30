//! Reading a coding agent's conversation transcript and rendering it for review.
//!
//! [`parse`] identifies the provider and selects [`claude::normalize`] or
//! [`codex::normalize`]. Both produce a [`normalized::Log`] that
//! [`normalized::render_markdown`] can render for review.
//!
//! Plus the filesystem glue to *find* a worktree's transcript: Claude Code keys
//! its `~/.claude/projects/<munged-cwd>/` dir off the working directory, so a
//! worktree maps to its transcripts deterministically ([`claude_transcripts_for`])
//! even after it's archived; Codex stores `~/.codex/sessions/.../rollout-*.jsonl`
//! and records the cwd inside, so we match on that ([`codex_transcripts_for`]).
//! This module is pure model + filesystem reads — no process spawning. loom calls
//! it at archive time to capture the log; the `loom sessions transcript` CLI renders on
//! demand.

pub mod claude;
pub mod codex;
pub mod normalized;

use std::fs::File;
use std::io::{self, BufRead, BufReader};
use std::path::{Path, PathBuf};

use serde_json::Value;

pub use normalized::{Block, Log, Message, Role};

/// Which agent produced a raw transcript.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Claude,
    Codex,
}

impl Source {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
        }
    }
}

/// Sniff which agent produced a raw JSONL transcript. Codex records are tagged
/// `{type: session_meta|response_item|event_msg|turn_context, payload}`; Claude
/// records are `{type: user|assistant, message}`. Returns `None` when neither
/// shape is recognised in the first handful of lines.
pub fn detect(jsonl: &str) -> Option<Source> {
    detect_lines(jsonl.lines())
}

fn detect_lines(lines: impl Iterator<Item = impl AsRef<str>>) -> Option<Source> {
    for line in lines
        .filter(|line| !line.as_ref().trim().is_empty())
        .take(40)
    {
        if let Some(source) = decode_line(line).as_ref().and_then(record_source) {
            return Some(source);
        }
    }
    None
}

fn record_source(record: &Value) -> Option<Source> {
    let kind = record.get("type")?.as_str()?;
    if record.get("payload").is_some()
        && matches!(
            kind,
            "session_meta" | "response_item" | "event_msg" | "turn_context"
        )
    {
        Some(Source::Codex)
    } else if matches!(kind, "user" | "assistant") && record.get("message").is_some() {
        Some(Source::Claude)
    } else {
        None
    }
}

fn decode_line(line: impl AsRef<str>) -> Option<Value> {
    serde_json::from_str(line.as_ref()).ok()
}

/// Parse a raw transcript into the normalized transcript format, auto-detecting the agent. Returns
/// `None` when the format isn't recognised.
pub fn parse(jsonl: &str) -> Option<Log> {
    match detect(jsonl)? {
        Source::Claude => Some(claude::normalize(jsonl)),
        Source::Codex => Some(codex::normalize(jsonl)),
    }
}

/// Read a set of transcript files in order, holding only one raw line at a time.
/// Return `None` on I/O failure so callers can try a saved capture.
pub fn parse_files(paths: &[PathBuf]) -> Option<Log> {
    let source = detect_file_source(paths).ok()??;
    let mut read_failed = false;
    let records =
        file_records(paths).map_while(|record| record.map_err(|_| read_failed = true).ok());
    let log = match source {
        Source::Claude => claude::from_records(records),
        Source::Codex => codex::from_records(records),
    };
    (!read_failed).then_some(log)
}

/// Iterate normalized messages without retaining already visited records.
pub fn messages_from_files(
    paths: &[PathBuf],
) -> io::Result<Option<(Source, impl Iterator<Item = io::Result<Message>> + '_)>> {
    let Some(source) = detect_file_source(paths)? else {
        return Ok(None);
    };
    let messages = file_records(paths).filter_map(move |record| match record {
        Ok(record) => match source {
            Source::Claude => claude::convert_record(&record),
            Source::Codex => codex::convert_record(&record),
        }
        .map(Ok),
        Err(error) => Some(Err(error)),
    });
    Ok(Some((source, messages)))
}

fn detect_file_source(paths: &[PathBuf]) -> io::Result<Option<Source>> {
    for line in file_lines(paths)
        .filter(|line| {
            line.as_ref()
                .map_or(true, |bytes| !bytes.iter().all(u8::is_ascii_whitespace))
        })
        .take(40)
    {
        let bytes = line?;
        if let Some(source) = serde_json::from_slice(&bytes)
            .ok()
            .as_ref()
            .and_then(record_source)
        {
            return Ok(Some(source));
        }
    }
    Ok(None)
}

fn file_records(paths: &[PathBuf]) -> impl Iterator<Item = io::Result<Value>> + '_ {
    file_lines(paths).filter_map(|line| match line {
        Ok(bytes) => serde_json::from_slice(&bytes).ok().map(Ok),
        Err(error) => Some(Err(error)),
    })
}

fn file_lines(paths: &[PathBuf]) -> impl Iterator<Item = io::Result<Vec<u8>>> + '_ {
    paths.iter().flat_map(|path| {
        let (reader, error) = match File::open(path) {
            Ok(file) => (Some(BufReader::new(file)), None),
            Err(error) => (None, Some(error)),
        };
        error
            .into_iter()
            .map(Err)
            .chain(reader.into_iter().flat_map(|reader| reader.split(b'\n')))
    })
}

/// Read and render a worktree's transcript to markdown — locating it across both
/// agents ([`locate`]). `None` when no transcript is found or it can't be parsed.
pub fn render_worktree(work_dir: &Path) -> Option<String> {
    let (_, files) = locate(work_dir)?;
    parse_files(&files).map(|log| log.render_markdown())
}

/// Find a worktree's transcript files, trying Claude first (its layout is an
/// exact path lookup) then Codex (a bounded scan). Returns the source and the
/// files oldest-first, or `None` when neither agent has a transcript for it.
pub fn locate(work_dir: &Path) -> Option<(Source, Vec<PathBuf>)> {
    let claude = claude_transcripts_for(work_dir);
    if !claude.is_empty() {
        return Some((Source::Claude, claude));
    }
    let codex = codex_transcripts_for(work_dir);
    if !codex.is_empty() {
        return Some((Source::Codex, codex));
    }
    None
}

// --- Claude Code transcript location -----------------------------------------

/// `~/.claude/projects` for the current user, honouring `$HOME`.
pub fn claude_projects_dir() -> Option<PathBuf> {
    std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".claude").join("projects"))
}

/// Claude Code's project-directory name for a working directory: every `/` and
/// `.` becomes `-`. e.g. `/home/a/code/x/.worktrees/y` →
/// `-home-a-code-x--worktrees-y`. Mirrors Claude Code's own munging.
pub fn claude_project_dir_name(work_dir: &Path) -> String {
    work_dir
        .to_string_lossy()
        .chars()
        .map(|c| if c == '/' || c == '.' { '-' } else { c })
        .collect()
}

/// Every Claude transcript (`*.jsonl`) for a working directory, oldest first by
/// mtime. A worktree accumulates one file per Claude session, so a resumed
/// (`--continue`) session leaves several; ordering them reconstructs the whole
/// conversation. Empty when the project dir is absent.
pub fn claude_transcripts_for(work_dir: &Path) -> Vec<PathBuf> {
    let Some(projects) = claude_projects_dir() else {
        return Vec::new();
    };
    jsonl_files_sorted(&projects.join(claude_project_dir_name(work_dir)))
}

// --- Codex rollout transcript location ---------------------------------------

/// `~/.codex/sessions` for the current user, honouring `$HOME`.
pub fn codex_sessions_dir() -> Option<PathBuf> {
    std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".codex").join("sessions"))
}

/// Every Codex rollout transcript whose recorded cwd is `work_dir`, oldest first
/// by mtime. Codex doesn't key its session files by path, so this walks the
/// `~/.codex/sessions/YYYY/MM/DD/` tree and matches each file's `session_meta`
/// cwd. Best-effort and bounded to the `.jsonl` rollouts; empty when none match.
pub fn codex_transcripts_for(work_dir: &Path) -> Vec<PathBuf> {
    let Some(root) = codex_sessions_dir() else {
        return Vec::new();
    };
    let want = work_dir.to_string_lossy();
    let mut matched: Vec<(std::time::SystemTime, PathBuf)> = Vec::new();
    for path in walk_jsonl(&root) {
        if rollout_cwd(&path).as_deref() == Some(want.as_ref()) {
            let mtime = mtime_of(&path);
            matched.push((mtime, path));
        }
    }
    matched.sort_by_key(|(mtime, _)| *mtime);
    matched.into_iter().map(|(_, p)| p).collect()
}

/// The cwd a Codex rollout was recorded in, read from its `session_meta` line
/// (the first line). `None` when the file is unreadable or has no cwd.
fn rollout_cwd(path: &Path) -> Option<String> {
    use std::io::{BufRead, BufReader};
    let file = std::fs::File::open(path).ok()?;
    // The cwd lives in session_meta, which is the first record; scan a few lines
    // in case anything precedes it.
    for line in BufReader::new(file).lines().take(5).map_while(Result::ok) {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&line) else {
            continue;
        };
        if let Some(cwd) = v
            .get("payload")
            .and_then(|p| p.get("cwd"))
            .and_then(|c| c.as_str())
        {
            return Some(cwd.to_string());
        }
    }
    None
}

// --- shared filesystem helpers -----------------------------------------------

fn mtime_of(path: &Path) -> std::time::SystemTime {
    path.metadata()
        .and_then(|m| m.modified())
        .unwrap_or(std::time::UNIX_EPOCH)
}

/// `*.jsonl` files directly in `dir`, oldest first by mtime. Empty when absent.
fn jsonl_files_sorted(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files: Vec<(std::time::SystemTime, PathBuf)> = entries
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "jsonl"))
        .map(|p| (mtime_of(&p), p))
        .collect();
    files.sort_by_key(|(mtime, _)| *mtime);
    files.into_iter().map(|(_, p)| p).collect()
}

/// All `*.jsonl` files anywhere under `root` (a shallow recursive walk).
fn walk_jsonl(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.filter_map(|e| e.ok()) {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.extension().is_some_and(|x| x == "jsonl") {
                out.push(path);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn detects_claude_vs_codex() {
        let claude =
            json!({"type": "user", "message": {"role": "user", "content": "hi"}}).to_string();
        let codex = json!({"type": "session_meta", "payload": {"id": "x"}}).to_string();
        assert_eq!(detect(&claude), Some(Source::Claude));
        assert_eq!(detect(&codex), Some(Source::Codex));
        assert_eq!(detect("not json\n{}"), None);
    }

    #[test]
    fn parse_dispatches_by_detected_source() {
        let claude =
            json!({"type": "user", "message": {"role": "user", "content": "hi"}}).to_string();
        let log = parse(&claude).unwrap();
        assert_eq!(log.source, "claude");

        let codex = [
            json!({"type": "session_meta", "payload": {"id": "x", "cwd": "/w"}}).to_string(),
            json!({"type": "event_msg", "payload": {"type": "user_message", "message": "hey"}})
                .to_string(),
        ]
        .join("\n");
        let log = parse(&codex).unwrap();
        assert_eq!(log.source, "codex");
        assert_eq!(log.messages.len(), 1);
    }

    #[test]
    fn file_reader_continues_after_an_invalid_utf8_line() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.jsonl");
        let record = json!({"type": "user", "message": {"role": "user", "content": "hi"}});
        let mut transcript = format!("{record}\n").into_bytes();
        transcript.extend_from_slice(&[0xff, b'\n']);
        transcript.extend_from_slice(record.to_string().as_bytes());
        std::fs::write(&path, transcript).unwrap();

        let paths = [path];
        assert_eq!(parse_files(&paths).unwrap().messages.len(), 2);
        let (_, messages) = messages_from_files(&paths).unwrap().unwrap();
        assert_eq!(messages.collect::<io::Result<Vec<_>>>().unwrap().len(), 2);
        assert!(parse_files(&[paths[0].clone(), dir.path().join("missing.jsonl")]).is_none());
    }

    #[test]
    fn munges_cwd_into_claude_project_dir_name() {
        assert_eq!(
            claude_project_dir_name(Path::new("/home/a/code/x/.worktrees/y")),
            "-home-a-code-x--worktrees-y"
        );
    }
}
