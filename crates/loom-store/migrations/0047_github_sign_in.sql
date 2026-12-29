-- A GitHub sign-in stores an expiring access token and the refresh token that
-- renews it. A personal access token leaves both columns NULL.
ALTER TABLE user_github_tokens ADD COLUMN expires_at TEXT;
ALTER TABLE user_github_tokens ADD COLUMN refresh_token TEXT;
