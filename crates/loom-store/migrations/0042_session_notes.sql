-- A user-owned free-form memo per session. Pure operator context: unlike the
-- branch's goal/description it is never surfaced to the agent.
ALTER TABLE sessions ADD COLUMN notes TEXT NOT NULL DEFAULT '';
