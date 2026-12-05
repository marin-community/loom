-- The ACP client now identifies requests by string ids (the crate assigns
-- UUIDs). `input_request_id` was declared INTEGER (migration 0039), and
-- SQLite cannot change a column's affinity in place: a plain
-- `UPDATE ... SET input_request_id = CAST(input_request_id AS TEXT)` re-applies
-- INTEGER affinity on store, so the stored value stays an integer and the
-- cast is inert. Rebuild the table instead: the new column is TEXT, and the
-- legacy integer ids are carried over through a CAST that now sticks, so
-- every stored id decodes as TEXT and future `input_request_id = ?`
-- comparisons bound as TEXT can match the legacy rows.
CREATE TABLE conversation_inbox_new (
    delivery_key TEXT PRIMARY KEY,
    review_id INTEGER,
    branch_id TEXT NOT NULL,
    preferred_session_id TEXT NOT NULL,
    claimed_session_id TEXT,
    payload TEXT NOT NULL,
    source_session_id TEXT,
    source_channel_id TEXT,
    source_message_id TEXT,
    state TEXT NOT NULL DEFAULT 'queued',
    claim_token TEXT,
    claim_owner TEXT,
    claimed_at TEXT,
    consumed_at TEXT,
    created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now')),
    interrupt_at TEXT,
    editable INTEGER NOT NULL DEFAULT 0,
    author TEXT,
    resources TEXT NOT NULL DEFAULT '[]',
    coalesce_key TEXT,
    input_request_id TEXT,
    input_turn INTEGER,
    input_method TEXT
);
INSERT INTO conversation_inbox_new (
    delivery_key, review_id, branch_id, preferred_session_id, claimed_session_id,
    payload, source_session_id, source_channel_id, source_message_id,
    state, claim_token, claim_owner, claimed_at, consumed_at, created_at,
    interrupt_at, editable, author, resources, coalesce_key,
    input_request_id, input_turn, input_method
)
SELECT
    delivery_key, review_id, branch_id, preferred_session_id, claimed_session_id,
    payload, source_session_id, source_channel_id, source_message_id,
    state, claim_token, claim_owner, claimed_at, consumed_at, created_at,
    interrupt_at, editable, author, resources, coalesce_key,
    CAST(input_request_id AS TEXT), input_turn, input_method
FROM conversation_inbox;
DROP TABLE conversation_inbox;
ALTER TABLE conversation_inbox_new RENAME TO conversation_inbox;
CREATE INDEX idx_conversation_inbox_ready
    ON conversation_inbox(branch_id, state, created_at);
