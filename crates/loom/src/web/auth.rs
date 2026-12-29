use std::net::{IpAddr, SocketAddr};

use axum::{
    extract::{ConnectInfo, Query, Request, State},
    http::{header, HeaderMap, Method, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
    Json,
};
use serde::Deserialize;
use serde_json::json;
use weaver_api::operations::auth::{
    automation_token, federations, github_config, github_token, me, set_password, tokens, users,
};
use weaver_api::{
    AuthMethods, AutomationTokenView, CreatedTokenView, FederationReq, FederationView,
    GithubConfigView, GithubSignInView, GithubTokenStatusView, LoginReq, MeView,
    RemoveFederationResult, RemoveUserResult, RevokeTokenResult, TokenView, UserAuthorizationKind,
    UserRole, UserView,
};

use crate::auth::{self, Grant, Principal};
use crate::config;
use crate::user_token;

use super::operations::{register, Bound, OperationContext};
use super::{ApiResult, AppError, AppState};

// ===========================================================================
// Authentication
//
// Three credentials resolve to one `auth::Principal`: an `Authorization: Bearer`
// API token, a login session cookie, or a trusted-loopback request. The
// `require_auth` middleware enforces this on every route except the public login
// routes (`/auth/me`, `/auth/login`, `/auth/logout`, `/auth/github/*`), the
// cryptographically authenticated federation/webhook routes, and
// health/readiness probes. The root `/metrics` route is outside this nested API
// middleware entirely. The crypto and storage live in `crate::auth`; this is
// the HTTP glue.
// ===========================================================================

/// The login cookie's `Max-Age` in seconds, derived from the stored-session TTL
/// so the cookie and the server-side expiry can't drift apart.
const SESSION_MAX_AGE: i64 = auth::SESSION_TTL_DAYS * 24 * 60 * 60;
/// The short-lived cookie carrying the OAuth CSRF state across the round-trip.
const OAUTH_STATE_COOKIE: &str = "loom_oauth_state";
/// The short-lived cookie carrying where to land after GitHub sign-in.
const LOGIN_NEXT_COOKIE: &str = "loom_login_next";
/// The GitHub OAuth callback path — the redirect URI registered on the app and
/// reported to the settings UI.
const GITHUB_CALLBACK_PATH: &str = "/api/auth/github/callback";
const FORWARDED_HEADER: &str = "x-loom-forwarded";

fn unauthorized(message: &str) -> AppError {
    AppError::new(StatusCode::UNAUTHORIZED, message)
}

pub(super) async fn is_session_descendant(st: &AppState, ancestor: &str, candidate: &str) -> bool {
    sqlx::query_scalar::<_, bool>(
        "WITH RECURSIVE tree(id) AS (
           SELECT id FROM sessions WHERE id = ?
           UNION ALL
           SELECT child.id FROM sessions child JOIN tree ON child.parent_session_id = tree.id
         )
         SELECT EXISTS(SELECT 1 FROM tree WHERE id = ?)",
    )
    .bind(ancestor)
    .bind(candidate)
    .fetch_one(&st.db)
    .await
    .unwrap_or(false)
}

pub(super) async fn branch_belongs_to_session_tree(
    st: &AppState,
    ancestor: &str,
    branch_id: &str,
) -> bool {
    sqlx::query_scalar::<_, bool>(
        "WITH RECURSIVE tree(id, branch_id) AS (
           SELECT id, branch_id FROM sessions WHERE id = ?
           UNION ALL
           SELECT child.id, child.branch_id
           FROM sessions child JOIN tree ON child.parent_session_id = tree.id
         )
         SELECT EXISTS(SELECT 1 FROM tree WHERE branch_id = ?)",
    )
    .bind(ancestor)
    .bind(branch_id)
    .fetch_one(&st.db)
    .await
    .unwrap_or(false)
}

/// Whether `principal`'s grant permits `method raw_path`. The router runs this
/// over every request.
///
/// Almost every request is a registered operation, and an operation's authority
/// is complete without help from here: `actor` decides who may call it, and
/// `authorize()` at the dispatcher decides the grants and the resource its
/// `Scoped` input names. So this function's whole job is the *handful* of
/// authenticated routes that are not operations.
///
/// The IDE proxy is a raw byte proxy into a container; it is never going to be
/// an operation, and has no typed input, so it needs a resource check here
/// against the session id in the path.
pub(super) async fn grant_allows(
    st: &AppState,
    principal: &Principal,
    method: &axum::http::Method,
    raw_path: &str,
) -> bool {
    if let Some(operation) = weaver_api::operation_for_request(method.as_str(), raw_path) {
        return operation_grant_allows(principal, operation);
    }
    if principal.is_admin() {
        return true;
    }
    let path = raw_path.strip_prefix("/api").unwrap_or(raw_path);
    // The registry describing itself. Readable by anything holding a
    // credential: an agent discovers which operations exist through it, and
    // it reports only what `/api/operations` would report to any caller.
    let discovery = *method == axum::http::Method::GET
        && (matches!(path, "/meta" | "/operations" | "/openapi.json")
            || path.starts_with("/operations/"));
    match &principal.grant {
        Grant::Anonymous => false,
        Grant::Admin => true,
        Grant::User => discovery || super::is_ide_proxy_path(path),
        // An automation credential exists to report runs (`runs.create`,
        // `actor = Internal`); it reaches no raw path at all.
        Grant::Automation { .. } => false,
        Grant::Session { session_id, .. } => {
            if discovery {
                return true;
            }
            let Some(target) = ide_proxy_session(path) else {
                return false;
            };
            is_session_descendant(st, session_id, target).await
        }
    }
}

/// The session id an IDE-proxy path addresses, if it is one.
///
/// [`super::is_ide_proxy_path`] answers the same question without the id, and
/// this deliberately parses the same paths: one accepting a path the other
/// rejects (or parses differently) would be a hole.
fn ide_proxy_session(path: &str) -> Option<&str> {
    let path = path.strip_prefix("/api").unwrap_or(path);
    let rest = path.strip_prefix("/sessions/")?;
    let (id, after) = rest.split_once('/')?;
    (after == "ide" || after.starts_with("ide/")).then_some(id)
}

/// Enforce the operation registry at the API boundary. CLI and MCP adapters
/// therefore cannot widen authority by choosing a different transport.
pub(super) fn operation_grant_allows(
    principal: &Principal,
    operation: &weaver_api::OperationSpec,
) -> bool {
    if operation.actor == weaver_api::ActorPolicy::Anonymous {
        return true;
    }
    match &principal.grant {
        Grant::Anonymous => false,
        Grant::Admin => operation.actor != weaver_api::ActorPolicy::SessionOnly,
        Grant::User => matches!(
            operation.actor,
            weaver_api::ActorPolicy::SessionSelf | weaver_api::ActorPolicy::User
        ),
        Grant::Automation { .. } => operation.actor == weaver_api::ActorPolicy::Internal,
        Grant::Session { capabilities, .. } => {
            matches!(
                operation.actor,
                weaver_api::ActorPolicy::SessionSelf | weaver_api::ActorPolicy::SessionOnly
            ) && capabilities.as_ref().is_none_or(|granted| {
                operation
                    .grants
                    .iter()
                    .all(|required| granted.iter().any(|value| value == required))
            })
        }
    }
}

/// Pull the token out of an `Authorization: Bearer <token>` header.
pub(super) fn bearer_token(headers: &HeaderMap) -> Option<String> {
    let raw = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let rest = raw
        .strip_prefix("Bearer ")
        .or_else(|| raw.strip_prefix("bearer "))?;
    let token = rest.trim();
    (!token.is_empty()).then(|| token.to_string())
}

/// Read one cookie value by name out of the `Cookie` request header.
pub(super) fn cookie_value(headers: &HeaderMap, name: &str) -> Option<String> {
    let raw = headers.get(header::COOKIE)?.to_str().ok()?;
    raw.split(';').find_map(|part| {
        let (k, v) = part.trim().split_once('=')?;
        (k == name).then(|| v.to_string())
    })
}

/// Resolve the caller to an authenticated [`Principal`], or `None`. Order: a
/// bearer token, a session cookie, then loopback trust.
async fn resolve_principal(
    st: &AppState,
    headers: &HeaderMap,
    peer: IpAddr,
    method: &Method,
    path: &str,
) -> Option<Principal> {
    // An explicit bearer credential is authoritative. Invalid, expired,
    // revoked, or malformed bearer input must not fall through to a valid
    // browser cookie or loopback trust, otherwise revoking a scoped token has
    // no effect on same-host requests.
    if headers.contains_key(header::AUTHORIZATION) {
        let token = bearer_token(headers)?;
        return auth::lookup_token(&st.db, &token).await.ok().flatten();
    }
    if let Some(cookie) = cookie_value(headers, auth::SESSION_COOKIE) {
        if let Ok(Some(p)) = auth::lookup_session(&st.db, &cookie).await {
            return Some(p);
        }
    }
    // The host runs reconciliation inside the Loom container. Caddy marks
    // forwarded requests, and session containers have a non-loopback peer.
    if is_local_deployment_request(headers, peer, method, path) {
        return Some(Principal {
            username: "deployment".to_string(),
            github_login: None,
            via: auth::AuthVia::Loopback,
            grant: Grant::Admin,
            automation_context: None,
        });
    }
    if peer.is_loopback()
        && !headers.contains_key(FORWARDED_HEADER)
        && config::get_bool(
            &st.db,
            "auth.trust_loopback",
            config::DEFAULT_TRUST_LOOPBACK,
        )
        .await
    {
        if let Ok(Some(p)) = auth::loopback_principal(&st.db).await {
            return Some(p);
        }
    }
    None
}

fn is_local_deployment_request(
    headers: &HeaderMap,
    peer: IpAddr,
    method: &Method,
    path: &str,
) -> bool {
    peer.is_loopback()
        && weaver_api::operation_for_request(method.as_str(), path).is_some_and(|operation| {
            operation.id == weaver_api::operations::deployment::reconcile::SPEC.id
        })
        && !headers.contains_key(FORWARDED_HEADER)
        && !headers.contains_key(header::AUTHORIZATION)
        && !headers.contains_key(header::COOKIE)
}

/// Middleware: reject any request that doesn't resolve to a [`Principal`],
/// otherwise stash it in the request extensions for the handler.
pub(super) async fn require_auth(
    State(st): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    mut req: Request,
    next: Next,
) -> Response {
    let headers = req.headers().clone();
    match resolve_principal(&st, &headers, peer.ip(), req.method(), req.uri().path()).await {
        Some(principal) => {
            if !grant_allows(&st, &principal, req.method(), req.uri().path()).await {
                let message =
                    weaver_api::operation_for_request(req.method().as_str(), req.uri().path())
                        .map(|operation| match operation.actor {
                            weaver_api::ActorPolicy::User | weaver_api::ActorPolicy::Admin
                                if matches!(&principal.grant, Grant::Session { .. }) =>
                            {
                                "this operation requires a human operator"
                            }
                            // Scope is checked from the decoded operation input
                            // by `operations::authorize`; this middleware has
                            // only checked actor and registered capabilities.
                            _ => "credential lacks this operation's registered capability",
                        })
                        .unwrap_or("credential grant forbids this route");
                return AppError::new(StatusCode::FORBIDDEN, message).into_response();
            }
            req.extensions_mut().insert(principal);
            next.run(req).await
        }
        // No credential. An operation declared `actor = Anonymous` is still
        // reachable.
        None => {
            let anonymous_target =
                weaver_api::operation_for_request(req.method().as_str(), req.uri().path())
                    .is_some_and(|operation| operation.actor == weaver_api::ActorPolicy::Anonymous);
            if !anonymous_target {
                return unauthorized("authentication required").into_response();
            }
            req.extensions_mut().insert(Principal::anonymous());
            next.run(req).await
        }
    }
}

// -- Cookie + redirect helpers ----------------------------------------------

/// Build a `Set-Cookie` value for the login session. `max_age` of 0 clears it.
fn session_cookie(value: &str, max_age: i64, secure: bool) -> String {
    let mut c = format!(
        "{}={value}; HttpOnly; SameSite=Lax; Path=/; Max-Age={max_age}",
        auth::SESSION_COOKIE
    );
    if secure {
        c.push_str("; Secure");
    }
    c
}

/// Build the `Set-Cookie` value for the short-lived OAuth state cookie.
/// A short-lived cookie that carries GitHub sign-in through its round trip.
fn sign_in_cookie(name: &str, value: &str, max_age: i64) -> String {
    format!("{name}={value}; HttpOnly; SameSite=Lax; Path=/; Max-Age={max_age}")
}

fn state_cookie(value: &str, max_age: i64) -> String {
    sign_in_cookie(OAUTH_STATE_COOKIE, value, max_age)
}

/// A 303 redirect to `location`, appending each given `Set-Cookie` header.
pub(super) fn redirect_with_cookies(location: &str, cookies: &[String]) -> Response {
    let mut resp = Response::builder()
        .status(StatusCode::SEE_OTHER)
        .header(header::LOCATION, location)
        .body(axum::body::Body::empty())
        .expect("static redirect response is well-formed");
    let h = resp.headers_mut();
    for c in cookies {
        if let Ok(v) = header::HeaderValue::from_str(c) {
            h.append(header::SET_COOKIE, v);
        }
    }
    resp
}

/// Redirect back to the SPA login screen with an error code it can render.
fn login_error_redirect(code: &str) -> Response {
    redirect_with_cookies(&format!("/login?error={code}"), &[])
}

async fn cookie_secure(st: &AppState) -> bool {
    config::get_bool(&st.db, "auth.cookie_secure", config::DEFAULT_COOKIE_SECURE).await
}

/// [`external_base`], falling back to our bound address when the request
/// carries no Host. Used for links we hand out (a webhook reply, a PR
/// back-link, `loom session url`, an artifact URL) where no origin is
/// available. A wildcard host is mapped to loopback (see [`dialable_host`])
/// so the link resolves.
pub(crate) async fn public_base(st: &AppState, headers: &HeaderMap) -> String {
    let base = external_base(st, headers)
        .await
        .unwrap_or_else(|| format!("http://{}", st.addr));
    dialable_host(&base)
}

/// Map a wildcard host (`0.0.0.0` / `[::]`, "every interface" — not a dialable
/// address) in a base URL to loopback, so a link we hand out actually resolves.
/// A configured `auth.base_url` or a real browser's Host never carries a
/// wildcard, so this only rewrites the degenerate case: a wildcard-bound server
/// with no public origin declared, asked for a link by a caller (the `weaver`
/// CLI) that dialed that same wildcard address.
fn dialable_host(base: &str) -> String {
    base.replace("://0.0.0.0", "://127.0.0.1")
        .replace("://[::]", "://127.0.0.1")
}

/// The externally-visible base URL, for the OAuth callback. Prefers the
/// `auth.base_url` setting; otherwise derives `{proto}://{host}` from the request
/// (honouring `X-Forwarded-Proto` from a TLS-terminating proxy).
pub(crate) async fn external_base(st: &AppState, headers: &HeaderMap) -> Option<String> {
    let configured = config::get(&st.db, "auth.base_url")
        .await
        .unwrap_or_default()
        .trim()
        .trim_end_matches('/')
        .to_string();
    if !configured.is_empty() {
        return Some(configured);
    }
    let host = headers.get(header::HOST)?.to_str().ok()?;
    let proto = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("http");
    Some(format!("{proto}://{host}"))
}

// -- Identity ----------------------------------------------------------------

async fn auth_methods(st: &AppState) -> AuthMethods {
    AuthMethods {
        password: true,
        github: auth::github_oauth(&st.db).await.is_some(),
    }
}

/// `POST /api/auth/login` — username/password. Sets the session cookie.
pub(super) async fn auth_login(
    State(st): State<AppState>,
    Json(body): Json<LoginReq>,
) -> ApiResult<Response> {
    let principal = auth::verify_login(&st.db, body.username.trim(), &body.password)
        .await?
        .ok_or_else(|| unauthorized("invalid username or password"))?;
    let cookie = auth::create_session(&st.db, &principal.username).await?;
    tracing::info!(username = %principal.username, method = "password", "signed in");
    let set = session_cookie(&cookie, SESSION_MAX_AGE, cookie_secure(&st).await);
    Ok((
        [(header::SET_COOKIE, set)],
        Json(json!({ "username": principal.username })),
    )
        .into_response())
}

/// `POST /api/auth/logout` — drop the session and clear the cookie.
pub(super) async fn auth_logout(
    State(st): State<AppState>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    if let Some(cookie) = cookie_value(&headers, auth::SESSION_COOKIE) {
        if let Ok(Some(principal)) = auth::lookup_session(&st.db, &cookie).await {
            tracing::info!(username = %principal.username, "signed out");
        }
        auth::delete_session(&st.db, &cookie).await.ok();
    }
    let clear = session_cookie("", 0, cookie_secure(&st).await);
    Ok(([(header::SET_COOKIE, clear)], Json(json!({ "ok": true }))).into_response())
}

// -- GitHub OAuth ------------------------------------------------------------

/// Build the `Set-Cookie` value carrying where to land after GitHub sign-in.
fn login_next_cookie(value: &str, max_age: i64) -> String {
    sign_in_cookie(LOGIN_NEXT_COOKIE, value, max_age)
}

/// Whether `next` is a path on this origin, safe to redirect to after
/// sign-in. Anything that a browser could read as another origin — `//host`,
/// a backslash form, a scheme — is refused, so sign-in is never an open
/// redirect.
pub(super) fn is_local_path(next: &str) -> bool {
    next.starts_with('/')
        && !next.starts_with("//")
        && !next.contains('\\')
        && !next.chars().any(char::is_control)
}

#[derive(Debug, Deserialize)]
pub(super) struct GithubLoginQuery {
    /// A same-origin path to return to after signing in, such as the OAuth
    /// consent page that sent the person here.
    next: Option<String>,
}

/// `GET /api/auth/github/login` — begin the OAuth dance.
pub(super) async fn github_login(
    State(st): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<GithubLoginQuery>,
) -> ApiResult<Response> {
    let cfg = auth::github_oauth(&st.db)
        .await
        .ok_or_else(|| AppError::bad_request("GitHub sign-in is not configured"))?;
    let base = external_base(&st, &headers).await.ok_or_else(|| {
        AppError::bad_request("cannot determine the callback URL (no Host header)")
    })?;
    let redirect_uri = format!("{base}{GITHUB_CALLBACK_PATH}");
    let state = auth::random_state();
    let url = auth::authorize_url(&cfg, &state, &redirect_uri);
    let mut cookies = vec![state_cookie(&state, 600)];
    if let Some(next) = query.next.filter(|next| is_local_path(next)) {
        let encoded =
            percent_encoding::utf8_percent_encode(&next, percent_encoding::NON_ALPHANUMERIC);
        cookies.push(login_next_cookie(&encoded.to_string(), 600));
    }
    Ok(redirect_with_cookies(&url, &cookies))
}

#[derive(Debug, Deserialize)]
pub(super) struct GithubCallbackQuery {
    code: Option<String>,
    state: Option<String>,
}

async fn close_sessions_for_expired_github_user(st: &AppState, github_user_id: i64) {
    match auth::expired_github_organization_username(&st.db, github_user_id).await {
        Ok(Some(username)) => {
            let state = st.clone();
            weaver_core::spawn_boxed(Box::pin(async move {
                crate::lifecycle::close_sessions_created_by(&state, &username).await;
            }));
        }
        Ok(None) => {}
        Err(error) => {
            tracing::warn!(%error, github_user_id, "could not schedule expired user's session closure");
        }
    }
}

/// `GET /api/auth/github/callback` — finish the dance: verify state, exchange the
/// code, check the GitHub login against the allowlist, open a session.
pub(super) async fn github_callback(
    State(st): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<GithubCallbackQuery>,
) -> ApiResult<Response> {
    let cfg = auth::github_oauth(&st.db)
        .await
        .ok_or_else(|| AppError::bad_request("GitHub sign-in is not configured"))?;
    // CSRF: the returned state must match the cookie we set at /login.
    let expected = cookie_value(&headers, OAUTH_STATE_COOKIE);
    if expected.is_none() || q.state.is_none() || expected != q.state {
        return Ok(login_error_redirect("state-mismatch"));
    }
    let Some(code) = q.code.filter(|c| !c.is_empty()) else {
        return Ok(login_error_redirect("missing-code"));
    };
    let base = external_base(&st, &headers)
        .await
        .ok_or_else(|| AppError::bad_request("cannot determine the callback URL"))?;
    let redirect_uri = format!("{base}{GITHUB_CALLBACK_PATH}");
    let token = auth::exchange_code(&cfg, &code, &redirect_uri).await?;
    let gh = auth::fetch_github_user(&token).await?;
    let user = match auth::approved_github_user(&st.db, &token, &gh).await {
        Ok(user) => user,
        Err(error) => {
            tracing::warn!(login = %gh.login, %error, "GitHub organization approval failed");
            close_sessions_for_expired_github_user(&st, gh.id).await;
            return Ok(login_error_redirect("organization-verification-failed"));
        }
    };
    let Some(user) = user else {
        // Authenticated with GitHub, but neither explicitly approved nor an
        // active member of a configured organization.
        close_sessions_for_expired_github_user(&st, gh.id).await;
        return Ok(login_error_redirect("not-approved"));
    };
    let cookie = auth::create_session(&st.db, &user.username).await?;
    tracing::info!(username = %user.username, method = "github", "signed in");
    let next = cookie_value(&headers, LOGIN_NEXT_COOKIE)
        .and_then(|value| {
            percent_encoding::percent_decode_str(&value)
                .decode_utf8()
                .ok()
                .map(|value| value.into_owned())
        })
        .filter(|next| is_local_path(next))
        .unwrap_or_else(|| "/".to_string());
    Ok(redirect_with_cookies(
        &next,
        &[
            session_cookie(&cookie, SESSION_MAX_AGE, cookie_secure(&st).await),
            state_cookie("", 0),
            login_next_cookie("", 0),
        ],
    ))
}

// -- API tokens --------------------------------------------------------------

fn token_view(info: auth::TokenInfo) -> TokenView {
    TokenView {
        id: info.id,
        name: info.name,
        prefix: info.prefix,
        created_at: info.created_at,
        last_used_at: info.last_used_at,
        expires_at: info.expires_at,
    }
}

// -- Account + users ---------------------------------------------------------

// -- Per-user GitHub token ---------------------------------------------------
// Loom stores the caller's fine-grained PAT and injects it only into ordinary
// interactive sessions they launch. It is the sole direct credential source;
// sessions without one use their profile-approved GitHub App credential.
// Self-service and write-only: no endpoint ever returns the token value.

fn user_view(u: auth::User) -> UserView {
    let has_password = u.has_password();
    UserView {
        username: u.username,
        github_login: u.github_login,
        github_user_id: u.github_user_id,
        has_password,
        role: user_role_view(u.role),
        authorization_kind: user_authorization_kind_view(u.authorization_kind),
        authorization_github_org_id: u.authorization_github_org_id,
        authorization_github_org_login: u.authorization_github_org_login,
        authorization_valid_until: u.authorization_valid_until,
        created_at: u.created_at,
    }
}

fn user_authorization_kind_view(kind: auth::UserAuthorizationKind) -> UserAuthorizationKind {
    match kind {
        auth::UserAuthorizationKind::Manual => UserAuthorizationKind::Manual,
        auth::UserAuthorizationKind::GithubOrganization => {
            UserAuthorizationKind::GithubOrganization
        }
    }
}

fn user_role_view(role: auth::UserRole) -> UserRole {
    match role {
        auth::UserRole::Admin => UserRole::Admin,
        auth::UserRole::User => UserRole::User,
    }
}

fn user_role_input(role: UserRole) -> auth::UserRole {
    match role {
        UserRole::Admin => auth::UserRole::Admin,
        UserRole::User => auth::UserRole::User,
    }
}

// -- GitHub App / sign-in config ---------------------------------------------
// One GitHub App backs loom: its OAuth client powers sign-in (`configured` /
// `client_id`), and the same App's id + private key power the `@loom` trigger
// (`app_configured` / `app_id` / `app_slug`).

async fn github_config_view(st: &AppState) -> ApiResult<GithubConfigView> {
    // Both the OAuth client id and the App identity are resolved env-or-settings
    // (via `auth`/`github_app`), so an env-configured deploy reports its live
    // values even when the settings table is empty.
    let app_id = crate::github_app::app_id(&st.db)
        .await
        .map(|id| id.to_string())
        .unwrap_or_default();
    Ok(GithubConfigView {
        configured: auth::github_oauth(&st.db).await.is_some(),
        client_id: auth::oauth_client_id(&st.db).await,
        callback_path: GITHUB_CALLBACK_PATH.to_string(),
        app_configured: crate::github_app::is_configured(&st.db).await,
        app_id,
        app_slug: crate::github_app::app_slug(&st.db)
            .await
            .unwrap_or_default(),
    })
}

// ===========================================================================
// Operation registry bindings
//
// `auth.login`, `auth.logout`, and `auth.federate` are declared in
// `weaver_api::operations::auth` but are deliberately NOT bound here — see the
// doc comment on each below. Every other operation in the bundle is bound.
// ===========================================================================

/// `auth.me` — who the caller is, and which sign-in methods to offer.
///
/// Declared `actor = Anonymous`, so an unauthenticated caller arrives with a
/// synthesized anonymous principal instead of a 401, and gets
/// `authenticated: false`. The login screen reads that flag to decide whether
/// to prompt for sign-in.
async fn me_op(context: OperationContext, _input: me::Input) -> ApiResult<MeView> {
    let methods = auth_methods(&context.state).await;
    let p = context.principal;
    if matches!(p.grant, Grant::Anonymous) {
        return Ok(MeView {
            authenticated: false,
            role: None,
            username: None,
            github_login: None,
            via: None,
            authorization_kind: None,
            methods,
        });
    }
    let authorization_kind = if p.is_human() {
        auth::get_user(&context.state.db, &p.username)
            .await?
            .map(|user| user_authorization_kind_view(user.authorization_kind))
    } else {
        None
    };
    Ok(MeView {
        authenticated: true,
        role: p.user_role().map(user_role_view),
        username: Some(p.username),
        github_login: p.github_login,
        via: Some(p.via.as_str().to_string()),
        authorization_kind,
        methods,
    })
}

/// `auth.automation_token` — mint a short-lived automation credential for
/// another subject. `actor = Admin` on the descriptor is the admin check;
/// nothing in the handler body checks it again.
async fn automation_token_op(
    context: OperationContext,
    input: automation_token::Input,
) -> ApiResult<AutomationTokenView> {
    crate::automation::mint(
        &context.state.db,
        &input.subject,
        input.profiles,
        input.ttl_secs,
        None,
    )
    .await
    .map_err(|error| AppError::bad_request(error.to_string()))
}

/// `auth.set_password` — set/change the caller's own password. There is no
/// `username` in the input at all: the operation can only ever touch
/// `context.principal`'s own account, an ownership guarantee enforced by
/// construction rather than a runtime check.
async fn set_password_op(
    context: OperationContext,
    input: set_password::Input,
) -> ApiResult<UserView> {
    if input.new_password.len() < 8 {
        return Err(AppError::bad_request(
            "password must be at least 8 characters",
        ));
    }
    auth::set_password(
        &context.state.db,
        &context.principal.username,
        Some(&input.new_password),
    )
    .await
    .map_err(|error| AppError::bad_request(error.to_string()))?;
    let user = auth::get_user(&context.state.db, &context.principal.username)
        .await?
        .ok_or_else(|| AppError::not_found("user"))?;
    Ok(user_view(user))
}

/// `auth.tokens.list` — the caller's own personal tokens (metadata only).
/// Scoped to `context.principal.username` by construction.
async fn list_tokens_op(
    context: OperationContext,
    _input: tokens::list::Input,
) -> ApiResult<Vec<TokenView>> {
    let tokens = auth::list_tokens(&context.state.db, &context.principal.username).await?;
    Ok(tokens.into_iter().map(token_view).collect())
}

/// `auth.tokens.create` — mint a personal token owned by the caller. The
/// plaintext is returned exactly once, here; nothing else ever hands it back.
async fn create_token_op(
    context: OperationContext,
    input: tokens::create::Input,
) -> ApiResult<CreatedTokenView> {
    let name = input.name.trim();
    if name.is_empty() {
        return Err(AppError::bad_request("a token name is required"));
    }
    if input
        .expires_in_days
        .is_some_and(|days| days > 0 && weaver_core::db::iso_in_days(days).is_none())
    {
        return Err(AppError::bad_request(
            "token expiry is outside the supported range",
        ));
    }
    let (token, info) = auth::create_token(
        &context.state.db,
        &context.principal.username,
        name,
        input.expires_in_days,
    )
    .await
    .map_err(|error| AppError::bad_request(error.to_string()))?;
    tracing::info!(username = %context.principal.username, id = %info.id, name = %info.name, "api token created");
    Ok(CreatedTokenView {
        token,
        info: token_view(info),
    })
}

/// `auth.tokens.revoke` — revoke one of the caller's own tokens.
/// `auth::revoke_token`'s query is `WHERE id = ? AND username = ?`: a caller
/// cannot name another user's token id and revoke it, because no row matches.
/// The ownership check lives in the query itself, not a separate `if`.
async fn revoke_token_op(
    context: OperationContext,
    input: tokens::revoke::Input,
) -> ApiResult<RevokeTokenResult> {
    if auth::revoke_token(&context.state.db, &context.principal.username, &input.id).await? {
        tracing::info!(username = %context.principal.username, id = %input.id, "api token revoked");
        Ok(RevokeTokenResult {
            revoked: true,
            id: input.id,
        })
    } else {
        Err(AppError::not_found("token"))
    }
}

/// `auth.federations.list` — the registered workload-identity mappings.
async fn list_federations_op(
    context: OperationContext,
    _input: federations::list::Input,
) -> ApiResult<Vec<FederationView>> {
    Ok(crate::automation::federation_list(&context.state.db).await?)
}

/// Best-effort name when the caller omits one, derived from the identity
/// fields below. `crate::automation::federation_add` upserts on `name` and
/// requires it to pass `crate::profile::validate_name` (starts with a letter;
/// then letters, digits, `-`, `_`; at most 64 bytes), so the chosen identity
/// field is slugified into that format before use.
fn derive_federation_name(input: &federations::create::Input) -> String {
    let seed = match input.provider.trim().to_ascii_lowercase().as_str() {
        "google" => input
            .service_account
            .as_deref()
            .or(input.subject.as_deref()),
        _ => input
            .repository_id
            .as_deref()
            .or(input.workflow_ref.as_deref()),
    }
    .unwrap_or(input.service_tag.as_str());
    let slug: String = seed
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect::<String>()
        .trim_matches('-')
        .to_string();
    let mut name = format!("{}-{slug}", input.provider.trim().to_ascii_lowercase());
    name.truncate(64);
    if !name.chars().next().is_some_and(|c| c.is_ascii_alphabetic()) {
        name = format!("f-{name}");
        name.truncate(64);
    }
    name
}

/// `auth.federations.create` — register or reconcile a workload-identity
/// mapping.
async fn create_federation_op(
    context: OperationContext,
    input: federations::create::Input,
) -> ApiResult<FederationView> {
    let name = match input.name.as_deref().map(str::trim) {
        Some(name) if !name.is_empty() => name.to_string(),
        _ => derive_federation_name(&input),
    };
    let req = FederationReq {
        name,
        provider: input.provider,
        issuer: input.issuer,
        audience: input.audience,
        subject: input.subject,
        service_account: input.service_account,
        service_tag: input.service_tag,
        repository_id: input.repository_id,
        workflow_ref: input.workflow_ref,
        event_name: input.event_name,
        ref_pattern: input.ref_pattern,
        profiles: input.profiles,
    };
    crate::automation::federation_add(&context.state.db, &req)
        .await
        .map_err(|error| AppError::bad_request(error.to_string()))
}

/// `auth.federations.remove` — remove a workload-identity mapping.
async fn remove_federation_op(
    context: OperationContext,
    input: federations::remove::Input,
) -> ApiResult<RemoveFederationResult> {
    if crate::automation::federation_remove(&context.state.db, &input.id).await? {
        Ok(RemoveFederationResult {
            removed: true,
            id: input.id,
        })
    } else {
        Err(AppError::not_found("federation mapping"))
    }
}

/// `auth.users.list` — the approved-operator allowlist.
async fn list_users_op(
    context: OperationContext,
    _input: users::list::Input,
) -> ApiResult<Vec<UserView>> {
    let users = auth::list_users(&context.state.db).await?;
    Ok(users.into_iter().map(user_view).collect())
}

/// `auth.users.create` — approve a new operator.
async fn add_user_op(
    context: OperationContext,
    input: users::create::Input,
) -> ApiResult<UserView> {
    let username = input.username.trim();
    if username.is_empty() {
        return Err(AppError::bad_request("a username is required"));
    }
    let github = input
        .github_login
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let password = input.password.as_deref().filter(|s| !s.is_empty());
    if github.is_some() != input.github_user_id.is_some() {
        return Err(AppError::bad_request(
            "set both the GitHub login and its numeric user id",
        ));
    }
    if github.is_none() && password.is_none() {
        return Err(AppError::bad_request(
            "set a GitHub login or a password so the user can sign in",
        ));
    }
    if let Some(p) = password {
        if p.len() < 8 {
            return Err(AppError::bad_request(
                "password must be at least 8 characters",
            ));
        }
    }
    auth::add_user(
        &context.state.db,
        username,
        github,
        input.github_user_id,
        password,
        user_role_input(input.role),
    )
    .await
    .map_err(|e| AppError::bad_request(format!("could not add user: {e}")))?;
    tracing::info!(username, "operator added");
    let user = auth::get_user(&context.state.db, username)
        .await?
        .ok_or_else(|| AppError::not_found("user"))?;
    Ok(user_view(user))
}

/// `auth.users.set_role` — change an operator's role. Admin-only via
/// `actor = Admin`; any admin may change any user's role, including their
/// own. The "don't demote the last administrator" business rule lives inside
/// `auth::set_user_role`.
async fn set_user_role_op(
    context: OperationContext,
    input: users::set_role::Input,
) -> ApiResult<UserView> {
    auth::set_user_role(
        &context.state.db,
        &input.username,
        user_role_input(input.role),
    )
    .await
    .map_err(|error| AppError::bad_request(error.to_string()))?;
    tracing::info!(username = %input.username, role = ?input.role, "user role updated");
    let user = auth::get_user(&context.state.db, &input.username)
        .await?
        .ok_or_else(|| AppError::not_found("user"))?;
    Ok(user_view(user))
}

/// `auth.users.approve_manually` — make an external organization grant a
/// durable local approval before any role or password changes are allowed.
async fn approve_user_manually_op(
    context: OperationContext,
    input: users::approve_manually::Input,
) -> ApiResult<UserView> {
    let user = auth::approve_user_manually(&context.state.db, &input.username)
        .await
        .map_err(|error| AppError::bad_request(error.to_string()))?;
    tracing::info!(username = %input.username, "user approved manually");
    Ok(user_view(user))
}

async fn set_github_identity_op(
    context: OperationContext,
    input: users::set_github_identity::Input,
) -> ApiResult<UserView> {
    auth::set_manual_github_identity(
        &context.state.db,
        &input.username,
        &input.github_login,
        input.github_user_id,
    )
    .await
    .map_err(|error| AppError::bad_request(error.to_string()))?;
    let user = auth::get_user(&context.state.db, &input.username)
        .await?
        .ok_or_else(|| AppError::not_found("user"))?;
    Ok(user_view(user))
}

/// `auth.users.remove` — remove an approved operator. The "you cannot remove
/// yourself" check guards business state — self-removal could strand the
/// last admin — which `authorize()` has no way to express, so the handler
/// checks it directly.
async fn remove_user_op(
    context: OperationContext,
    input: users::remove::Input,
) -> ApiResult<RemoveUserResult> {
    if input.username == context.principal.username {
        return Err(AppError::bad_request("you cannot remove yourself"));
    }
    match auth::remove_user(&context.state.db, &input.username).await {
        Ok(true) => {
            crate::lifecycle::close_sessions_created_by(&context.state, &input.username).await;
            tracing::info!(username = %input.username, "operator removed");
            Ok(RemoveUserResult {
                removed: true,
                username: input.username,
            })
        }
        Ok(false) => Err(AppError::not_found("user")),
        Err(e) => Err(AppError::bad_request(e.to_string())),
    }
}

async fn token_status_view(context: &OperationContext) -> ApiResult<GithubTokenStatusView> {
    let db = &context.state.db;
    let status = user_token::status(db, &context.principal.username).await?;
    Ok(GithubTokenStatusView {
        set: status.set,
        updated_at: status.updated_at,
        last8: status.last8,
        signed_in: status.signed_in,
        sign_in_available: !auth::oauth_client_id(db).await.is_empty(),
    })
}

/// `auth.github_token.get` — whether the caller has a GitHub credential
/// on file. Scoped to `context.principal.username`; the full value is
/// never returned by this or any other operation, only its last 8 characters.
async fn get_github_token_op(
    context: OperationContext,
    _input: github_token::get::Input,
) -> ApiResult<GithubTokenStatusView> {
    token_status_view(&context).await
}

/// `auth.github_token.set` — set the caller's own personal GitHub token.
async fn set_github_token_op(
    context: OperationContext,
    input: github_token::set::Input,
) -> ApiResult<GithubTokenStatusView> {
    let token = input.token.trim();
    if token.is_empty() {
        return Err(AppError::bad_request("a token is required"));
    }
    user_token::set(&context.state.db, &context.principal.username, token).await?;
    token_status_view(&context).await
}

/// `auth.github_token.remove` — clear the caller's own GitHub credential.
async fn remove_github_token_op(
    context: OperationContext,
    _input: github_token::remove::Input,
) -> ApiResult<GithubTokenStatusView> {
    user_token::remove(&context.state.db, &context.principal.username).await?;
    token_status_view(&context).await
}

/// `auth.github_token.sign_in` — start a GitHub sign-in for the caller.
async fn github_sign_in_op(
    context: OperationContext,
    _input: github_token::sign_in::Input,
) -> ApiResult<GithubSignInView> {
    let code = crate::github_sign_in::start(&context.state.db, &context.principal.username)
        .await
        .map_err(|error| AppError::bad_request(error.to_string()))?;
    Ok(GithubSignInView {
        user_code: code.user_code,
        verification_uri: code.verification_uri,
        expires_in: code.expires_in,
    })
}

/// `auth.github_config.get` — the GitHub sign-in / App setup (secret
/// withheld).
async fn get_github_config_op(
    context: OperationContext,
    _input: github_config::get::Input,
) -> ApiResult<GithubConfigView> {
    github_config_view(&context.state).await
}

/// `auth.github_config.set` — set the GitHub sign-in OAuth client id (and,
/// optionally, its secret).
async fn set_github_config_op(
    context: OperationContext,
    input: github_config::set::Input,
) -> ApiResult<GithubConfigView> {
    let mut changes: Vec<config::Change> = vec![(
        auth::GH_CLIENT_ID_KEY.to_string(),
        Some(input.client_id.trim().to_string()),
    )];
    let secret_provided = input.client_secret.is_some();
    if let Some(secret) = input.client_secret {
        let secret = secret.trim().to_string();
        changes.push((
            auth::GH_CLIENT_SECRET_KEY.to_string(),
            (!secret.is_empty()).then_some(secret),
        ));
    }
    config::apply(&context.state.db, &changes).await?;
    tracing::info!(secret_provided, "github oauth config updated");
    github_config_view(&context.state).await
}

/// The `auth` bundle's operation bindings; see the module comment above for
/// the `auth.login`/`auth.logout`/`auth.federate` exclusions.
pub(super) fn bound_operations() -> Vec<Bound> {
    vec![
        register::<me::Op, _, _>(me_op),
        register::<automation_token::Op, _, _>(automation_token_op),
        register::<set_password::Op, _, _>(set_password_op),
        register::<tokens::list::Op, _, _>(list_tokens_op),
        register::<tokens::create::Op, _, _>(create_token_op),
        register::<tokens::revoke::Op, _, _>(revoke_token_op),
        register::<federations::list::Op, _, _>(list_federations_op),
        register::<federations::create::Op, _, _>(create_federation_op),
        register::<federations::remove::Op, _, _>(remove_federation_op),
        register::<users::list::Op, _, _>(list_users_op),
        register::<users::create::Op, _, _>(add_user_op),
        register::<users::approve_manually::Op, _, _>(approve_user_manually_op),
        register::<users::set_github_identity::Op, _, _>(set_github_identity_op),
        register::<users::set_role::Op, _, _>(set_user_role_op),
        register::<users::remove::Op, _, _>(remove_user_op),
        register::<github_token::get::Op, _, _>(get_github_token_op),
        register::<github_token::set::Op, _, _>(set_github_token_op),
        register::<github_token::remove::Op, _, _>(remove_github_token_op),
        register::<github_token::sign_in::Op, _, _>(github_sign_in_op),
        register::<github_config::get::Op, _, _>(get_github_config_op),
        register::<github_config::set::Op, _, _>(set_github_config_op),
    ]
}

#[cfg(test)]
mod tests {
    use super::{
        dialable_host, is_local_deployment_request, is_local_path, operation_grant_allows,
        FORWARDED_HEADER,
    };
    use crate::auth::{AuthVia, Grant, Principal};
    use axum::http::{HeaderMap, Method};

    #[test]
    fn local_deployment_requires_loopback_without_proxy_or_credentials() {
        let mut headers = HeaderMap::new();
        let local = "127.0.0.1".parse().unwrap();
        assert!(is_local_deployment_request(
            &headers,
            local,
            &Method::POST,
            "/api/deployment/reconcile"
        ));
        assert!(!is_local_deployment_request(
            &headers,
            "172.18.0.5".parse().unwrap(),
            &Method::POST,
            "/api/deployment/reconcile"
        ));
        headers.insert(FORWARDED_HEADER, "1".parse().unwrap());
        assert!(!is_local_deployment_request(
            &headers,
            local,
            &Method::POST,
            "/api/deployment/reconcile"
        ));
        headers.clear();
        headers.insert("authorization", "Bearer invalid".parse().unwrap());
        assert!(!is_local_deployment_request(
            &headers,
            local,
            &Method::POST,
            "/api/deployment/reconcile"
        ));
        headers.clear();
        assert!(!is_local_deployment_request(
            &headers,
            local,
            &Method::POST,
            "/api/sessions/list"
        ));
    }

    #[test]
    fn sign_in_returns_only_to_paths_on_this_origin() {
        assert!(is_local_path("/oauth/authorize?client_id=x&state=y"));
        assert!(is_local_path("/"));
        for next in [
            "//evil.example/",
            "/\\evil.example",
            "https://evil.example/",
            "evil",
            "/ok\nSet-Cookie: x",
        ] {
            assert!(!is_local_path(next), "{next}");
        }
    }

    #[test]
    fn wildcard_hosts_map_to_loopback() {
        assert_eq!(
            dialable_host("http://0.0.0.0:7878"),
            "http://127.0.0.1:7878"
        );
        assert_eq!(dialable_host("http://[::]:7878"), "http://127.0.0.1:7878");
    }

    #[test]
    fn real_origins_pass_through_untouched() {
        assert_eq!(
            dialable_host("https://loom.example.com"),
            "https://loom.example.com"
        );
        assert_eq!(
            dialable_host("http://127.0.0.1:7878"),
            "http://127.0.0.1:7878"
        );
        // `0.0.0.0` only elsewhere in the string (not as the host) is left alone.
        assert_eq!(
            dialable_host("https://host/p/0.0.0.0"),
            "https://host/p/0.0.0.0"
        );
    }

    #[test]
    fn registered_capabilities_are_enforced_before_adapter_routing() {
        let principal = Principal {
            username: "agent".to_string(),
            github_login: None,
            via: AuthVia::Token,
            grant: Grant::Session {
                session_id: "s".to_string(),
                branch_id: "b".to_string(),
                capabilities: Some(vec!["loom/artifacts/read@v1".to_string()]),
            },
            automation_context: None,
        };
        assert!(operation_grant_allows(
            &principal,
            weaver_api::operation("artifacts.get").unwrap()
        ));
        assert!(!operation_grant_allows(
            &principal,
            weaver_api::operation("artifacts.write").unwrap()
        ));
        assert!(!operation_grant_allows(
            &principal,
            weaver_api::operation("permissions.requests.approve").unwrap()
        ));
    }
}
