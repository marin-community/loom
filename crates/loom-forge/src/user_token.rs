//! A user's own GitHub credential, stored in the `user_github_tokens` table:
//! either a pasted fine-grained PAT, or a GitHub sign-in whose expiring access
//! token [`crate::github_sign_in`] renews.
//!
//! Loom selects this token for an ordinary interactive session launched by that
//! user. Sessions use their profile-approved GitHub App credential when the
//! Account PAT is not selected. Restricted sessions use Loom's App-backed fixed
//! GitHub tools.
//!
//! The value is **near write-only** over the API: callers learn only *that* a
//! token is set, when it changed, and its last 8 characters (enough to tell
//! tokens apart, not enough to reconstruct one), never the token itself.
//! Export into ordinary shared sessions is blast-radius reduction rather than
//! isolation; restricted sessions avoid that export entirely.

use anyhow::Result;
use serde::Serialize;
use sqlx::Row;

use crate::db::{now_iso, Db};

/// The access and refresh tokens of a GitHub sign-in.
#[derive(Clone, PartialEq, sqlx::FromRow)]
pub struct SignIn {
    pub token: String,
    pub expires_at: String,
    pub refresh_token: String,
}

/// Whether a user has a token set, when it last changed, and its last 8
/// characters — the near write-only status the account pane renders and the
/// API returns. Never the full token.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TokenStatus {
    pub set: bool,
    pub updated_at: Option<String>,
    pub last8: Option<String>,
    /// Whether the credential is a GitHub sign-in, which Loom renews.
    pub signed_in: bool,
}

/// The stored token for `username`, if any. Used only while assembling the
/// user's ordinary interactive session environment and never exposed by API.
pub async fn get(db: &Db, username: &str) -> Result<Option<String>> {
    let row = sqlx::query("SELECT token FROM user_github_tokens WHERE username = ?")
        .bind(username)
        .fetch_optional(db)
        .await?;
    Ok(row.map(|r| r.get::<String, _>("token")))
}

/// Whether `username` has a token set, plus its timestamp and last 8
/// characters — the near write-only view. The full token never leaves the
/// database: `SUBSTR` computes the suffix in the query itself.
pub async fn status(db: &Db, username: &str) -> Result<TokenStatus> {
    let row = sqlx::query(
        "SELECT SUBSTR(token, -8) AS last8, updated_at, refresh_token IS NOT NULL AS signed_in
         FROM user_github_tokens WHERE username = ?",
    )
    .bind(username)
    .fetch_optional(db)
    .await?;
    Ok(match row {
        Some(r) => TokenStatus {
            set: true,
            updated_at: Some(r.get::<String, _>("updated_at")),
            last8: Some(r.get::<String, _>("last8")),
            signed_in: r.get("signed_in"),
        },
        None => TokenStatus {
            set: false,
            updated_at: None,
            last8: None,
            signed_in: false,
        },
    })
}

/// The stored GitHub sign-in for `username`, or `None` when the user has no
/// credential or pasted a PAT.
pub async fn sign_in(db: &Db, username: &str) -> Result<Option<SignIn>> {
    Ok(sqlx::query_as(
        "SELECT token, expires_at, refresh_token FROM user_github_tokens
         WHERE username = ? AND refresh_token IS NOT NULL",
    )
    .bind(username)
    .fetch_optional(db)
    .await?)
}

/// Store a completed GitHub sign-in, replacing the user's current credential.
pub async fn set_sign_in(db: &Db, username: &str, sign_in: &SignIn) -> Result<()> {
    sqlx::query(
        "INSERT INTO user_github_tokens (username, token, expires_at, refresh_token, updated_at)
         VALUES (?, ?, ?, ?, ?)
         ON CONFLICT(username) DO UPDATE
           SET token = excluded.token, expires_at = excluded.expires_at,
               refresh_token = excluded.refresh_token, updated_at = excluded.updated_at",
    )
    .bind(username)
    .bind(&sign_in.token)
    .bind(&sign_in.expires_at)
    .bind(&sign_in.refresh_token)
    .bind(now_iso())
    .execute(db)
    .await?;
    tracing::info!(username, "github sign-in stored");
    Ok(())
}

/// Replace the tokens of the sign-in that holds `renewed_from`. Returns `false`
/// when the user changed or removed the credential during the renewal.
pub async fn renew_sign_in(
    db: &Db,
    username: &str,
    renewed_from: &str,
    sign_in: &SignIn,
) -> Result<bool> {
    let res = sqlx::query(
        "UPDATE user_github_tokens SET token = ?, expires_at = ?, refresh_token = ?
         WHERE username = ? AND refresh_token = ?",
    )
    .bind(&sign_in.token)
    .bind(&sign_in.expires_at)
    .bind(&sign_in.refresh_token)
    .bind(username)
    .bind(renewed_from)
    .execute(db)
    .await?;
    Ok(res.rows_affected() > 0)
}

/// Delete the sign-in that holds `refresh_token`, after GitHub rejected it.
pub async fn remove_rejected_sign_in(db: &Db, username: &str, refresh_token: &str) -> Result<()> {
    sqlx::query("DELETE FROM user_github_tokens WHERE username = ? AND refresh_token = ?")
        .bind(username)
        .bind(refresh_token)
        .execute(db)
        .await?;
    Ok(())
}

/// Upsert `username`'s pasted PAT, replacing the user's current credential.
pub async fn set(db: &Db, username: &str, token: &str) -> Result<()> {
    let now = now_iso();
    sqlx::query(
        "INSERT INTO user_github_tokens (username, token, updated_at) VALUES (?, ?, ?)
         ON CONFLICT(username) DO UPDATE
           SET token = excluded.token, updated_at = excluded.updated_at,
               expires_at = NULL, refresh_token = NULL",
    )
    .bind(username)
    .bind(token)
    .bind(&now)
    .execute(db)
    .await?;
    tracing::info!(username, "github token set");
    Ok(())
}

/// Delete `username`'s token. Removing an absent token is a no-op (`false`).
pub async fn remove(db: &Db, username: &str) -> Result<bool> {
    let res = sqlx::query("DELETE FROM user_github_tokens WHERE username = ?")
        .bind(username)
        .execute(db)
        .await?;
    let removed = res.rows_affected() > 0;
    tracing::info!(username, removed, "github token removed");
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn seed_user(db: &Db, username: &str) {
        sqlx::query("INSERT INTO users (username) VALUES (?)")
            .bind(username)
            .execute(db)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn set_get_status_remove_round_trip() {
        let db = crate::db::connect_in_memory().await.unwrap();
        seed_user(&db, "alice").await;

        assert_eq!(
            status(&db, "alice").await.unwrap(),
            TokenStatus {
                set: false,
                updated_at: None,
                last8: None,
                signed_in: false,
            }
        );
        assert!(get(&db, "alice").await.unwrap().is_none());

        set(&db, "alice", "github_pat_abc").await.unwrap();
        assert_eq!(
            get(&db, "alice").await.unwrap().as_deref(),
            Some("github_pat_abc")
        );
        let status = status(&db, "alice").await.unwrap();
        assert!(status.set);
        assert!(status.updated_at.is_some());
        assert_eq!(status.last8.as_deref(), Some("_pat_abc"));

        set(&db, "alice", "github_pat_rotated").await.unwrap();
        assert_eq!(
            get(&db, "alice").await.unwrap().as_deref(),
            Some("github_pat_rotated")
        );
        assert!(remove(&db, "alice").await.unwrap());
        assert!(!remove(&db, "alice").await.unwrap());
        assert!(get(&db, "alice").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn tokens_are_scoped_per_user() {
        let db = crate::db::connect_in_memory().await.unwrap();
        seed_user(&db, "alice").await;
        seed_user(&db, "bob").await;
        set(&db, "alice", "alice-tok").await.unwrap();
        set(&db, "bob", "bob-tok").await.unwrap();

        assert_eq!(
            get(&db, "alice").await.unwrap().as_deref(),
            Some("alice-tok")
        );
        assert_eq!(get(&db, "bob").await.unwrap().as_deref(), Some("bob-tok"));
        remove(&db, "alice").await.unwrap();
        assert!(get(&db, "alice").await.unwrap().is_none());
        assert_eq!(get(&db, "bob").await.unwrap().as_deref(), Some("bob-tok"));
    }
}
