//! Per-user GitHub sign-in through the App's device flow.
//!
//! The user approves a short code on github.com, and Loom stores the resulting
//! user access token and refresh token. GitHub limits the token to what both the
//! user and the App may do. The flow needs only the App's public client id: no
//! client secret and no App private key.
//!
//! Access tokens expire after eight hours. [`token`] renews one that is close to
//! its expiry, so callers ask for the current token each time they use it.

use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use serde::Deserialize;
use weaver_core::db::iso_in_seconds;

use crate::user_token::{self, SignIn};
use crate::Db;

const GITHUB_BASE: &str = "https://github.com";
const DEVICE_GRANT: &str = "urn:ietf:params:oauth:grant-type:device_code";
const HTTP_TIMEOUT: Duration = Duration::from_secs(15);
/// Renew this long before the expiry, so a token outlives the git or `gh`
/// command that asked for it.
const RENEW_BEFORE_EXPIRY_SECONDS: i64 = 15 * 60;
/// RFC 8628: a `slow_down` answer adds this to the poll interval.
const SLOW_DOWN: Duration = Duration::from_secs(5);

/// GitHub rotates the refresh token at each renewal and rejects the previous
/// one, so only one renewal may run at a time.
static RENEWAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// The code that the user enters at `verification_uri`.
#[derive(Debug, Clone, Deserialize)]
pub struct DeviceCode {
    device_code: String,
    pub user_code: String,
    pub verification_uri: String,
    pub expires_in: u64,
    interval: u64,
}

#[derive(Deserialize)]
struct OAuthError {
    error: String,
    error_description: Option<String>,
}

impl OAuthError {
    fn message(&self) -> &str {
        self.error_description.as_deref().unwrap_or(&self.error)
    }
}

/// GitHub answers OAuth failures with HTTP 200 and an `error` field.
#[derive(Deserialize)]
#[serde(untagged)]
enum Answer<T> {
    Failed(OAuthError),
    Granted(T),
}

#[derive(Deserialize)]
struct TokenGrant {
    access_token: String,
    expires_in: i64,
    refresh_token: String,
}

impl TokenGrant {
    fn into_sign_in(self) -> Result<SignIn> {
        Ok(SignIn {
            token: self.access_token,
            expires_at: iso_in_seconds(self.expires_in)
                .context("GitHub returned an invalid token lifetime")?,
            refresh_token: self.refresh_token,
        })
    }
}

async fn client_id(db: &Db) -> Result<String> {
    let client_id = crate::auth::oauth_client_id(db).await;
    if client_id.is_empty() {
        bail!("GitHub sign-in needs the GitHub App's client id");
    }
    Ok(client_id)
}

/// The response body can carry tokens, so a decoding error must not quote it.
async fn post<T: serde::de::DeserializeOwned>(
    url: String,
    form: serde_json::Value,
) -> Result<Answer<T>> {
    let response = reqwest::Client::new()
        .post(&url)
        .timeout(HTTP_TIMEOUT)
        .header(reqwest::header::ACCEPT, "application/json")
        .header(reqwest::header::USER_AGENT, "loom")
        .json(&form)
        .send()
        .await
        .with_context(|| format!("requesting {url}"))?;
    let status = response.status();
    let body = response
        .bytes()
        .await
        .with_context(|| format!("reading {url}"))?;
    serde_json::from_slice(&body)
        .map_err(|_| anyhow!("unexpected answer from {url} (HTTP {status})"))
}

/// Start a sign-in for `username`. A background task waits for the approval and
/// stores the sign-in; [`user_token::status`] then reports it.
pub async fn start(db: &Db, username: &str) -> Result<DeviceCode> {
    start_at(GITHUB_BASE, db, username).await
}

async fn start_at(base: &str, db: &Db, username: &str) -> Result<DeviceCode> {
    let client_id = client_id(db).await?;
    let answer = post::<DeviceCode>(
        format!("{base}/login/device/code"),
        // `offline_access` makes the access token expire even when the App
        // opted out of expiring user tokens.
        serde_json::json!({ "client_id": client_id, "scope": "offline_access" }),
    )
    .await?;
    let code = match answer {
        Answer::Granted(code) => code,
        Answer::Failed(error) => bail!("GitHub refused the sign-in: {}", error.message()),
    };
    let (base, db, username, pending) = (
        base.to_string(),
        db.clone(),
        username.to_string(),
        code.clone(),
    );
    weaver_core::spawn_boxed(Box::pin(async move {
        match wait_for_approval(&base, &client_id, &pending).await {
            Ok(sign_in) => {
                if let Err(error) = user_token::set_sign_in(&db, &username, &sign_in).await {
                    tracing::warn!(%username, %error, "could not store the GitHub sign-in");
                }
            }
            Err(error) => tracing::warn!(%username, %error, "GitHub sign-in did not complete"),
        }
    }));
    Ok(code)
}

async fn wait_for_approval(base: &str, client_id: &str, code: &DeviceCode) -> Result<SignIn> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(code.expires_in);
    let mut interval = Duration::from_secs(code.interval);
    while tokio::time::Instant::now() < deadline {
        tokio::time::sleep(interval).await;
        let answer = post::<TokenGrant>(
            format!("{base}/login/oauth/access_token"),
            serde_json::json!({
                "client_id": client_id,
                "device_code": code.device_code,
                "grant_type": DEVICE_GRANT,
            }),
        )
        .await;
        match answer {
            Ok(Answer::Granted(grant)) => return grant.into_sign_in(),
            Ok(Answer::Failed(error)) => match error.error.as_str() {
                "authorization_pending" => {}
                "slow_down" => interval += SLOW_DOWN,
                _ => bail!("{}", error.message()),
            },
            // One lost request must not end a sign-in that the user is approving.
            Err(error) => tracing::debug!(%error, "GitHub sign-in poll failed"),
        }
    }
    bail!("the code expired before it was approved")
}

/// The current access token of `username`'s GitHub sign-in, renewed when it is
/// close to its expiry. `None` when the user is not signed in to GitHub.
pub async fn token(db: &Db, username: &str) -> Result<Option<String>> {
    token_at(GITHUB_BASE, db, username).await
}

fn needs_renewal(sign_in: &SignIn) -> bool {
    // Stored instants order lexicographically.
    iso_in_seconds(RENEW_BEFORE_EXPIRY_SECONDS).is_none_or(|limit| sign_in.expires_at < limit)
}

async fn token_at(base: &str, db: &Db, username: &str) -> Result<Option<String>> {
    match user_token::sign_in(db, username).await? {
        None => return Ok(None),
        Some(sign_in) if !needs_renewal(&sign_in) => return Ok(Some(sign_in.token)),
        Some(_) => {}
    }
    let _renewal = RENEWAL.lock().await;
    // Another caller can have renewed the token while this one waited.
    let Some(sign_in) = user_token::sign_in(db, username).await? else {
        return Ok(None);
    };
    if !needs_renewal(&sign_in) {
        return Ok(Some(sign_in.token));
    }
    let answer = post::<TokenGrant>(
        format!("{base}/login/oauth/access_token"),
        serde_json::json!({
            "client_id": client_id(db).await?,
            "grant_type": "refresh_token",
            "refresh_token": sign_in.refresh_token,
        }),
    )
    .await?;
    match answer {
        Answer::Granted(grant) => {
            let renewed = grant.into_sign_in()?;
            if !user_token::renew_sign_in(db, username, &sign_in.refresh_token, &renewed).await? {
                bail!("the GitHub credential changed during its renewal; try again");
            }
            tracing::info!(username, "github sign-in renewed");
            Ok(Some(renewed.token))
        }
        Answer::Failed(error) if error.error == "bad_refresh_token" => {
            user_token::remove_rejected_sign_in(db, username, &sign_in.refresh_token).await?;
            bail!("the GitHub sign-in is no longer valid; sign in again in Settings > Account")
        }
        Answer::Failed(error) => bail!("GitHub did not renew the sign-in: {}", error.message()),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    use axum::{extract::State, routing::post, Json, Router};
    use serde_json::{json, Value};

    use super::*;

    /// A fake github.com that hands out scripted token answers in order and
    /// records the requests.
    #[derive(Clone, Default)]
    struct FakeGithub {
        answers: Arc<Mutex<VecDeque<Value>>>,
        requests: Arc<Mutex<Vec<Value>>>,
    }

    impl FakeGithub {
        async fn serve(answers: impl IntoIterator<Item = Value>) -> (Self, String) {
            let github = Self::default();
            github.answers.lock().unwrap().extend(answers);
            let app = Router::new()
                .route(
                    "/login/device/code",
                    post(|| async {
                        Json(json!({
                            "device_code": "device-secret",
                            "user_code": "WDJB-MJHT",
                            "verification_uri": "https://github.com/login/device",
                            "expires_in": 900,
                            "interval": 0,
                        }))
                    }),
                )
                .route(
                    "/login/oauth/access_token",
                    post(
                        |State(github): State<FakeGithub>, Json(request): Json<Value>| async move {
                            github.requests.lock().unwrap().push(request);
                            Json(github.answers.lock().unwrap().pop_front().unwrap())
                        },
                    ),
                )
                .with_state(github.clone());
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            (github, base)
        }
    }

    fn grant(token: &str, refresh_token: &str) -> Value {
        json!({ "access_token": token, "expires_in": 28800, "refresh_token": refresh_token })
    }

    async fn db_with_user() -> Db {
        let db = crate::db::connect_in_memory().await.unwrap();
        sqlx::query("INSERT INTO users (username) VALUES ('alice')")
            .execute(&db)
            .await
            .unwrap();
        weaver_core::config::apply(
            &db,
            &[(
                crate::auth::GH_CLIENT_ID_KEY.to_string(),
                Some("Iv1.public".to_string()),
            )],
        )
        .await
        .unwrap();
        db
    }

    async fn store_expiring(db: &Db, seconds: i64) {
        let sign_in = SignIn {
            token: "old".to_string(),
            expires_at: iso_in_seconds(seconds).unwrap(),
            refresh_token: "refresh-1".to_string(),
        };
        user_token::set_sign_in(db, "alice", &sign_in)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn approved_code_is_stored_after_pending_polls() {
        let db = db_with_user().await;
        let (_github, base) = FakeGithub::serve([
            json!({ "error": "authorization_pending" }),
            grant("user-token", "refresh-1"),
        ])
        .await;

        let code = start_at(&base, &db, "alice").await.unwrap();
        assert_eq!(code.user_code, "WDJB-MJHT");

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !user_token::status(&db, "alice").await.unwrap().signed_in {
            assert!(tokio::time::Instant::now() < deadline, "never signed in");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            token_at(&base, &db, "alice").await.unwrap().as_deref(),
            Some("user-token")
        );
    }

    #[tokio::test]
    async fn denied_code_ends_the_sign_in() {
        let (_github, base) = FakeGithub::serve([json!({ "error": "access_denied" })]).await;
        let code = DeviceCode {
            device_code: "device-secret".to_string(),
            user_code: "WDJB-MJHT".to_string(),
            verification_uri: String::new(),
            expires_in: 900,
            interval: 0,
        };
        assert!(wait_for_approval(&base, "Iv1.public", &code).await.is_err());
    }

    /// GitHub accepts each refresh token once, so concurrent callers must share
    /// one renewal. The fake has a single answer: a second request would fail.
    #[tokio::test]
    async fn concurrent_callers_share_one_renewal() {
        let db = db_with_user().await;
        store_expiring(&db, 60).await;
        let (github, base) = FakeGithub::serve([grant("new", "refresh-2")]).await;

        let (first, second) =
            tokio::join!(token_at(&base, &db, "alice"), token_at(&base, &db, "alice"));

        assert_eq!(first.unwrap().as_deref(), Some("new"));
        assert_eq!(second.unwrap().as_deref(), Some("new"));
        let requests = github.requests.lock().unwrap().clone();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0]["refresh_token"], "refresh-1");
        let stored = user_token::sign_in(&db, "alice").await.unwrap().unwrap();
        assert_eq!(stored.refresh_token, "refresh-2");
    }

    #[tokio::test]
    async fn rejected_refresh_token_signs_the_user_out() {
        let db = db_with_user().await;
        store_expiring(&db, -60).await;
        let (_github, base) = FakeGithub::serve([json!({ "error": "bad_refresh_token" })]).await;

        let error = token_at(&base, &db, "alice").await.unwrap_err();

        assert!(error.to_string().contains("sign in again"), "{error}");
        assert!(!user_token::status(&db, "alice").await.unwrap().set);
    }

    #[tokio::test]
    async fn other_renewal_failures_keep_the_sign_in() {
        let db = db_with_user().await;
        store_expiring(&db, -60).await;
        let (_github, base) = FakeGithub::serve([json!({ "error": "server_error" })]).await;

        assert!(token_at(&base, &db, "alice").await.is_err());
        assert!(user_token::status(&db, "alice").await.unwrap().signed_in);
    }

    #[tokio::test]
    async fn pasted_token_replaces_the_sign_in() {
        let db = db_with_user().await;
        store_expiring(&db, 3600).await;
        user_token::set(&db, "alice", "github_pat_x").await.unwrap();

        assert_eq!(token(&db, "alice").await.unwrap(), None);
        assert!(!user_token::status(&db, "alice").await.unwrap().signed_in);
    }
}
