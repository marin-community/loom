CREATE INDEX idx_sessions_archived_created_at
    ON sessions(created_at DESC, id DESC, created_by, class, managed_by, agent_kind, status)
    WHERE status = 'archived' AND managed_by IS NULL AND agent_kind != 'concierge';
