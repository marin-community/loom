-- A user-authored free-form memo per session, edited from the dashboard. Not
-- part of the agent's prompt or runtime context.
ALTER TABLE sessions ADD COLUMN notes TEXT NOT NULL DEFAULT '';
