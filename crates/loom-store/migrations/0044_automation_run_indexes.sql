CREATE INDEX idx_automation_runs_active_created
    ON automation_runs(created_at DESC)
    WHERE status NOT IN ('completed', 'cancelled');

CREATE INDEX idx_automation_runs_reconcile
    ON automation_runs(status, updated_at)
    WHERE source != 'watch' AND status IN ('running', 'creating');
