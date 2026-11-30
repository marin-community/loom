CREATE INDEX idx_sessions_unarchived_created_at
    ON sessions(created_at DESC) WHERE status != 'archived';
