//! Provider-neutral, paged session history and literal search.
//!
//! ACP's canonical source is the durable `chat_blocks` journal. Terminal
//! providers keep native JSONL outside Loom. History scans it incrementally,
//! with the archived transcript capture as a fallback. This module flattens either source
//! into one record vocabulary without manufacturing data a provider did not
//! supply.

use std::collections::VecDeque;
use std::path::PathBuf;

use futures_util::TryStreamExt;
use serde_json::Value;
use sqlx::{QueryBuilder, Sqlite};
use weaver_api::{HistoryLocationView, HistoryPageView, HistoryRecordView};
use weaver_core::branch::Branch;
use weaver_core::transcript::{self, normalized, Block, Message, Role};

use crate::chat::{kind, ChatBlockRow};
use crate::session::Session;
use crate::Db;

pub const DEFAULT_LIMIT: usize = 100;
pub use weaver_api::operations::sessions::history::{MAX_LIMIT, MAX_QUERY_BYTES};

#[derive(Debug, Default)]
pub struct PageOptions {
    pub offset: usize,
    pub role: Option<weaver_api::HistoryRole>,
    pub limit: Option<usize>,
    pub kinds: Vec<weaver_api::HistoryKind>,
    pub query: Option<String>,
}

#[derive(Debug)]
pub enum PageError {
    BadRequest(String),
    Internal(anyhow::Error),
}

impl PageError {
    fn bad_request(message: impl Into<String>) -> Self {
        Self::BadRequest(message.into())
    }
}

impl From<anyhow::Error> for PageError {
    fn from(error: anyhow::Error) -> Self {
        Self::Internal(error)
    }
}

/// Retain only one page of normalized records plus one to detect a next page.
pub async fn page(
    db: &Db,
    session: &Session,
    branch: &Branch,
    options: PageOptions,
) -> Result<HistoryPageView, PageError> {
    let limit = options.limit.unwrap_or(DEFAULT_LIMIT);
    if !(1..=MAX_LIMIT).contains(&limit) {
        return Err(PageError::bad_request(format!(
            "limit must be between 1 and {MAX_LIMIT}"
        )));
    }
    if options
        .query
        .as_ref()
        .is_some_and(|query| query.trim().is_empty() || query.len() > MAX_QUERY_BYTES)
    {
        return Err(PageError::bad_request(format!(
            "q must contain 1 to {MAX_QUERY_BYTES} bytes"
        )));
    }
    let query = options.query.as_deref().map(|q| q.trim().to_lowercase());
    if session.protocol == "acp" {
        return acp_page(db, &session.id, &options, limit, query.as_deref()).await;
    }

    let offset = options.offset;
    Ok(read_terminal(db, session, branch, move |source| {
        terminal_page(source, &options, limit, query.as_deref())
    })
    .await?
    .unwrap_or_else(|| finish_page(&session.agent_kind, Vec::new(), limit, offset)))
}

enum TerminalTranscript {
    Native(Vec<PathBuf>),
    Captured(PathBuf),
}

impl TerminalTranscript {
    fn scan(&self, mut visit: impl FnMut(usize, &Message)) -> Option<String> {
        match self {
            Self::Native(files) => {
                let (source, messages) = transcript::messages_from_files(files).ok()??;
                for (index, message) in messages.enumerate() {
                    visit(index, &message.ok()?);
                }
                Some(source.as_str().to_owned())
            }
            Self::Captured(path) => {
                let file = std::fs::File::open(path).ok()?;
                normalized::read_messages(std::io::BufReader::new(file), &mut visit).ok()
            }
        }
    }
}

async fn read_terminal<T: Send + 'static>(
    db: &Db,
    session: &Session,
    branch: &Branch,
    read: impl Fn(&TerminalTranscript) -> Option<T> + Send + 'static,
) -> anyhow::Result<Option<T>> {
    let session = session.clone();
    let captured = crate::chatlog::captured_json_path(db, branch).await;
    Ok(tokio::task::spawn_blocking(move || {
        read(&TerminalTranscript::Native(crate::chatlog::locate(
            &session,
        )))
        .or_else(|| read(&TerminalTranscript::Captured(captured?)))
    })
    .await?)
}

fn terminal_page(
    transcript: &TerminalTranscript,
    options: &PageOptions,
    limit: usize,
    query: Option<&str>,
) -> Option<HistoryPageView> {
    let scan_matching = |record: &mut dyn FnMut(HistoryRecordView)| {
        transcript.scan(|index, message| {
            for candidate in transcript_message_records(index, message) {
                if matches_terminal(&candidate, options, query) {
                    record(candidate);
                }
            }
        })
    };
    let (source, records) = if options.offset == 0 {
        let mut tail = VecDeque::with_capacity(limit + 1);
        let source = scan_matching(&mut |record| {
            if tail.len() > limit {
                tail.pop_front();
            }
            tail.push_back(record);
        })?;
        (source, tail.into_iter().rev().collect())
    } else {
        // Files are oldest-first. Count matches to locate a deep page,
        // then read that window without retaining all of the newer matches.
        let mut count: usize = 0;
        let source = scan_matching(&mut |_| count += 1)?;
        let end = count.saturating_sub(options.offset);
        let start = end.saturating_sub(limit + 1);
        let mut records = Vec::new();
        if end > start {
            let mut index = 0;
            scan_matching(&mut |record| {
                if (start..end).contains(&index) {
                    records.push(record);
                }
                index += 1;
            })?;
        }
        records.reverse();
        (source, records)
    };
    Some(finish_page(&source, records, limit, options.offset))
}

const CUE_OUTCOMES: usize = 3;

/// Give authored dialogue its own slots and take outcomes from the current turn.
pub async fn cue_records(
    db: &Db,
    session: &Session,
    branch: &Branch,
) -> anyhow::Result<Vec<HistoryRecordView>> {
    if session.protocol != "acp" {
        return Ok(read_terminal(db, session, branch, terminal_cue_records)
            .await?
            .unwrap_or_default());
    }
    let rows = sqlx::query_as::<_, ChatBlockRow>(
        "WITH current_turn AS (
             SELECT turn FROM chat_blocks WHERE session_id = ?1 AND kind IN (?2, ?3, ?4)
             ORDER BY turn DESC, seq DESC LIMIT 1
         ), user_message AS (
             SELECT * FROM chat_blocks WHERE session_id = ?1 AND kind = ?2
               AND CASE WHEN json_valid(payload) THEN trim(json_extract(payload, '$.text'), char(9, 10, 13, 32)) END <> ''
             ORDER BY turn DESC, seq DESC LIMIT 1
         ), agent_message AS (
             SELECT * FROM chat_blocks WHERE session_id = ?1 AND kind = ?3
               AND CASE WHEN json_valid(payload) THEN trim(json_extract(payload, '$.text'), char(9, 10, 13, 32)) END <> ''
             ORDER BY turn DESC, seq DESC LIMIT 1
         ), outcomes AS (
             SELECT * FROM chat_blocks WHERE session_id = ?1 AND kind = ?4
               AND turn = (SELECT * FROM current_turn)
               AND CASE WHEN json_valid(payload) THEN json_extract(payload, '$.status') END IN ('completed', 'failed')
             ORDER BY seq DESC LIMIT ?5
         )
         SELECT * FROM user_message UNION ALL SELECT * FROM agent_message UNION ALL SELECT * FROM outcomes
         ORDER BY turn, seq",
    )
    .bind(&session.id)
    .bind(kind::USER_MESSAGE)
    .bind(kind::AGENT_MESSAGE)
    .bind(kind::TOOL_CALL)
    .bind(CUE_OUTCOMES as i64)
    .fetch_all(db)
    .await?;
    Ok(rows
        .into_iter()
        .map(|row| acp_record(&row.into()))
        .collect())
}

fn terminal_cue_records(source: &TerminalTranscript) -> Option<Vec<HistoryRecordView>> {
    let (mut user, mut assistant) = (None, None);
    let mut outcomes = VecDeque::new();
    source.scan(|index, message| {
        for (block, content) in message.blocks.iter().enumerate() {
            let position = (index, block);
            let record = || {
                transcript_record(
                    index,
                    block,
                    message.role,
                    message.timestamp.as_deref(),
                    content,
                )
            };
            match content {
                Block::Text { text } if !text.trim().is_empty() => match message.role {
                    Role::User => {
                        user = Some((position, record()));
                        outcomes.clear();
                    }
                    Role::Assistant => assistant = Some((position, record())),
                    Role::Context => {}
                },
                Block::ToolResult { .. } => {
                    if outcomes.len() == CUE_OUTCOMES {
                        outcomes.pop_front();
                    }
                    outcomes.push_back((position, record()));
                }
                _ => {}
            }
        }
    })?;
    let mut records: Vec<_> = user.into_iter().chain(assistant).chain(outcomes).collect();
    records.sort_by_key(|(position, _)| *position);
    Some(records.into_iter().map(|(_, record)| record).collect())
}

fn matches_terminal(
    record: &HistoryRecordView,
    options: &PageOptions,
    query: Option<&str>,
) -> bool {
    (options.kinds.is_empty()
        || options
            .kinds
            .iter()
            .any(|kind| kind.as_str() == record.kind))
        && options
            .role
            .is_none_or(|role| record.role.as_deref() == Some(role.as_str()))
        && matches_query(record, query)
}

fn finish_page(
    source: &str,
    mut records: Vec<HistoryRecordView>,
    limit: usize,
    offset: usize,
) -> HistoryPageView {
    let next_offset = (records.len() > limit).then(|| offset.saturating_add(limit));
    records.truncate(limit);
    records.reverse();
    HistoryPageView {
        source: source.to_string(),
        records,
        next_offset,
    }
}

async fn acp_page(
    db: &Db,
    session_id: &str,
    options: &PageOptions,
    limit: usize,
    needle: Option<&str>,
) -> Result<HistoryPageView, PageError> {
    let mut sql = QueryBuilder::<Sqlite>::new(
        "SELECT turn, seq, kind, payload, created_at FROM chat_blocks WHERE session_id = ",
    );
    sql.push_bind(session_id);
    // The normalized ACP roles and kinds depend only on the journal kind.
    if let Some(role) = options.role {
        sql.push(
            " AND CASE kind WHEN 'user_message' THEN 'user' \
                  WHEN 'agent_message' THEN 'assistant' WHEN 'thought' THEN 'assistant' END = ",
        )
        .push_bind(role.as_str());
    }
    if !options.kinds.is_empty() {
        sql.push(" AND CASE kind WHEN 'user_message' THEN 'message' WHEN 'agent_message' THEN 'message' \
                  WHEN 'thought' THEN 'reasoning' WHEN 'tool_call' THEN 'tool_call' ELSE 'event' END \
                  IN (SELECT value FROM json_each(")
            .push_bind(serde_json::to_string(&options.kinds).map_err(anyhow::Error::from)?)
            .push("))");
    }
    sql.push(" ORDER BY turn DESC, seq DESC");
    if needle.is_none() {
        sql.push(" LIMIT ")
            .push_bind((limit + 1) as i64)
            .push(" OFFSET ")
            .push_bind(i64::try_from(options.offset).unwrap_or(i64::MAX));
    }
    // Search the normalized text with Rust's Unicode casing. Retain only the
    // page, including when the search skips many matches or finds none.
    let mut rows = sql.build_query_as::<ChatBlockRow>().fetch(db);
    let mut skip = if needle.is_some() { options.offset } else { 0 };
    let mut records = Vec::new();
    while let Some(row) = rows.try_next().await.map_err(anyhow::Error::from)? {
        let record = acp_record(&row.into());
        if matches_query(&record, needle) {
            if skip > 0 {
                skip -= 1;
            } else {
                records.push(record);
                if records.len() > limit {
                    break;
                }
            }
        }
    }
    Ok(finish_page("acp", records, limit, options.offset))
}

fn matches_query(record: &HistoryRecordView, needle: Option<&str>) -> bool {
    needle.is_none_or(|needle| searchable_text(record).to_lowercase().contains(needle))
}

fn acp_record(block: &crate::chat::ChatBlockView) -> HistoryRecordView {
    let payload = &block.payload;
    let text = |key: &str| {
        payload
            .get(key)
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
            .map(str::to_string)
    };
    let mut record = blank(
        format!("acp:{}:{}", block.turn, block.seq),
        "event",
        Some(block.created_at.clone()),
    );
    match block.kind.as_str() {
        kind::USER_MESSAGE => {
            record.kind = "message".to_string();
            record.role = Some("user".to_string());
            record.content = text("text");
        }
        kind::AGENT_MESSAGE => {
            record.kind = "message".to_string();
            record.role = Some("assistant".to_string());
            record.content = text("text");
        }
        kind::THOUGHT => {
            record.kind = "reasoning".to_string();
            record.role = Some("assistant".to_string());
            record.content = text("text");
        }
        kind::TOOL_CALL => {
            record.kind = "tool_call".to_string();
            record.tool_name = text("title").or_else(|| text("tool_kind"));
            // ACP ToolCall has no invocation-arguments field. Do not reinterpret
            // output content or locations as input.
            record.content = Some(crate::chatlog::tool_content_text(payload.get("content")))
                .filter(|text| !text.is_empty());
            record.tool_status = text("status");
            record.is_error = Some(record.tool_status.as_deref() == Some("failed"));
            record.locations = payload
                .get("locations")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|location| {
                    Some(HistoryLocationView {
                        path: location.get("path")?.as_str()?.to_string(),
                        line: location.get("line").and_then(Value::as_u64),
                    })
                })
                .collect();
        }
        other => {
            record.event_name = Some(other.to_string());
            record.content = Some(if other == kind::TURN_END {
                let reason = payload
                    .get("stop_reason")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                format!("turn ended: {reason}")
            } else {
                crate::chatlog::context_note(other, payload)
            });
        }
    }
    record
}

fn transcript_message_records(
    index: usize,
    message: &Message,
) -> impl Iterator<Item = HistoryRecordView> + '_ {
    message
        .blocks
        .iter()
        .enumerate()
        .map(move |(block_index, block)| {
            transcript_record(
                index,
                block_index,
                message.role,
                message.timestamp.as_deref(),
                block,
            )
        })
}

fn transcript_record(
    message_index: usize,
    block_index: usize,
    message_role: Role,
    timestamp: Option<&str>,
    block: &Block,
) -> HistoryRecordView {
    // Keep the historical prefix stable for stored status-update fingerprints.
    let cursor = format!("iris:{message_index}:{block_index}");
    let timestamp = timestamp.map(str::to_owned);
    let role = role_name(message_role).to_string();
    let mut record = match block {
        Block::Text { text } => {
            let kind = if message_role == Role::Context {
                "context"
            } else {
                "message"
            };
            let mut record = blank(cursor, kind, timestamp);
            record.role = Some(role);
            record.content = nonempty(text);
            record
        }
        Block::Thinking { text } => {
            let mut record = blank(cursor, "reasoning", timestamp);
            record.role = Some(role);
            record.content = nonempty(text);
            record
        }
        Block::ToolUse { name, input } => {
            let mut record = blank(cursor, "tool_call", timestamp);
            record.role = Some(role);
            record.tool_name = nonempty(name);
            record.tool_input = (!input.is_null()).then(|| input.clone());
            record
        }
        Block::ToolResult { output, is_error } => {
            let mut record = blank(cursor, "tool_result", timestamp);
            record.role = Some(role);
            record.content = nonempty(output);
            record.is_error = Some(*is_error);
            record
        }
        Block::Image => blank(cursor, "image", timestamp),
    };
    if record.kind == "context" {
        record.event_name = Some("context".to_string());
    }
    record
}

fn blank(cursor: String, kind: &str, timestamp: Option<String>) -> HistoryRecordView {
    HistoryRecordView {
        cursor,
        kind: kind.to_string(),
        role: None,
        content: None,
        tool_name: None,
        tool_input: None,
        tool_status: None,
        is_error: None,
        event_name: None,
        locations: Vec::new(),
        timestamp,
    }
}

fn nonempty(value: &str) -> Option<String> {
    (!value.is_empty()).then(|| value.to_string())
}

fn role_name(role: Role) -> &'static str {
    match role {
        Role::User => "user",
        Role::Assistant => "assistant",
        Role::Context => "context",
    }
}

fn searchable_text(record: &HistoryRecordView) -> String {
    let mut parts = vec![record.kind.as_str()];
    for value in [
        record.role.as_deref(),
        record.content.as_deref(),
        record.tool_name.as_deref(),
        record.tool_status.as_deref(),
        record.event_name.as_deref(),
    ]
    .into_iter()
    .flatten()
    {
        parts.push(value);
    }
    let input = record
        .tool_input
        .as_ref()
        .and_then(|value| serde_json::to_string(value).ok())
        .unwrap_or_default();
    let locations = record
        .locations
        .iter()
        .map(|location| location.path.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    format!("{} {input} {locations}", parts.join(" "))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use weaver_core::transcript::normalized::{Message, Role};

    /// An ACP session with `blocks` agent messages, the `n`th reading `m<n>`.
    async fn seed_acp_session(db: &Db, blocks: usize) -> (Session, Branch) {
        let branch = weaver_core::branch::upsert(db, "/repo", "weaver/history", "main")
            .await
            .unwrap();
        crate::session::insert(
            db,
            &crate::session::NewSession {
                id: "histsess".to_string(),
                branch_id: branch.id.clone(),
                work_dir: "/w".to_string(),
                term_session: "weaver-histsess".to_string(),
                agent_kind: "claude".to_string(),
                model: String::new(),
                effort: String::new(),
                status: "running".to_string(),
                github_repo: None,
                parent_branch_id: None,
                managed_by: None,
                created_by: None,
                protocol: "acp".to_string(),
                origin: "user".to_string(),
                class: "interactive".to_string(),
                tracking_issue_id: None,
            },
        )
        .await
        .unwrap();
        for seq in 0..blocks {
            crate::chat::insert(
                db,
                "histsess",
                0,
                seq as i64,
                kind::AGENT_MESSAGE,
                &json!({ "text": format!("m{seq}") }),
            )
            .await
            .unwrap();
        }
        let session = crate::session::get(db, "histsess").await.unwrap().unwrap();
        (session, branch)
    }

    #[tokio::test]
    async fn cue_keeps_dialogue_through_a_tool_burst_and_ignores_telemetry() {
        let db = crate::db::connect_in_memory().await.unwrap();
        let (session, branch) = seed_acp_session(&db, 1).await;
        let insert = async |turn, seq, kind: &str, payload: Value| {
            crate::chat::insert(&db, &session.id, turn, seq, kind, &payload)
                .await
                .unwrap();
        };
        insert(
            0,
            1,
            kind::TOOL_CALL,
            json!({"title":"old", "status":"failed"}),
        )
        .await;
        insert(1, 0, kind::USER_MESSAGE, json!({"text":"Run the tests"})).await;
        insert(1, 1, kind::AGENT_MESSAGE, json!({"text":" \n "})).await;
        for seq in 2..32 {
            insert(
                1,
                seq,
                kind::TOOL_CALL,
                json!({"title":format!("check {seq}"), "status":"completed"}),
            )
            .await;
        }
        let records = cue_records(&db, &session, &branch).await.unwrap();
        let cursors: Vec<_> = records
            .iter()
            .map(|record| record.cursor.as_str())
            .collect();
        assert_eq!(
            cursors,
            ["acp:0:0", "acp:1:0", "acp:1:29", "acp:1:30", "acp:1:31"]
        );

        insert(2, 0, kind::USAGE, json!({"used":9,"size":10})).await;
        assert_eq!(cue_records(&db, &session, &branch).await.unwrap(), records);
        insert(
            2,
            1,
            kind::TOOL_CALL,
            json!({"title":"regression", "status":"failed"}),
        )
        .await;
        let updated = cue_records(&db, &session, &branch).await.unwrap();
        assert_eq!(updated.len(), 3);
        assert_eq!(updated.last().unwrap().is_error, Some(true));
    }

    #[tokio::test]
    async fn acp_history_pages_and_searches_older_records() {
        let db = crate::db::connect_in_memory().await.unwrap();
        let total = 552;
        let (session, branch) = seed_acp_session(&db, total).await;

        let newest = page(
            &db,
            &session,
            &branch,
            PageOptions {
                limit: Some(2),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let content = |page: &HistoryPageView, at: usize| page.records[at].content.clone().unwrap();
        assert_eq!(newest.records.len(), 2);
        assert_eq!(content(&newest, 0), format!("m{}", total - 2));
        assert_eq!(content(&newest, 1), format!("m{}", total - 1));
        assert_eq!(newest.next_offset, Some(2));

        // Search must include the oldest record, beyond the newest page.
        let found = page(
            &db,
            &session,
            &branch,
            PageOptions {
                query: Some("m0".to_string()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(found.records.len(), 1);
        assert_eq!(content(&found, 0), "m0");
        assert!(found.next_offset.is_none(), "nothing older matches");

        let older = page(
            &db,
            &session,
            &branch,
            PageOptions {
                offset: newest.next_offset.unwrap(),
                limit: Some(1),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(content(&older, 0), format!("m{}", total - 3));
    }

    #[tokio::test]
    async fn history_filters_roles_before_applying_offsets() {
        let db = crate::db::connect_in_memory().await.unwrap();
        let (session, branch) = seed_acp_session(&db, 3).await;
        crate::chat::insert(
            &db,
            &session.id,
            1,
            0,
            kind::USER_MESSAGE,
            &json!({"text":"old constraint"}),
        )
        .await
        .unwrap();
        crate::chat::insert(
            &db,
            &session.id,
            2,
            0,
            kind::USER_MESSAGE,
            &json!({"text":"new request"}),
        )
        .await
        .unwrap();
        let options = || PageOptions {
            role: Some(weaver_api::HistoryRole::User),
            limit: Some(1),
            ..Default::default()
        };
        let newest = page(&db, &session, &branch, options()).await.unwrap();
        assert_eq!(newest.records[0].content.as_deref(), Some("new request"));
        assert_eq!(newest.next_offset, Some(1));
        let older = page(
            &db,
            &session,
            &branch,
            PageOptions {
                offset: 1,
                ..options()
            },
        )
        .await
        .unwrap();
        assert_eq!(older.records[0].content.as_deref(), Some("old constraint"));
        assert!(older.next_offset.is_none());
        assert!(page(
            &db,
            &session,
            &branch,
            PageOptions {
                offset: usize::MAX,
                ..options()
            }
        )
        .await
        .unwrap()
        .records
        .is_empty());
    }

    #[test]
    fn normalized_tool_input_is_optional_but_preserved_when_present() {
        let log = normalized::Log {
            source: "codex".to_string(),
            messages: vec![Message::new(
                Role::Assistant,
                Some("now".to_string()),
                vec![
                    Block::ToolUse {
                        name: "exec".to_string(),
                        input: json!({ "cmd": "cargo test" }),
                    },
                    Block::tool_result("ok", false),
                ],
            )],
            ..Default::default()
        };
        let records: Vec<_> = transcript_message_records(0, &log.messages[0]).collect();
        assert_eq!(records[0].kind, "tool_call");
        assert_eq!(records[0].tool_input, Some(json!({ "cmd": "cargo test" })));
        assert_eq!(records[1].kind, "tool_result");
    }

    #[test]
    fn acp_tool_activity_does_not_invent_arguments() {
        let record = acp_record(&crate::chat::ChatBlockView {
            turn: 2,
            seq: 3,
            kind: kind::TOOL_CALL.to_string(),
            payload: json!({
                "title": "Run tests",
                "status": "completed",
                "content": [{ "type": "text", "text": "all green" }],
                "locations": [{ "path": "/repo/src.rs", "line": 7 }]
            }),
            created_at: "now".to_string(),
        });
        assert_eq!(record.cursor, "acp:2:3");
        assert_eq!(record.tool_name.as_deref(), Some("Run tests"));
        assert_eq!(record.content.as_deref(), Some("all green"));
        assert!(record.tool_input.is_none());
    }
}
