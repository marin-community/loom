//! Ordinary session provisioning with one-way dependencies on runtime and
//! domain owners, never Axum or the REST adapter.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::OnceLock;

use regex::Regex;
use serde_json::json;
use weaver_api::{LaunchOverrides, LaunchSelection, ResolvedLaunchView};
use weaver_core::branch as branch_mod;
use weaver_core::branch::{Branch, TitleProvenance};
use weaver_core::tags;
use weaver_core::BoxFut;

use crate::auth::{Grant, Principal};
use crate::runtime::{configure_session_github_auth, layer_launch_environment, set_env};
use crate::scratch::{
    prepare_initial_scratch, scratch_note, write_prepared_initial_scratch, AGENT_SCRATCH_DIR,
};
use crate::session::{self as session_mod, NewSession, Session};
use crate::{agent, backend, db, events, git, github, repo, AppState};
use weaver_api::operations::sessions;

#[derive(Debug)]
pub enum ProvisionError {
    Invalid(String, Option<Box<ResolvedLaunchView>>),
    Forbidden(String),
    NotFound(String),
    Conflict(String, Option<Box<ResolvedLaunchView>>),
    /// Provisioning stopped because the row it was building was deliberately
    /// moved on (suspended, removed) — not a failure, so it marks nothing.
    Abandoned(String),
    CredentialRequired(String),
    ExternalFailure(String, Option<String>),
    Internal(anyhow::Error),
}

impl ProvisionError {
    fn invalid(message: impl Into<String>) -> Self {
        Self::Invalid(message.into(), None)
    }

    fn conflict(message: impl Into<String>) -> Self {
        Self::Conflict(message.into(), None)
    }

    fn not_found(what: &str) -> Self {
        Self::NotFound(format!("{what} not found"))
    }

    fn external_failure(message: impl Into<String>) -> Self {
        Self::ExternalFailure(message.into(), None)
    }

    fn internal(message: impl Into<String>) -> Self {
        Self::Internal(anyhow::anyhow!(message.into()))
    }

    fn with_preview(self, preview: ResolvedLaunchView) -> Self {
        match self {
            Self::Invalid(message, _) => Self::Invalid(message, Some(Box::new(preview))),
            Self::Conflict(message, _) => Self::Conflict(message, Some(Box::new(preview))),
            error => error,
        }
    }

    fn with_session_id(self, session_id: impl Into<String>) -> Self {
        match self {
            Self::ExternalFailure(message, _) => {
                Self::ExternalFailure(message, Some(session_id.into()))
            }
            error => error,
        }
    }

    /// The recoverable session a failure left behind, when there is one.
    fn session_id(&self) -> Option<&str> {
        match self {
            Self::ExternalFailure(_, Some(session_id)) => Some(session_id),
            _ => None,
        }
    }
}

impl std::fmt::Display for ProvisionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(message, _)
            | Self::Forbidden(message)
            | Self::NotFound(message)
            | Self::Conflict(message, _)
            | Self::Abandoned(message)
            | Self::CredentialRequired(message)
            | Self::ExternalFailure(message, _) => f.write_str(message),
            Self::Internal(error) => std::fmt::Display::fmt(error, f),
        }
    }
}

impl std::error::Error for ProvisionError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Internal(error) => Some(error.as_ref()),
            _ => None,
        }
    }
}

impl From<anyhow::Error> for ProvisionError {
    fn from(error: anyhow::Error) -> Self {
        Self::Internal(error)
    }
}

impl From<std::io::Error> for ProvisionError {
    fn from(error: std::io::Error) -> Self {
        Self::Internal(error.into())
    }
}

impl From<crate::scratch::ScratchError> for ProvisionError {
    fn from(error: crate::scratch::ScratchError) -> Self {
        match error {
            crate::scratch::ScratchError::Invalid(message) => Self::Invalid(message, None),
            crate::scratch::ScratchError::NotFound(message) => Self::NotFound(message),
            crate::scratch::ScratchError::Internal(error) => Self::Internal(error),
        }
    }
}

type Result<T> = std::result::Result<T, ProvisionError>;

#[derive(Debug)]
pub struct Provisioned {
    pub session: Session,
    pub branch: Branch,
}

#[derive(Debug, Clone)]
enum ActorKind {
    Admin {
        username: String,
        delegated: bool,
    },
    Producer {
        origin: &'static str,
        subject: String,
    },
    Automation {
        origin: String,
        subject: String,
        profiles: Vec<String>,
        run_id: Option<String>,
        session_id: Option<String>,
    },
    Session {
        username: String,
        session_id: String,
        branch_id: String,
    },
}

#[derive(Debug, Clone)]
pub struct Actor(ActorKind);

impl Actor {
    /// The actor a credential launches as, or `None` if it cannot launch at all.
    ///
    /// `None` is currently only an anonymous caller. `authorize()` refuses
    /// anonymous grants on every operation without `actor = Anonymous`, so
    /// this is unreachable in practice. It returns an `Option` so provisioning
    /// fails closed if that invariant ever breaks.
    pub fn from_principal(principal: &Principal, delegated: bool) -> Option<Self> {
        Some(match &principal.grant {
            Grant::Anonymous => return None,
            Grant::Admin | Grant::User => Self(ActorKind::Admin {
                username: principal.username.clone(),
                delegated,
            }),
            Grant::Automation { subject, profiles } => Self(ActorKind::Automation {
                origin: "automation".to_string(),
                subject: subject.clone(),
                profiles: profiles.clone(),
                run_id: None,
                session_id: None,
            }),
            Grant::Session {
                session_id,
                branch_id,
                ..
            } => Self(ActorKind::Session {
                username: principal.username.clone(),
                session_id: session_id.clone(),
                branch_id: branch_id.clone(),
            }),
        })
    }

    pub fn producer(origin: &'static str, subject: impl Into<String>) -> Self {
        debug_assert!(matches!(
            origin,
            "github" | "slack" | "watch" | "monitor" | "startup"
        ));
        Self(ActorKind::Producer {
            origin,
            subject: subject.into(),
        })
    }

    pub fn automation(
        origin: impl Into<String>,
        subject: impl Into<String>,
        profiles: Vec<String>,
        run_id: impl Into<String>,
        session_id: impl Into<String>,
    ) -> Self {
        Self(ActorKind::Automation {
            origin: origin.into(),
            subject: subject.into(),
            profiles,
            run_id: Some(run_id.into()),
            session_id: Some(session_id.into()),
        })
    }

    fn origin(&self) -> &str {
        match &self.0 {
            ActorKind::Admin {
                delegated: true, ..
            }
            | ActorKind::Session { .. } => "agent",
            ActorKind::Admin { .. } => "user",
            ActorKind::Producer { origin, .. } => origin,
            ActorKind::Automation { origin, .. } => origin,
        }
    }

    fn display_creator(&self) -> Option<String> {
        match &self.0 {
            ActorKind::Admin { username, .. } | ActorKind::Session { username, .. } => {
                Some(username.clone())
            }
            // Slack is a system subject, not a Loom user to authorize or subscribe.
            ActorKind::Producer {
                origin: "slack", ..
            } => None,
            ActorKind::Producer { subject, .. } | ActorKind::Automation { subject, .. } => {
                Some(subject.clone())
            }
        }
    }

    pub fn bound_parent_branch(&self) -> Option<&str> {
        match &self.0 {
            ActorKind::Session { branch_id, .. } => Some(branch_id),
            _ => None,
        }
    }

    fn bound_parent_session(&self) -> Option<&str> {
        match &self.0 {
            ActorKind::Session { session_id, .. } => Some(session_id),
            _ => None,
        }
    }

    fn creator_identity(&self) -> (&'static str, String) {
        match &self.0 {
            ActorKind::Admin { username, .. } => ("user", username.clone()),
            ActorKind::Producer { subject, .. } => ("system", subject.clone()),
            ActorKind::Automation { subject, .. } => ("automation", subject.clone()),
            ActorKind::Session { session_id, .. } => ("session", session_id.clone()),
        }
    }

    fn allowed_profiles(&self) -> Option<&[String]> {
        match &self.0 {
            ActorKind::Automation { profiles, .. } => Some(profiles),
            _ => None,
        }
    }

    fn automation_run_id(&self) -> Option<&str> {
        match &self.0 {
            ActorKind::Automation { run_id, .. } => run_id.as_deref(),
            _ => None,
        }
    }

    fn reserved_session_id(&self) -> Option<&str> {
        match &self.0 {
            ActorKind::Automation { session_id, .. } => session_id.as_deref(),
            _ => None,
        }
    }
}

async fn fetch_launch_issue(
    st: &AppState,
    repo_root: &std::path::Path,
    managed_repo: Option<&crate::repo::RepoSlug>,
    number: i64,
) -> anyhow::Result<github::Issue> {
    let slug = match managed_repo {
        Some(repo) => repo.clone(),
        None => crate::repo::github_slug_for_root(&st.db, repo_root)
            .await?
            .and_then(|slug| crate::repo::parse_slug(&slug).ok())
            .ok_or_else(|| anyhow::anyhow!("repository has no registered GitHub identity"))?,
    };
    let app = st
        .trigger
        .app()
        .ok_or_else(|| anyhow::anyhow!("GitHub App is unavailable"))?;
    app.issue(&slug.owner, &slug.name, number).await
}

fn legacy_launch_selection(req: &sessions::launch::Input) -> LaunchSelection {
    let nonempty = |value: &Option<String>| {
        value
            .as_ref()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
    };
    let selected = |value: &Option<String>| value.as_ref().map(|value| value.trim().to_string());
    LaunchSelection {
        profile: nonempty(&req.profile)
            .unwrap_or_else(|| crate::profile::DEFAULT_PROFILE.to_string()),
        overrides: LaunchOverrides {
            agent: nonempty(&req.agent),
            // Empty is an explicit "agent default" selector for these fields,
            // distinct from omission (which inherits the profile).
            model: selected(&req.model),
            effort: selected(&req.effort),
            fast: None,
            protocol: selected(&req.protocol),
            mode: nonempty(&req.mode),
            class: nonempty(&req.class),
        },
    }
}

fn create_selection(req: &sessions::launch::Input) -> Result<LaunchSelection> {
    let Some(selection) = &req.selection else {
        return Ok(legacy_launch_selection(req));
    };
    let flattened = [
        &req.profile,
        &req.agent,
        &req.model,
        &req.effort,
        &req.protocol,
        &req.mode,
        &req.class,
    ]
    .into_iter()
    .any(Option::is_some);
    if flattened {
        return Err(ProvisionError::invalid(
            "canonical `selection` cannot be combined with flattened launch selectors",
        ));
    }
    if req.expected_profile_revision.is_none() || req.expected_resolver_revision.is_none() {
        return Err(ProvisionError::invalid(
            "canonical `selection` requires expected_profile_revision and expected_resolver_revision from a resolve preview",
        ));
    }
    Ok(selection.clone())
}

/// Boxed so this future's state machine is codegen'd here in `loom-launch`.
/// An `async fn` body is emitted where it is awaited, and since every caller
/// is itself `async fn`, the whole chain would otherwise bubble into the root
/// `loom` crate — inflating LLVM IR on every rebuild.
pub fn create(
    st: AppState,
    req: sessions::launch::Input,
    actor: Actor,
) -> BoxFut<'static, Result<Provisioned>> {
    Box::pin(create_inner(st, req, actor))
}

/// The DB-fast half of a launch: scratch validation, canonical resolution,
/// admission (capacity, drift, credentials), the stamped launch identity, and
/// the launch-gate permits the caller must hold for the rest of the flow.
/// Nothing here touches the managed clone, the worktree, or the agent, so the
/// synchronous and deferred paths both continue from this point.
struct ValidatedLaunch {
    prepared_scratch: crate::scratch::PreparedScratch,
    resolved: crate::launch::ResolvedLaunch,
    launch_snapshot: String,
    /// The agent's layered launch environment (profile + repo values; commit
    /// attribution and session tokens are added once the session id is known).
    extra_env: Vec<(String, String)>,
    /// Canonicalized repository identity. For a managed repo this is the
    /// registered clone path — the clone itself is acquired later.
    repo_key: PathBuf,
    /// `req.repo` when the launch targets a managed repo, so the continuation
    /// can acquire the clone; `None` for a plain `cwd` launch.
    managed_repo_input: Option<String>,
    managed_slug: Option<crate::repo::RepoSlug>,
    /// Whether this launch's GitHub credential should be a GitHub App
    /// installation token (see `runtime::scopes_an_app_token`).
    github_app_scoped: bool,
    stamped_github_repositories: String,
    stamped_allowed_tools: String,
    stamped_mcp_access: String,
    actor: Actor,
}

/// The launch-gate permits `validate_launch` acquired; the caller decides how
/// long each is held. The profile permit covers admission through session
/// insertion, and the repo permit serializes clone/fetch, worktree setup, and
/// agent startup for one checkout. The resolver permit covers only the
/// request-half resolution: `validate_launch` releases it before queueing on
/// the repo gate — a request holding it there would deadlock the provisioning
/// tasks, which re-acquire it in short registry-reading windows (see
/// `resolver_window`) while holding the repo permit.
struct LaunchPermits {
    _profile: crate::launch_gate::RepoLaunchPermit,
    repo: crate::launch_gate::RepoLaunchPermit,
}

async fn validate_launch(
    st: &AppState,
    req: &sessions::launch::Input,
    actor: &Actor,
) -> Result<(ValidatedLaunch, LaunchPermits)> {
    let created_by = actor.display_creator();
    let origin = actor.origin();
    tracing::info!(
        repo = ?req.repo,
        agent = ?req.agent,
        created_by = ?created_by,
        origin,
        "starting session creation"
    );
    // Attachment input is untrusted launch input; validate the batch before
    // touching a repository, worktree, branch, work-item claim, or session row.
    let prepared_scratch = prepare_initial_scratch(&req.scratch)?;
    let selection = create_selection(req)?;
    let selected_profile_name = match selection.profile.trim() {
        "" => crate::profile::DEFAULT_PROFILE,
        name => name,
    }
    .to_string();
    // Acquire both the capacity gate and the template-lifetime gate. Profile
    // edits, retirement, recreation, clone, and environment mutation use the
    // same permit; holding it through session insertion prevents race windows.
    let profile_permit = st.launch_gate.acquire_profile(&selected_profile_name).await;
    // Custom-agent and custom-MCP mutations share this boundary. The exact
    // registry generation accepted below is held through the resolution and
    // revision stamping only; everything past the drop below re-verifies the
    // accepted revision inside its own short windows (`resolver_window`).
    let resolver_permit = st.launch_gate.acquire_resolver().await;
    let options = crate::launch::ResolveOptions {
        default_class: matches!(origin, "watch" | "actions" | "ops")
            .then(|| "automation".to_string()),
        ..Default::default()
    };
    let resolved = match crate::launch::resolve(&st.db, &selection, &options).await {
        Ok(resolved) => resolved,
        Err(error) if req.expected_resolver_revision.is_some() => {
            return Err(ProvisionError::conflict(format!(
                "launch settings can no longer be resolved after preview: {}",
                error
            )));
        }
        Err(error) => return Err(ProvisionError::invalid(error.to_string())),
    };
    let stale_profile = req
        .expected_profile_revision
        .is_some_and(|expected| expected != resolved.view.profile_revision);
    let stale_resolver = req
        .expected_resolver_revision
        .as_deref()
        .is_some_and(|expected| expected != resolved.view.resolver_revision);
    if stale_profile || stale_resolver {
        return Err(ProvisionError::conflict(
            "launch settings changed since preview; review the fresh resolution",
        )
        .with_preview(resolved.view));
    }
    if !resolved.view.valid {
        let message = resolved
            .view
            .errors
            .first()
            .cloned()
            .unwrap_or_else(|| "launch settings are not valid".to_string());
        let error = if resolved.view.capacity.allowed {
            ProvisionError::invalid(message)
        } else {
            ProvisionError::conflict(message)
        };
        return Err(error.with_preview(resolved.view));
    }
    // Resolve write-only values once, then confirm the template revision still
    // matches. Environment mutations advance that revision transactionally, so
    // provisioning below uses this concrete snapshot instead of silently
    // reading a value changed after preview.
    let profile_environment = crate::profile::env_pairs(&st.db, &resolved.profile.name)
        .await
        .map_err(|error| ProvisionError::invalid(error.to_string()))?;
    let current_profile = crate::profile::get(&st.db, &resolved.profile.name)
        .await?
        .ok_or_else(|| ProvisionError::invalid("selected profile was removed after preview"))?;
    if current_profile.revision != resolved.view.profile_revision
        || current_profile.lifetime != resolved.view.profile_lifetime
    {
        let fresh = crate::launch::resolve(&st.db, &selection, &options)
            .await
            .map_err(|error| ProvisionError::invalid(error.to_string()))?;
        return Err(ProvisionError::conflict(
            "launch profile changed while resolving its environment; review the fresh resolution",
        )
        .with_preview(fresh.view));
    }
    let profile_name = resolved.profile.name.clone();
    let launch_profile = &resolved.profile;
    let agent = resolved.view.agent.clone();
    let model = resolved.view.model.clone();
    let effort = resolved.view.effort.clone();
    let protocol = resolved.view.protocol.clone();
    let class = resolved.view.class.clone();
    let launch_snapshot =
        crate::launch::serialize_snapshot(&resolved.view, resolved.custom_agent.as_ref())
            .map_err(|error| ProvisionError::invalid(error.to_string()))?;
    if let Some(allowed) = actor.allowed_profiles() {
        if !allowed.iter().any(|name| name == &profile_name) {
            return Err(ProvisionError::Forbidden(format!(
                "automation grant does not allow profile '{profile_name}'"
            )));
        }
        if !launch_profile.is_automation_safe() {
            return Err(ProvisionError::invalid(format!(
                "automation profile '{profile_name}' must be automation-class, strict, and env-cleared"
            )));
        }
    }
    let managed_repo = req.repo.as_deref().map(str::trim).filter(|s| !s.is_empty());
    // Resolve the stable repository identity without mutating it, then hold its
    // launch permit through clone/fetch, worktree setup, and agent startup. A
    // different repository gets a different permit and remains independent.
    let repo_key = match managed_repo {
        Some(input) => repo::registered_path(&st.db, input)
            .await
            .map_err(|e| match e {
                repo::ResolveError::BadRequest(m) => ProvisionError::invalid(m),
                repo::ResolveError::Clone(m) => ProvisionError::external_failure(m),
            })?,
        None => {
            let cwd = PathBuf::from(&req.cwd);
            git::repo_root(&cwd)
                .await
                .map_err(|e| ProvisionError::invalid(e.to_string()))?
        }
    };
    let repo_key = repo_key.canonicalize().unwrap_or(repo_key);
    // The registry reads are done; release the resolver before queueing on
    // the repo gate. A request that sat on the resolver gate while waiting
    // for another provisioning's repo permit would deadlock it: that task
    // holds the repo permit and needs the resolver gate for its own
    // registry-reading windows.
    drop(resolver_permit);
    tracing::debug!(repo = %repo_key.display(), "waiting for repository launch gate");
    let repo_permit = st.launch_gate.acquire(&repo_key).await;
    tracing::debug!(repo = %repo_key.display(), "acquired repository launch gate");

    // Recheck capacity while holding the profile-wide admission gate. The
    // permit remains live through session insertion, so launches against
    // different repositories cannot over-admit the same profile. The
    // refusal preview below is deliberately ungated by the resolver permit —
    // it is advisory, and the client re-resolves on the 409 anyway.
    if launch_profile.max_concurrent > 0
        && crate::profile::active_count(&st.db, &profile_name).await?
            >= launch_profile.max_concurrent
    {
        let fresh = crate::launch::resolve(&st.db, &selection, &options)
            .await
            .map_err(|error| ProvisionError::invalid(error.to_string()))?;
        return Err(ProvisionError::conflict(format!(
            "profile '{profile_name}' has reached its max_concurrent limit ({})",
            launch_profile.max_concurrent
        ))
        .with_preview(fresh.view));
    }

    // The managed clone is *not* acquired here: the caller does it (the
    // synchronous path inline, the deferred path in its background task), so a
    // slow clone/fetch never blocks the admission half. The traversal /
    // allowlist boundary lives in `repo`; everything below keys on `repo_key`,
    // which is exactly where the clone lands.

    // A GitHub App token is repository-scoped. A managed slug gives both the
    // preflight and issue seeding an exact installation target; local paths
    // resolve their registered identity or origin without contacting GitHub.
    let managed_slug = req
        .repo
        .as_deref()
        .and_then(|repo| crate::repo::parse_slug(repo).ok());
    let current_github_repo = match managed_slug.as_ref() {
        Some(repo) => Some(repo.slug()),
        None => repo::github_slug_for_root(&st.db, &repo_key).await?,
    };
    let configured_github_repositories = launch_profile
        .github_repositories()
        .map_err(|error| ProvisionError::invalid(error.to_string()))?;
    let session_github_repositories = crate::runtime::session_github_repositories(
        &class,
        &configured_github_repositories,
        current_github_repo.as_deref(),
    );
    let stamped_github_repositories = serde_json::to_string(&session_github_repositories)
        .map_err(|error| ProvisionError::invalid(error.to_string()))?;
    let runtime = agent.clone();
    tracing::debug!(agent = %agent, runtime = %runtime, "resolved agent runtime");
    // Resolve the profile and repository tool environment before provisioning
    // so launch can stop cleanly when the selected profile has no App access.
    let mut extra_env = layer_launch_environment(
        &st.db,
        &repo_key,
        &profile_name,
        profile_environment,
        launch_profile.strict,
        launch_profile.restricted,
    )
    .await;
    if launch_profile.env_clear {
        let allowlist = launch_profile
            .ambient_names()
            .map_err(|e| ProvisionError::invalid(e.to_string()))?;
        extra_env = crate::profile::cleared_environment(extra_env, &allowlist);
    }
    tracing::debug!(model = %model, effort = %effort, protocol = %protocol, "resolved and validated model/effort/protocol");
    let github_app_scoped = crate::runtime::scopes_an_app_token(&session_github_repositories)
        || (launch_profile.restricted && managed_slug.is_some());
    let github_app = if github_app_scoped {
        st.trigger.app()
    } else {
        None
    };
    if current_github_repo.is_some()
        && !crate::runtime::github_credential_available(
            &st.db,
            created_by.as_deref(),
            github_app,
            crate::runtime::user_github_token_allowed(&class, launch_profile.restricted),
        )
        .await?
    {
        return Err(ProvisionError::CredentialRequired(
            crate::runtime::MISSING_GITHUB_TOKEN_MESSAGE.to_string(),
        ));
    }
    tracing::debug!(runtime = %runtime, "github app availability check passed");

    let stamped_allowed_tools = serde_json::to_string(&resolved.runtime_permissions)
        .map_err(|error| ProvisionError::invalid(error.to_string()))?;
    let stamped_mcp_access = serde_json::to_string(&resolved.mcp_policy)
        .map_err(|error| ProvisionError::invalid(error.to_string()))?;

    Ok((
        ValidatedLaunch {
            prepared_scratch,
            resolved,
            launch_snapshot,
            extra_env,
            repo_key,
            managed_repo_input: managed_repo.map(str::to_string),
            managed_slug,
            github_app_scoped,
            stamped_github_repositories,
            stamped_allowed_tools,
            stamped_mcp_access,
            actor: actor.clone(),
        },
        LaunchPermits {
            _profile: profile_permit,
            repo: repo_permit,
        },
    ))
}

/// Exercise the builtin ACP adapter contract before any durable launch state
/// exists — model and mode availability depend on the account the profile's
/// environment represents, and an unavailable selector should fail as launch
/// validation rather than leave a broken session behind. The synchronous path
/// runs this before creating any rows; the deferred path runs it as the first
/// step of its background task, where a failure lands on the session row
/// instead of the HTTP response. Custom adapters remain operator-owned and
/// keep their recoverable failed-session behavior either way.
/// Acquire the global resolver permit for one registry-reading window and
/// verify the registry generation the request accepted still stands. The
/// request holds this permit only for its DB-fast resolution; the task
/// re-acquires it around each registry read (the disposable handshake's
/// command build, the real launch's command build) so one provisioning never
/// serializes the next launch or a registry edit behind its clone, handshake,
/// worktree, and agent startup. A registry edit in any un-held gap fails the
/// launch onto the session row instead of running a generation nobody
/// previewed.
async fn resolver_window(
    st: &AppState,
    v: &ValidatedLaunch,
) -> Result<crate::launch_gate::RepoLaunchPermit> {
    let permit = st.launch_gate.acquire_resolver().await;
    let current = crate::launch::current_resolver_revision(
        &st.db,
        &v.resolved.view.agent,
        &v.resolved.view.class,
    )
    .await?;
    if current != v.resolved.view.resolver_revision {
        return Err(ProvisionError::conflict(
            "launch settings changed since the session was created; the agent registry now resolves a different generation — retry the launch",
        ));
    }
    Ok(permit)
}

async fn validate_acp_profile(
    st: &AppState,
    v: &ValidatedLaunch,
    repo_root: &std::path::Path,
) -> Result<()> {
    let protocol = v.resolved.view.protocol.as_str();
    let runtime = v.resolved.view.agent.as_str();
    if protocol != "acp" || crate::agent::builtin_agent_type(runtime).is_none() {
        return Ok(());
    }
    let profile_name = v.resolved.profile.name.as_str();
    let launch_profile = &v.resolved.profile;
    // The command build reads the agent registry; hold its gate only for
    // that, releasing before the slow disposable handshake below.
    let mut validation_launch = {
        let _resolver_permit = resolver_window(st, v).await?;
        agent::build_acp_launch(
            &st.db,
            &agent::AcpLaunchSpec {
                session_id: "profile-validation",
                branch_id: "profile-validation",
                runtime,
                work_dir: repo_root,
                server_addr: &st.addr,
                model: v.resolved.view.model.as_str(),
                effort: v.resolved.view.effort.as_str(),
                fast: v.resolved.view.fast.as_str(),
                goal_file: None,
                primer_file: None,
                extra_env: &v.extra_env,
                env_clear: launch_profile.env_clear,
                mode: v.resolved.view.mode.as_str(),
                mode_from_live: false,
                // A disposable handshake needs no repository hook mutation.
                prelude: "none",
                restricted: launch_profile.restricted,
                allowed_tools: &v.stamped_allowed_tools,
                mcp_access: &v.stamped_mcp_access,
                custom: None,
            },
            agent::AcpOpen::Fresh,
        )
        .await
        .map_err(|error| {
            ProvisionError::invalid(format!(
                "profile '{profile_name}' cannot build its ACP validation launch: {error}"
            ))
        })?
    };
    // Model and mode availability do not require starting the profile's MCP
    // servers or passing Loom/GitHub session authority to the disposable
    // adapter. Materialize the ambient environment so provider credentials
    // still match a non-cleared real launch, then remove reserved authority.
    validation_launch.mcp_servers.clear();
    let mut validation_env = BTreeMap::new();
    if !validation_launch.env_clear {
        validation_env.extend(std::env::vars());
    }
    validation_env.extend(validation_launch.env);
    validation_env.retain(|name, _| {
        !name.starts_with("WEAVER_")
            && !name.starts_with("LOOM_")
            && !crate::env_policy::is_boot_only_env(name)
            && !matches!(name.as_str(), "GH_TOKEN" | "GITHUB_TOKEN")
    });
    validation_launch.env = validation_env.into_iter().collect();
    validation_launch.env_clear = true;
    crate::acp::validate_launch(
        &st.db,
        st.acp.transient_sessions(),
        validation_launch,
        std::time::Duration::from_secs(30),
    )
    .await
    .map_err(|error| map_launch_validation_error(profile_name, error))?;
    Ok(())
}

/// The launch's task fields: caller-supplied title/goal, optionally seeded
/// from a GitHub issue or a claimed Loom issue, plus the provenance flags the
/// branch stamp needs.
struct SeededFields {
    goal: String,
    title: String,
    description: String,
    github_repo: Option<String>,
    github_issue: Option<i64>,
    claimed_issue_id: Option<i64>,
    title_was_explicit: bool,
    issue_owned_title: bool,
    title_provenance: TitleProvenance,
}

async fn seed_launch_fields(
    st: &AppState,
    req: &sessions::launch::Input,
    managed_slug: Option<&crate::repo::RepoSlug>,
    repo_root: &std::path::Path,
    origin: &str,
) -> Result<SeededFields> {
    let mut goal = req.goal.clone().unwrap_or_default().trim().to_string();
    let mut title = req
        .title
        .as_deref()
        .and_then(branch_mod::sanitize_user_title);
    let title_was_explicit = title.is_some();
    let mut description = String::new();
    let mut github_repo = None;
    let mut github_issue: Option<i64> = None;
    if let Some(number) = req.issue {
        tracing::info!(issue = number, repo = %repo_root.display(), "fetching github issue to seed session");
        let issue = fetch_launch_issue(st, repo_root, managed_slug, number)
            .await
            .map_err(|e| ProvisionError::invalid(format!("issue #{number}: {e}")))?;
        if title.is_none() {
            title = Some(issue.title.clone());
        }
        if goal.is_empty() {
            goal = if issue.body.trim().is_empty() {
                issue.title.clone()
            } else {
                format!("{}\n\n{}", issue.title, issue.body)
            };
        }
        description = issue.body.clone();
        github_issue = Some(number);
        github_repo = match managed_slug {
            Some(repo) => Some(repo.slug()),
            None => crate::repo::github_slug_for_root(&st.db, repo_root).await?,
        };
        tracing::debug!(issue = number, github_repo = ?github_repo, "seeded session fields from github issue");
    } else if let Some(number) = req.github_issue {
        // The caller already holds the thread (the `@loom` trigger): record the
        // GitHub link on the compatibility work item without fetch-and-seed.
        github_issue = Some(number);
        github_repo = managed_slug.map(|repo| repo.slug());
    }

    // Claiming an existing Loom issue seeds the same three fields from it.
    let repo_root_str = repo_root.display().to_string();
    let mut claimed_issue_id: Option<i64> = None;
    if let Some(issue_id) = req.claim_issue {
        tracing::debug!(issue_id, "claiming existing Loom issue for new session");
        let issue = weaver_core::issue::get(&st.db, issue_id)
            .await?
            .ok_or_else(|| ProvisionError::not_found("issue"))?;
        if issue.repo_root != repo_root_str {
            return Err(ProvisionError::invalid(format!(
                "issue #{issue_id} belongs to a different repo"
            )));
        }
        if title.is_none() {
            title = Some(issue.title.clone());
        }
        if goal.is_empty() {
            goal = if issue.body.trim().is_empty() {
                issue.title.clone()
            } else {
                format!("{}\n\n{}", issue.title, issue.body)
            };
        }
        if description.is_empty() {
            description = issue.body.clone();
        }
        claimed_issue_id = Some(issue_id);
    }
    let issue_owned_title =
        req.issue.is_some() || req.github_issue.is_some() || req.claim_issue.is_some();
    let title_provenance = if title_was_explicit {
        if issue_owned_title && origin == "github" {
            TitleProvenance::Issue
        } else {
            TitleProvenance::User
        }
    } else if issue_owned_title {
        TitleProvenance::Issue
    } else {
        TitleProvenance::Derived
    };
    let title = title
        .and_then(|title| branch_mod::sanitize_user_title(&title))
        .unwrap_or_else(|| branch_mod::derive_title(&goal));

    Ok(SeededFields {
        goal,
        title,
        description,
        github_repo,
        github_issue,
        claimed_issue_id,
        title_was_explicit,
        issue_owned_title,
        title_provenance,
    })
}

/// The exclusive branch choice: an existing branch to reuse, or nothing (which
/// means the launch mints a fresh `weaver/<slug>` branch).
fn requested_existing(req: &sessions::launch::Input) -> Result<Option<String>> {
    let existing = req
        .existing_branch
        .as_deref()
        .map(str::trim)
        .filter(|b| !b.is_empty());
    if existing.is_some()
        && req
            .name
            .as_deref()
            .map(str::trim)
            .is_some_and(|n| !n.is_empty())
    {
        return Err(ProvisionError::invalid(
            "`name` and `existing_branch` are mutually exclusive",
        ));
    }
    Ok(existing.map(str::to_string))
}

/// Resolve the branch the launch claims and the worktree path it will occupy,
/// without creating either — existence checks and unique naming only. These
/// are local queries when the checkout is on disk; a managed repo whose clone
/// has not been acquired yet (the deferred request runs before the task
/// clones it) degrades to database-only checks, and the provisioning task
/// fails into the recoverable state if the git-side facts disagree.
///
/// Returns the branch name, the worktree path, and whether the worktree still
/// needs creating.
async fn resolve_branch_target(
    st: &AppState,
    repo_root: &std::path::Path,
    existing: Option<&str>,
    requested_name: Option<&str>,
    title: &str,
) -> Result<(String, PathBuf)> {
    let repo_ready = repo_root.is_dir();
    let repo_root_str = repo_root.display().to_string();
    if let Some(existing_branch) = existing {
        tracing::info!(branch = %existing_branch, "reusing existing branch for session");
        if repo_ready && !git::branch_exists(repo_root, existing_branch).await {
            return Err(ProvisionError::invalid(format!(
                "branch '{existing_branch}' does not exist in this repo"
            )));
        }
        // Reject if a tracked branch already has a live session.
        if let Some(existing_b) =
            branch_mod::find_by_repo_branch(&st.db, &repo_root_str, existing_branch).await?
        {
            if session_mod::active_for_branch(&st.db, &existing_b.id)
                .await?
                .is_some()
            {
                return Err(ProvisionError::conflict(format!(
                    "branch '{existing_branch}' already has an active session"
                )));
            }
        }
        // An existing worktree is reused as-is; a missing one is created by
        // the provisioning continuation (`ensure_worktree` re-checks).
        let work_dir = if repo_ready {
            match git::worktree_for_branch(repo_root, existing_branch)
                .await
                .map_err(|e| ProvisionError::invalid(e.to_string()))?
            {
                Some(p) => {
                    tracing::debug!(branch = %existing_branch, work_dir = %p.display(), "found existing worktree for branch");
                    p
                }
                None => {
                    let slug = branch_mod::slugify(existing_branch);
                    repo_root.join(".worktrees").join(&slug)
                }
            }
        } else {
            let slug = branch_mod::slugify(existing_branch);
            repo_root.join(".worktrees").join(&slug)
        };
        Ok((existing_branch.to_string(), work_dir))
    } else {
        // Create `weaver/<slug>` with a unique suffix. The base is resolved
        // against origin — fetching on demand — when the worktree is created,
        // so a branch that exists on the remote but not yet in this checkout
        // remains a valid fork point.
        let base_slug = branch_mod::slugify(requested_name.unwrap_or(title));
        tracing::debug!(base_slug = %base_slug, "creating new branch for session");
        let mut slug = base_slug.clone();
        let mut suffix = 2;
        loop {
            let branch_name = format!("weaver/{slug}");
            let dir = repo_root.join(".worktrees").join(&slug);
            let taken_on_disk =
                repo_ready && (git::branch_exists(repo_root, &branch_name).await || dir.exists());
            let taken_in_db = !repo_ready
                && branch_mod::find_by_repo_branch(&st.db, &repo_root_str, &branch_name)
                    .await?
                    .is_some();
            if !taken_on_disk && !taken_in_db {
                break;
            }
            slug = format!("{base_slug}-{suffix}");
            suffix += 1;
        }
        let branch_name = format!("weaver/{slug}");
        let work_dir = repo_root.join(".worktrees").join(&slug);
        Ok((branch_name, work_dir))
    }
}

/// Create the worktree the launch claims, resolving the fork point against
/// origin (fetching on demand). `base` is rewritten with the ref actually
/// forked from (e.g. `origin/<name>`) so the caller can record it. Returns
/// whether this call created the worktree, so an abandoned provisioning can
/// clean up durable disk state it alone brought into existence.
async fn ensure_worktree(
    repo_root: &std::path::Path,
    work_dir: &std::path::Path,
    branch_name: &str,
    base: &mut String,
    existing: Option<&str>,
) -> Result<bool> {
    let created = !work_dir.exists();
    if existing.is_some() {
        if created {
            tokio::fs::create_dir_all(repo_root.join(".worktrees")).await?;
            git::ensure_excluded(repo_root, ".worktrees/").await.ok();
            tracing::info!(branch = %branch_name, work_dir = %work_dir.display(), "provisioning worktree for existing branch");
            git::worktree_add_existing(repo_root, work_dir, branch_name)
                .await
                .map_err(|e| ProvisionError::invalid(e.to_string()))?;
        }
        return Ok(created);
    }
    match git::resolve_base(repo_root, base).await {
        Some(resolved) => *base = resolved,
        None => {
            return Err(ProvisionError::invalid(git::missing_revision_message(
                repo_root, base,
            )));
        }
    }
    tokio::fs::create_dir_all(repo_root.join(".worktrees")).await?;
    git::ensure_excluded(repo_root, ".worktrees/").await.ok();
    tracing::info!(branch = %branch_name, work_dir = %work_dir.display(), base = %base, "provisioning worktree for new branch");
    git::worktree_add(repo_root, work_dir, branch_name, base)
        .await
        .map_err(|e| ProvisionError::invalid(e.to_string()))?;
    Ok(created)
}

/// Stamp the branch row: get-or-create it by `(repo_root, branch)`, then set
/// title, goal, and description from the launch.
async fn stamp_branch_row(
    st: &AppState,
    repo_root_str: &str,
    branch_name: &str,
    base: &str,
    seeded: &SeededFields,
    existing: bool,
) -> Result<Branch> {
    let branch = branch_mod::upsert(&st.db, repo_root_str, branch_name, base).await?;
    tracing::debug!(branch = %branch.id, branch_name = %branch_name, "upserted branch row");
    // A plain relaunch of an existing branch resumes its human-owned identity;
    // only new task input intentionally replaces it.
    let preserve_existing_title = existing
        && !seeded.title_was_explicit
        && !seeded.issue_owned_title
        && seeded.goal.is_empty()
        && !branch.title.is_empty();
    let title = if preserve_existing_title {
        branch.title.clone()
    } else {
        seeded.title.clone()
    };
    if !preserve_existing_title {
        branch_mod::set_title(&st.db, &branch.id, &title, seeded.title_provenance).await?;
    }
    if !seeded.goal.is_empty() {
        branch_mod::set_goal(&st.db, &branch.id, &seeded.goal, "user").await?;
    }
    if !seeded.description.is_empty() {
        branch_mod::set_description(&st.db, &branch.id, &seeded.description).await?;
    }
    // Re-fetch so the row we return reflects the freshly-stamped fields.
    let branch = branch_mod::get(&st.db, &branch.id)
        .await?
        .ok_or_else(|| ProvisionError::internal("branch vanished"))?;
    tracing::debug!(branch = %branch.id, title = %title, "stamped branch title/goal/description");
    Ok(branch)
}

/// Resolve the session-tree parent: the repository-scoped launching branch,
/// plus the exact session ancestry when the actor is itself a session.
async fn resolve_launch_parent(
    st: &AppState,
    req: &sessions::launch::Input,
    actor: &Actor,
    branch: &Branch,
) -> Result<(Option<Branch>, Option<String>)> {
    // The repository-scoped launching branch names an explicitly claimed work
    // item's `source_branch` and supplies the `parent_branch_id` fallback.
    // Attribute that link only inside this repo, and never to the branch
    // itself — `resolve_key` searches globally, so a stray `$WEAVER_BRANCH`
    // from elsewhere must not misattribute provenance.
    let parent = match req
        .parent_branch
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(key) => branch_mod::resolve_key(&st.db, key)
            .await?
            .filter(|b| b.repo_root == branch.repo_root && b.branch != branch.branch),
        None => None,
    };
    // Session ancestry is global, unlike branch/work-item provenance. A scoped
    // session credential identifies the exact launcher even when the child is
    // created in another repository. Admin compatibility launches have no
    // bound session, so retain the same-repo active-branch lookup for them.
    let parent_session_id = if let Some(parent_session_id) = actor.bound_parent_session() {
        Some(parent_session_id.to_string())
    } else {
        match &parent {
            Some(parent) => session_mod::active_for_branch(&st.db, &parent.id)
                .await?
                .map(|session| session.id),
            None => None,
        }
    };
    Ok((parent, parent_session_id))
}

/// The launch policy stamped on the session row.
async fn build_launch_policy(
    v: &ValidatedLaunch,
    parent_session_id: Option<String>,
) -> session_mod::SessionLaunchPolicy {
    let launch_profile = &v.resolved.profile;
    let (creator_kind, creator_subject) = v.actor.creator_identity();
    session_mod::SessionLaunchPolicy {
        profile: launch_profile.name.clone(),
        launch_mode: v.resolved.view.mode.clone(),
        profile_revision: launch_profile.revision,
        profile_lifetime: launch_profile.lifetime,
        strict: launch_profile.strict,
        env_clear: launch_profile.env_clear,
        ambient_allowlist: launch_profile.ambient_allowlist.clone(),
        idle_archive_secs: v.resolved.view.policy.idle_archive_secs,
        turn_budget: v.resolved.view.policy.turn_budget.unwrap_or(0),
        prelude: launch_profile.prelude.clone(),
        restricted: launch_profile.restricted,
        github_repositories: v.stamped_github_repositories.clone(),
        allowed_tools: v.stamped_allowed_tools.clone(),
        mcp_access: v.stamped_mcp_access.clone(),
        launch_snapshot: v.launch_snapshot.clone(),
        creator_kind: creator_kind.to_string(),
        creator_subject,
        parent_session_id,
        automation_run_id: v.actor.automation_run_id().map(str::to_string),
    }
}

/// Write the positional launch prompt (`goal.txt`): goal, scratch references,
/// and tracking notes ride in as the agent's first turn without cluttering the
/// dashboard.
async fn write_goal_file(
    session_id: &str,
    prelude: &str,
    instructions: &str,
    goal: &str,
    scratch_names: &[String],
    tracking_issue: Option<i64>,
) -> Result<Option<PathBuf>> {
    let run_dir = db::run_dir(session_id);
    tokio::fs::create_dir_all(&run_dir).await?;
    let scratch = scratch_note(scratch_names);
    let entrance = entrance_note(tracking_issue);
    let launch_prompt =
        build_launch_prompt(goal, prelude, instructions, &entrance, scratch.as_deref());
    if launch_prompt.is_empty() {
        return Ok(None);
    }
    let f = run_dir.join("goal.txt");
    tokio::fs::write(&f, &launch_prompt).await?;
    tracing::debug!(session = %session_id, "wrote goal file for launch prompt");
    Ok(Some(f))
}

/// Attribute the agent's commits to the launching user (design §6.3, Level A):
/// export their GitHub identity as the git author/committer. Inserted only if
/// not already set by a preceding env layer, so an explicit repo/operator
/// override still wins, and only for an interactive launch that carries a
/// `created_by` principal (webhook/warm/adopt paths have none and keep the
/// shared identity).
async fn attribute_commit_identity(
    st: &AppState,
    created_by: Option<&str>,
    extra_env: &mut Vec<(String, String)>,
) {
    let Some(username) = created_by else {
        return;
    };
    match crate::auth::commit_identity(&st.db, username).await {
        Ok(Some(id)) => {
            for (k, v) in [
                ("GIT_AUTHOR_NAME", &id.name),
                ("GIT_AUTHOR_EMAIL", &id.email),
                ("GIT_COMMITTER_NAME", &id.name),
                ("GIT_COMMITTER_EMAIL", &id.email),
            ] {
                if !extra_env.iter().any(|(ek, _)| ek == k) {
                    extra_env.push((k.to_string(), v.clone()));
                }
            }
            tracing::debug!(%username, "attributed commits to launching user");
        }
        Ok(None) => {
            tracing::debug!(%username, "no commit identity registered, using shared identity")
        }
        Err(e) => tracing::warn!(%username, "failed to resolve commit identity: {e}"),
    }
}

/// Mint the session-bound token (revoking any earlier mint for the same id, so
/// an ambiguous retry never leaves two live tokens) and stamp the
/// session-scoped GitHub credential.
async fn mint_session_credentials(
    st: &AppState,
    v: &ValidatedLaunch,
    session_id: &str,
    branch_id: &str,
    created_by: Option<&str>,
    launch_policy: &session_mod::SessionLaunchPolicy,
    extra_env: &mut Vec<(String, String)>,
) -> Result<()> {
    crate::auth::revoke_session_tokens(&st.db, session_id).await?;
    let session_token = crate::auth::create_session_token_with_policy(
        &st.db,
        crate::auth::session_token_owner(&launch_policy.creator_kind, created_by),
        session_id,
        branch_id,
        v.resolved.profile.restricted,
        &launch_policy.mcp_access,
    )
    .await?;
    let github_app = v.github_app_scoped.then(|| st.trigger.app()).flatten();
    configure_session_github_auth(
        &st.db,
        extra_env,
        created_by,
        &v.resolved.view.class,
        v.resolved.profile.restricted,
        github_app,
    )
    .await;
    set_env(extra_env, "LOOM_TOKEN", session_token);
    set_env(extra_env, "LOOM_SESSION_ID", session_id.to_string());
    Ok(())
}

/// Mark a launch that failed after its rows existed: keep the durable
/// row/worktree visible and recoverable — status `error`, a blocked handoff
/// note, the event trail, and the minted token revoked — instead of silently
/// dropping the session.
async fn mark_launch_failed(
    st: &AppState,
    session: &Session,
    branch: &Branch,
    reason: &str,
    error: &str,
) {
    // The fence keeps a row that was deliberately moved mid-launch (suspended,
    // removed) in the operator's chosen state — no error flip, no handoff tag.
    let marked = match session_mod::mark_launch_error(&st.db, &session.id).await {
        Ok(marked) => marked,
        Err(error) => {
            tracing::warn!(
                session = %session.id,
                %error,
                "could not mark the launch failed"
            );
            return;
        }
    };
    if !marked {
        tracing::info!(
            session = %session.id,
            %reason,
            "launch failure suppressed: the row moved on mid-launch"
        );
        return;
    }
    crate::auth::revoke_session_tokens(&st.db, &session.id)
        .await
        .ok();
    let note = if reason == "provisioning failed" {
        format!("Launch failed: {error}.")
    } else {
        format!("Agent failed to start: {error}. Hand off this session to another provider.")
    };
    tags::set(
        &st.db,
        &branch.id,
        tags::ATTENTION_KEY,
        "blocked",
        &note,
        "loom",
    )
    .await
    .ok();
    events::record_tag(
        &st.db,
        &st.bus,
        &branch.id,
        tags::ATTENTION_KEY,
        "blocked",
        &note,
        "loom",
    )
    .await
    .ok();
    events::record(
        &st.db,
        &st.bus,
        &branch.id,
        "status",
        json!({ "status": "error", "reason": reason, "error": error }),
    )
    .await
    .ok();
}

/// Bring up the session's agent — the ACP adapter over its relay, or the
/// terminal runtime — against an already-inserted session row. A start
/// failure marks the recoverable-error state before returning an error that
/// carries the session id, so every caller can point the operator at the
/// handoff controls.
async fn start_session_agent(
    st: &AppState,
    v: &ValidatedLaunch,
    session: &Session,
    branch: &Branch,
    extra_env: &[(String, String)],
    goal_file: Option<&std::path::Path>,
) -> Result<()> {
    let launch_profile = &v.resolved.profile;
    let view = &v.resolved.view;
    let runtime = view.agent.as_str();
    let work_dir = std::path::Path::new(&session.work_dir);
    if view.protocol == "acp" {
        // `acp::start` binds a relay to the row and reads it back.
        tracing::info!(
            session = %session.id, branch = %branch.id, runtime = %runtime,
            work_dir = %work_dir.display(), mode = %view.mode, "launching acp session"
        );
        // A custom ACP agent supplies the exact adapter command accepted by
        // canonical resolution; registry edits after preview cannot replace it.
        // The command build reads the agent registry — hold its gate for that
        // window only, releasing before the slow runtime startup.
        let launch = {
            let _resolver_permit = resolver_window(st, v).await?;
            agent::build_acp_launch(
                &st.db,
                &agent::AcpLaunchSpec {
                    session_id: &session.id,
                    branch_id: &branch.id,
                    runtime,
                    work_dir,
                    server_addr: &st.addr,
                    model: &view.model,
                    effort: &view.effort,
                    fast: &view.fast,
                    goal_file,
                    primer_file: None,
                    extra_env,
                    env_clear: launch_profile.env_clear,
                    mode: &view.mode,
                    mode_from_live: false,
                    prelude: &launch_profile.prelude,
                    restricted: launch_profile.restricted,
                    allowed_tools: &v.stamped_allowed_tools,
                    mcp_access: &v.stamped_mcp_access,
                    custom: v.resolved.custom_agent.as_ref(),
                },
                agent::AcpOpen::Fresh,
            )
            .await
            .map_err(|e| ProvisionError::internal(e.to_string()))?
        };
        if let Err(e) = crate::acp::start(&st.acp_ctx(), &session.id, launch).await {
            let summary = e.to_string();
            mark_launch_failed(st, session, branch, "acp launch failed", &summary).await;
            return Err(
                ProvisionError::external_failure(format!("acp launch failed: {e}"))
                    .with_session_id(session.id.clone()),
            );
        }
        tracing::info!(session = %session.id, branch = %branch.id, "acp session launched");
        Ok(())
    } else {
        tracing::info!(
            session = %session.id,
            branch = %branch.id,
            runtime = %runtime,
            work_dir = %work_dir.display(),
            env_vars = extra_env.len(),
            "launching agent terminal"
        );
        // The registry window covers the whole terminal launch: unlike the
        // ACP path there is no long-lived handshake after the command build,
        // so the quick spawn is the only thing held on the gate.
        let launched = {
            let _resolver_permit = resolver_window(st, v).await?;
            agent::launch(
                &st.db,
                &agent::LaunchSpec {
                    branch_id: &branch.id,
                    runtime,
                    work_dir,
                    term_session: &session.term_session,
                    goal_file,
                    primer_file: None,
                    prelude: &launch_profile.prelude,
                    server_addr: &st.addr,
                    model: &view.model,
                    effort: &view.effort,
                    extra_env,
                    env_clear: launch_profile.env_clear,
                    custom: v.resolved.custom_agent.as_ref(),
                },
                agent::LaunchMode::Fresh,
            )
            .await
        };
        if let Err(e) = launched {
            let summary = e.to_string();
            mark_launch_failed(st, session, branch, "terminal launch failed", &summary).await;
            return Err(
                ProvisionError::external_failure(format!("terminal launch failed: {e:#}"))
                    .with_session_id(session.id.clone()),
            );
        }
        tracing::info!(session = %session.id, branch = %branch.id, "agent terminal launched");
        Ok(())
    }
}

async fn create_inner(
    st: AppState,
    req: sessions::launch::Input,
    actor: Actor,
) -> Result<Provisioned> {
    let (v, permits) = validate_launch(&st, &req, &actor).await?;
    let created_by = v.actor.display_creator();
    let origin = v.actor.origin();

    // Acquire the managed clone (inside the gate), or reuse the local root
    // resolved during validation. The traversal / allowlist boundary lives in
    // `repo`. A full commit id can be cloned partially; a named base still
    // needs the full remote refs, and an existing branch takes no fork point.
    let base_revision = if req.existing_branch.is_none() {
        req.base.as_deref()
    } else {
        None
    };
    let repo_root = match v.managed_repo_input.as_deref() {
        Some(input) => repo::resolve_clone(&st.db, input, base_revision, st.trigger.app())
            .await
            .map_err(|e| match e {
                repo::ResolveError::BadRequest(m) => ProvisionError::invalid(m),
                repo::ResolveError::Clone(m) => ProvisionError::external_failure(m),
            })?,
        None => v.repo_key.clone(),
    };
    // Canonicalize so repo identity matches the `weaver` CLI's resolver — issues
    // are keyed on this path and the two binaries must agree on it.
    let repo_root = repo_root.canonicalize().unwrap_or(repo_root);
    tracing::debug!(repo_root = %repo_root.display(), "resolved repo root");

    validate_acp_profile(&st, &v, &repo_root).await?;

    let seeded = seed_launch_fields(&st, &req, v.managed_slug.as_ref(), &repo_root, origin).await?;
    let existing = requested_existing(&req)?;
    // Unless the caller pins a base, fork from a freshly-fetched `origin/<default
    // branch>` so new work starts from the latest mainline. `default_base`
    // degrades to the current branch on a remote-less repo.
    let mut base = match req.base.clone() {
        Some(b) => b,
        None => git::default_base(&repo_root).await?,
    };
    tracing::debug!(base = %base, "resolved base branch");
    let requested_name = req.name.as_deref().map(str::trim).filter(|n| !n.is_empty());
    let (branch_name, work_dir) = resolve_branch_target(
        &st,
        &repo_root,
        existing.as_deref(),
        requested_name,
        &seeded.title,
    )
    .await?;
    ensure_worktree(
        &repo_root,
        &work_dir,
        &branch_name,
        &mut base,
        existing.as_deref(),
    )
    .await?;

    // A replacement launch may reuse a worktree with existing Scratch files.
    // Validate and write the merged set while holding the path-scoped permit
    // used by live upload/delete routes, before creating branch/work-item/session.
    let _scratch_permit = st.launch_gate.acquire_scratch(&work_dir).await;
    let scratch_names = write_prepared_initial_scratch(&work_dir, &v.prepared_scratch).await?;
    crate::scratch::ensure_agent_scratch(&work_dir).await;

    let repo_root_str = repo_root.display().to_string();
    let branch = stamp_branch_row(
        &st,
        &repo_root_str,
        &branch_name,
        &base,
        &seeded,
        existing.is_some(),
    )
    .await?;
    let (parent, parent_session_id) = resolve_launch_parent(&st, &req, &v.actor, &branch).await?;
    let parent_branch_name = parent.as_ref().map(|b| b.branch.clone());
    let launch_policy = build_launch_policy(&v, parent_session_id).await;

    // Keep an explicit claimed/imported work item attached for compatibility.
    // Ordinary and delegated launches use their default channel instead of
    // manufacturing a second task object.
    tracing::debug!(branch = %branch.id, "resolving explicit work item for session");
    let tracking_issue = resolve_explicit_work_item(
        &st,
        &branch,
        parent_branch_name.as_deref(),
        &seeded.title,
        &seeded.description,
        seeded.github_repo.as_deref(),
        seeded.github_issue,
        seeded.claimed_issue_id,
    )
    .await?;
    tracing::debug!(branch = %branch.id, tracking_issue = ?tracking_issue, "explicit work item resolved");

    // Automation reserves its session id durably before provisioning. Reusing
    // it here makes retries converge on one runtime identity instead of
    // silently allocating a second session after an ambiguous response.
    let session_id = v
        .actor
        .reserved_session_id()
        .map(str::to_string)
        .unwrap_or_else(branch_mod::new_id);
    let run_dir = db::run_dir(&session_id);
    tokio::fs::create_dir_all(&run_dir).await?;
    tracing::info!(session = %session_id, branch = %branch.id, run_dir = %run_dir.display(), "allocated session id and run dir");
    tracing::debug!(session = %session_id, scratch_files = scratch_names.len(), "wrote initial scratch files");

    let goal_file = write_goal_file(
        &session_id,
        &v.resolved.profile.prelude,
        &v.resolved.profile.instructions,
        &seeded.goal,
        &scratch_names,
        tracking_issue,
    )
    .await?;

    let term_session = format!("weaver-{session_id}");
    tracing::debug!(session = %session_id, term_session = %term_session, "derived terminal session name");

    let mut extra_env = v.extra_env.clone();
    attribute_commit_identity(&st, created_by.as_deref(), &mut extra_env).await;

    // Live the moment the agent spawns — there is no separate `launching` state
    // on this synchronous path.
    let status = agent::initial_status(&st.db, &v.resolved.view.agent).await;
    let new_session = NewSession {
        id: session_id.clone(),
        branch_id: branch.id.clone(),
        work_dir: work_dir.display().to_string(),
        term_session: term_session.clone(),
        agent_kind: v.resolved.view.agent.clone(),
        model: v.resolved.view.model.clone(),
        effort: v.resolved.view.effort.clone(),
        status: status.to_string(),
        github_repo: seeded.github_repo.clone(),
        parent_branch_id: parent.as_ref().map(|b| b.id.clone()),
        managed_by: None,
        created_by: created_by.clone(),
        protocol: v.resolved.view.protocol.clone(),
        origin: origin.to_string(),
        class: v.resolved.view.class.clone(),
        tracking_issue_id: tracking_issue,
    };
    mint_session_credentials(
        &st,
        &v,
        &session_id,
        &branch.id,
        created_by.as_deref(),
        &launch_policy,
        &mut extra_env,
    )
    .await?;
    let session =
        crate::session_layout::insert_session(&st.db, &st.bus, &new_session, &launch_policy)
            .await?;
    start_session_agent(&st, &v, &session, &branch, &extra_env, goal_file.as_deref()).await?;
    tracing::debug!(session = %session.id, status = %status, "inserted session row");
    // The next launch may begin once this agent is live. The remaining writes
    // are bookkeeping and do not touch repository or worktree state.
    drop(permits.repo);

    if let Err(e) = repo::record_use(&st.db, &branch.repo_root).await {
        tracing::warn!(branch = %branch.id, error = %e, "failed to record recent repo");
    }
    events::record(
        &st.db,
        &st.bus,
        &branch.id,
        "status",
        json!({ "status": status, "reason": "session created" }),
    )
    .await
    .ok();

    tracing::info!(
        branch = %branch.id,
        session = %session.id,
        status = %session.status,
        agent = %session.agent_kind,
        "session created"
    );

    crate::metadata_assist::spawn_title_generation(
        st.db.clone(),
        st.bus.clone(),
        st.acp.clone(),
        session.clone(),
        branch.clone(),
        false,
    )
    .await
    .ok();
    Ok(Provisioned { session, branch })
}

// ---------------------------------------------------------------------------
// Deferred launches — the interactive path
// ---------------------------------------------------------------------------

/// The provisioning continuation owned by a deferred launch's background
/// task: the durable rows plus every decided input the slow half needs, and
/// the repo permit that must stay held through agent startup. The resolver
/// permit does not ride along: the task re-acquires it for the short registry
/// reads (see [`resolver_window`]) so one provisioning never serializes the
/// next launch or a registry edit behind its clone, handshake, worktree, and
/// agent startup.
pub struct DeferredLaunch {
    st: AppState,
    session: Session,
    branch: Branch,
    existing_branch: Option<String>,
    /// The caller-pinned fork point, or `None` when the task should resolve
    /// the freshly-fetched `origin/<default>` itself. The branch row carries
    /// only a provisional (stale, or empty when the clone was absent) base
    /// for the pre-response stamp; the task records the ref actually forked
    /// from once the worktree exists.
    base: Option<String>,
    goal: String,
    v: ValidatedLaunch,
    extra_env: Vec<(String, String)>,
    _repo_permit: crate::launch_gate::RepoLaunchPermit,
}

impl DeferredLaunch {
    pub fn session(&self) -> &Session {
        &self.session
    }

    pub fn branch(&self) -> &Branch {
        &self.branch
    }
}

/// Boxed like [`create`] so this future's state machine is codegen'd here.
pub fn create_deferred(
    st: AppState,
    req: sessions::launch::Input,
    actor: Actor,
) -> BoxFut<'static, Result<DeferredLaunch>> {
    Box::pin(create_deferred_inner(st, req, actor))
}

/// The request half of a deferred launch: validate, resolve, and create the
/// durable rows in the `launching` state — everything DB-fast — and hand the
/// clone/fetch, worktree build, and agent startup to the background task.
/// Nothing here touches the managed clone or spawns the agent, so the HTTP
/// response returns as soon as the session exists.
async fn create_deferred_inner(
    st: AppState,
    req: sessions::launch::Input,
    actor: Actor,
) -> Result<DeferredLaunch> {
    let (v, permits) = validate_launch(&st, &req, &actor).await?;
    let created_by = v.actor.display_creator();
    let origin = v.actor.origin();
    // The deferred half keys on the canonical registered path; the clone is
    // acquired by the background task.
    let repo_root = v.repo_key.clone();

    let seeded = seed_launch_fields(&st, &req, v.managed_slug.as_ref(), &repo_root, origin).await?;
    let existing = requested_existing(&req)?;
    // The row stamp carries the best base known without touching the network:
    // the caller's pin, else the origin default as the clone currently holds
    // it, else nothing (the clone is not on disk yet). The task refreshes the
    // fork point — or resolves the default — before creating the worktree.
    let provisional_base = match req.base.clone() {
        Some(b) => b,
        None if repo_root.is_dir() => git::default_base_local(&repo_root).await?,
        None => String::new(),
    };
    tracing::debug!(base = %provisional_base, "resolved provisional base branch");
    let requested_name = req.name.as_deref().map(str::trim).filter(|n| !n.is_empty());
    let (branch_name, work_dir) = resolve_branch_target(
        &st,
        &repo_root,
        existing.as_deref(),
        requested_name,
        &seeded.title,
    )
    .await?;

    // Stamp the branch row before responding, so the returned session points
    // at fully-named durable state.
    let repo_root_str = repo_root.display().to_string();
    let branch = stamp_branch_row(
        &st,
        &repo_root_str,
        &branch_name,
        &provisional_base,
        &seeded,
        existing.is_some(),
    )
    .await?;
    let (parent, parent_session_id) = resolve_launch_parent(&st, &req, &v.actor, &branch).await?;
    let parent_branch_name = parent.as_ref().map(|b| b.branch.clone());
    let launch_policy = build_launch_policy(&v, parent_session_id).await;

    // Keep an explicit claimed/imported work item attached for compatibility.
    tracing::debug!(branch = %branch.id, "resolving explicit work item for session");
    let tracking_issue = resolve_explicit_work_item(
        &st,
        &branch,
        parent_branch_name.as_deref(),
        &seeded.title,
        &seeded.description,
        seeded.github_repo.as_deref(),
        seeded.github_issue,
        seeded.claimed_issue_id,
    )
    .await?;
    tracing::debug!(branch = %branch.id, tracking_issue = ?tracking_issue, "explicit work item resolved");

    let session_id = v
        .actor
        .reserved_session_id()
        .map(str::to_string)
        .unwrap_or_else(branch_mod::new_id);
    let run_dir = db::run_dir(&session_id);
    tokio::fs::create_dir_all(&run_dir).await?;
    tracing::info!(session = %session_id, branch = %branch.id, run_dir = %run_dir.display(), "allocated session id and run dir");

    let term_session = format!("weaver-{session_id}");
    let mut extra_env = v.extra_env.clone();
    attribute_commit_identity(&st, created_by.as_deref(), &mut extra_env).await;
    mint_session_credentials(
        &st,
        &v,
        &session_id,
        &branch.id,
        created_by.as_deref(),
        &launch_policy,
        &mut extra_env,
    )
    .await?;

    let new_session = NewSession {
        id: session_id.clone(),
        branch_id: branch.id.clone(),
        work_dir: work_dir.display().to_string(),
        term_session: term_session.clone(),
        agent_kind: v.resolved.view.agent.clone(),
        model: v.resolved.view.model.clone(),
        effort: v.resolved.view.effort.clone(),
        // Provisioning continues in the background task; `launching` is the
        // state every client sees until the agent is live.
        status: "launching".to_string(),
        github_repo: seeded.github_repo.clone(),
        parent_branch_id: parent.as_ref().map(|b| b.id.clone()),
        managed_by: None,
        created_by,
        protocol: v.resolved.view.protocol.clone(),
        origin: origin.to_string(),
        class: v.resolved.view.class.clone(),
        tracking_issue_id: tracking_issue,
    };
    let session =
        crate::session_layout::insert_session(&st.db, &st.bus, &new_session, &launch_policy)
            .await?;
    events::record(
        &st.db,
        &st.bus,
        &branch.id,
        "status",
        json!({ "status": "launching", "reason": "session created" }),
    )
    .await
    .ok();
    tracing::info!(
        branch = %branch.id,
        session = %session.id,
        agent = %session.agent_kind,
        "session created; provisioning deferred"
    );

    Ok(DeferredLaunch {
        st,
        session,
        branch,
        existing_branch: existing,
        // Only a caller-pinned base rides along; an unpinned launch resolves
        // the freshly-fetched default in the task.
        base: req.base.clone(),
        goal: seeded.goal,
        v,
        extra_env,
        // The profile permit ends with the request: admission is decided
        // and the row inserted, so the next launch may begin; the resolver
        // permit was already released inside `validate_launch`, and the task
        // re-acquires it for each short registry read.
        _repo_permit: permits.repo,
    })
}

/// Finish a deferred launch: acquire the managed clone, validate the ACP
/// profile handshake, build the worktree, and start the agent. The session row
/// already exists in the `launching` state, so any failure here lands on the
/// row — the recoverable-error state with its handoff controls — rather than
/// on an HTTP response the caller already received.
pub async fn run_deferred(launch: DeferredLaunch) {
    let result = run_deferred_inner(&launch).await;
    match result {
        Ok(()) => tracing::info!(session = %launch.session.id, "deferred launch completed"),
        Err(ProvisionError::Abandoned(reason)) => {
            // The operator action that moved the row normally revoked the
            // session token the request minted, but the abandon can also
            // follow a path that does not — revoke defensively so a session
            // that will never run leaves no live credential behind.
            if let Err(error) =
                crate::auth::revoke_session_tokens(&launch.st.db, &launch.session.id).await
            {
                tracing::warn!(session = %launch.session.id, %error, "could not revoke the abandoned launch's session token");
            }
            tracing::info!(session = %launch.session.id, %reason, "deferred launch abandoned");
        }
        Err(error) => {
            // Agent-start failures carry the session id and were marked with
            // their own reason; everything else failed before the agent
            // existed and is marked here.
            if error.session_id().is_none() {
                let summary = error.to_string();
                mark_launch_failed(
                    &launch.st,
                    &launch.session,
                    &launch.branch,
                    "provisioning failed",
                    &summary,
                )
                .await;
            }
            tracing::warn!(session = %launch.session.id, error = %error, "deferred launch failed");
        }
    }
}

/// Refuse to continue provisioning a row that was removed or deliberately
/// moved (suspended, archived, errored — or a lifecycle transition that has
/// begun but not committed) while the task ran — the operator's choice
/// stands and the task abandons rather than fighting it.
async fn require_still_launching(st: &AppState, session: &Session) -> Result<()> {
    let row = session_mod::get(&st.db, &session.id).await?;
    match row {
        None => Err(ProvisionError::Abandoned(
            "session was removed mid-launch".to_string(),
        )),
        Some(row) if row.lifecycle_transition.is_some() => Err(ProvisionError::Abandoned(
            "session began a lifecycle transition mid-launch".to_string(),
        )),
        Some(row) if row.status != "launching" => Err(ProvisionError::Abandoned(format!(
            "session is {}; deferred provisioning abandoned",
            row.status
        ))),
        Some(_) => Ok(()),
    }
}

/// Remove durable disk state a provisioning task created when the operator
/// moved the row mid-launch: a deleted session must not leave an
/// unreferenced worktree — or its forked git branch — behind, and an
/// archived session's worktree is gone by policy. A worktree the task did
/// not create, or a row that still owns its work_dir (a suspended or errored
/// one), is never touched.
async fn abandon_created_worktree(
    st: &AppState,
    session: &Session,
    branch: &Branch,
    created: bool,
    forked: bool,
) {
    if !created {
        return;
    }
    let row = session_mod::get(&st.db, &session.id).await.ok().flatten();
    let gone = row.is_none();
    let archived = matches!(
        row,
        Some(row)
            if row.status == "archived"
                || row.lifecycle_transition.as_deref() == Some("archiving")
    );
    if !gone && !archived {
        // A row that still references its work_dir owns it: a suspended
        // session resumes into this worktree, an errored one can be retried.
        return;
    }
    let repo_root = std::path::Path::new(&branch.repo_root);
    let work_dir = std::path::Path::new(&session.work_dir);
    if let Err(error) = git::worktree_remove(repo_root, work_dir).await {
        tracing::warn!(session = %session.id, %error, "could not remove the worktree created mid-launch");
        tokio::fs::remove_dir_all(work_dir).await.ok();
        return;
    }
    if gone && forked {
        // The row (and with it the branch row) is deleted; mirror `remove`
        // and take the fork this task created too. An archived row keeps
        // its branch for history.
        if let Err(error) = git::delete_branch(repo_root, &branch.branch).await {
            tracing::warn!(session = %session.id, %error, "could not delete the branch forked mid-launch");
        }
    }
}

async fn run_deferred_inner(launch: &DeferredLaunch) -> Result<()> {
    let st = &launch.st;
    let session = &launch.session;
    let branch = &launch.branch;
    let existing_branch = launch.existing_branch.as_deref();
    let v = &launch.v;
    // Acquire the managed clone (inside the gate), or reuse the local root
    // resolved during validation.
    // A full commit id can be cloned partially; a named base still needs the
    // full remote refs, and an existing branch takes no fork point. The
    // caller-pinned base (if any) rides in `launch.base`.
    let base_revision = if existing_branch.is_none() {
        launch.base.as_deref()
    } else {
        None
    };
    let repo_root = match v.managed_repo_input.as_deref() {
        Some(input) => repo::resolve_clone(&st.db, input, base_revision, st.trigger.app())
            .await
            .map_err(|e| match e {
                repo::ResolveError::BadRequest(m) => ProvisionError::invalid(m),
                repo::ResolveError::Clone(m) => ProvisionError::external_failure(m),
            })?,
        None => v.repo_key.clone(),
    };
    let repo_root = repo_root.canonicalize().unwrap_or(repo_root);
    tracing::debug!(repo_root = %repo_root.display(), "resolved repo root");

    // The operator may have suspended (or removed) the row while the task was
    // waiting on the clone; check before spending the handshake and worktree
    // build on a row nobody wants provisioned anymore.
    require_still_launching(st, session).await?;

    validate_acp_profile(st, v, &repo_root).await?;

    // Unless the caller pinned one, fork from a freshly-fetched
    // `origin/<default branch>` — the row stamp recorded only the stale
    // tracking ref (or nothing, when the clone was absent at request time).
    let mut base = match launch.base.as_deref() {
        Some(base) => base.to_string(),
        None => git::default_base(&repo_root).await?,
    };

    // Re-check before creating durable disk state: a delete or archive that
    // landed during the handshake would otherwise be fought by the worktree
    // build below.
    require_still_launching(st, session).await?;

    let work_dir = PathBuf::from(&session.work_dir);
    let created_worktree = ensure_worktree(
        &repo_root,
        &work_dir,
        &branch.branch,
        &mut base,
        existing_branch,
    )
    .await?;
    // Record the ref actually forked from — but only where a fork happened or
    // the stamp had nothing to name: an existing branch keeps its historical
    // base (`upsert` would too), since `changes::load` diffs against it as
    // the review baseline.
    if existing_branch.is_none() || launch.branch.base_branch.trim().is_empty() {
        branch_mod::set_base_branch(&st.db, &branch.id, &base).await?;
    }

    // A replacement launch may reuse a worktree with existing Scratch files.
    // Validate and write the merged set while holding the path-scoped permit
    // used by live upload/delete routes.
    //
    // Any failure from here on — an operator move noticed at a checkpoint, a
    // provisioning error, a promotion that lost its row — runs the abandon
    // cleanup once: durable disk state this task created must not outlive a
    // row that no longer references it. A row that still owns its work_dir
    // (suspended, errored, running) keeps it, and a worktree the task did
    // not create is never touched.
    let outcome = async {
        require_still_launching(st, session).await?;
        let _scratch_permit = st.launch_gate.acquire_scratch(&work_dir).await;
        let scratch_names = write_prepared_initial_scratch(&work_dir, &v.prepared_scratch).await?;
        crate::scratch::ensure_agent_scratch(&work_dir).await;
        tracing::debug!(session = %session.id, scratch_files = scratch_names.len(), "wrote initial scratch files");

        let goal_file = write_goal_file(
            &session.id,
            &v.resolved.profile.prelude,
            &v.resolved.profile.instructions,
            &launch.goal,
            &scratch_names,
            session.tracking_issue_id,
        )
        .await?;

        // The operator may have suspended (or removed) the row while the task
        // ran; provisioning abandons rather than starting an agent nobody wants.
        require_still_launching(st, session).await?;

        start_session_agent(
            st,
            v,
            session,
            branch,
            &launch.extra_env,
            goal_file.as_deref(),
        )
        .await?;

        // The runtime is live the moment it spawns. The row may have left
        // `launching` in the meantime either way: the lifecycle machinery can
        // promote it to `running` itself (a first turn starting while the
        // adapter comes up) — a healthy session — while a deliberate move
        // (suspend, archive, settle, removal) leaves a runtime nobody owns,
        // which is torn down rather than left running invisibly.
        if !session_mod::promote_from_launching(&st.db, &session.id).await? {
            let moved = session_mod::get(&st.db, &session.id).await?;
            match moved.as_ref().map(|row| row.status.as_str()) {
                Some("running") => {}
                _ => {
                    // Removed (None) or deliberately moved — either way the
                    // runtime nobody owns comes down before abandoning.
                    if session.protocol == "acp" {
                        st.acp.stop(&session.id);
                    }
                    if let Err(error) = backend::kill_session_and_wait(&session.term_session).await {
                        tracing::warn!(
                            session = %session.id,
                            %error,
                            "abandoned launch: could not confirm the agent stopped"
                        );
                    }
                    return Err(ProvisionError::Abandoned(format!(
                        "session {}; the agent it just started was stopped",
                        moved
                            .as_ref()
                            .map(|row| row.status.as_str())
                            .unwrap_or("was removed mid-launch")
                    )));
                }
            }
        }
        Ok::<(), ProvisionError>(())
    }
    .await;
    if let Err(error) = outcome {
        abandon_created_worktree(
            st,
            session,
            branch,
            created_worktree,
            existing_branch.is_none(),
        )
        .await;
        return Err(error);
    }

    events::record(
        &st.db,
        &st.bus,
        &branch.id,
        "status",
        json!({ "status": "running", "reason": "agent started" }),
    )
    .await
    .ok();

    if let Err(e) = repo::record_use(&st.db, &branch.repo_root).await {
        tracing::warn!(branch = %branch.id, error = %e, "failed to record recent repo");
    }

    crate::metadata_assist::spawn_title_generation(
        st.db.clone(),
        st.bus.clone(),
        st.acp.clone(),
        session.clone(),
        branch.clone(),
        false,
    )
    .await
    .ok();
    Ok(())
}

fn map_launch_validation_error(
    profile_name: &str,
    error: crate::acp::LaunchValidationError,
) -> ProvisionError {
    match error {
        crate::acp::LaunchValidationError::Validation(error) => ProvisionError::invalid(format!(
            "could not validate profile '{profile_name}': {error:#}"
        )),
        relay @ crate::acp::LaunchValidationError::Relay { .. } => {
            ProvisionError::Internal(anyhow::Error::new(relay).context(format!(
                "could not validate profile '{profile_name}' because the ACP relay failed"
            )))
        }
    }
}

/// Session-specific operating context appended after the goal. This short
/// command map reaches agents whose provider does not inject the primer.
/// `loom summary` recovers context but is not a mandatory first turn.
fn entrance_note(tracking_issue: Option<i64>) -> String {
    let mut note = format!(
        "You are working in a Loom session. Quick commands:\n\
                    - Discover: `loom help`; check access: `loom permissions show`.\n\
                    - Catch up after compaction: `loom summary`.\n\
                    - Report progress: `loom status set --tag ok --message \"tests running\"` (use `attention` or `blocked` when a person must act).\n\
                    - Communicate: `loom channels read`; `loom channels send \"question or update\"`.\n\
                    - Save or delegate: `loom artifacts write plan plan.md`; `loom sessions launch \"implement the parser\"`.\n\
                    - Throwaway scratch work goes in your worktree's `{dir}/` directory (created gitignored; ephemeral, dies with the session).\n\
                    - Embed an image inline in chat by writing it there and referencing `![alt]({dir}/<name>)`.\n\
                    - Link a worktree file: `loom sessions url --path reports/index.md` (uses the public Loom URL).\n\
                    - Read a child's result: `loom channels read --channel <child-id> --kinds result`. A typed child result also notifies its parent channel.\n\
                    - Wait for a result: `loom channels wait --channel <child-id> --kind result --after <last-seen-seq>` (0 for a new child's first result); `sessions wait` observes lifecycle.\n\
                    - Finish delegated work: `loom channels send --kind result --idempotency-key <task-id>:result:1 \"<outcome or PR>\"`. Reuse the key on retries; increment the revision for changed results.",
        dir = AGENT_SCRATCH_DIR
    );
    if let Some(id) = tracking_issue {
        note.push_str(&format!(
            "\nThis session is tracked as Loom issue #{id}. Run `loom issues close {id}` \
             once the task is complete (e.g. the PR is open)."
        ));
    }
    note
}

/// Construct the positional first prompt from the stamped prelude policy.
/// By default the user's goal is always the opening user message, and
/// Loom's own orientation note trails it when the profile's prelude is
/// `weaver`: making an agent fetch context through `loom summary` on turn
/// one adds latency and duplicates it in context. `none` deliberately omits
/// all Loom orientation.
///
/// A profile's opening instructions may reference `{{ goal }}` and/or
/// `{{ loom }}` to place the launch goal and Loom's orientation note
/// wherever the profile wants them instead. Referencing a placeholder drops
/// its default position; whichever one is left unreferenced keeps its
/// default position, so neither is ever silently lost.
fn build_launch_prompt(
    goal: &str,
    prelude: &str,
    instructions: &str,
    entrance: &str,
    scratch: Option<&str>,
) -> String {
    let instructions = instructions.trim();
    let loom_note = if prelude == "weaver" { entrance } else { "" };
    let has_goal_placeholder = goal_placeholder().is_match(instructions);
    let has_loom_placeholder = loom_placeholder().is_match(instructions);

    let mut parts: Vec<String> = Vec::new();
    if has_goal_placeholder || has_loom_placeholder {
        if !has_goal_placeholder && !goal.is_empty() {
            parts.push(goal.to_string());
        }
        let rendered =
            goal_placeholder().replace_all(instructions, |_: &regex::Captures| goal.to_string());
        let rendered =
            loom_placeholder().replace_all(&rendered, |_: &regex::Captures| loom_note.to_string());
        if !rendered.is_empty() {
            parts.push(rendered.into_owned());
        }
        if prelude == "weaver" && !has_loom_placeholder {
            parts.push(entrance.to_string());
        }
    } else {
        if !goal.is_empty() {
            parts.push(goal.to_string());
            if prelude == "weaver" {
                parts.push(entrance.to_string());
            }
        }
        if let Some(section) = profile_instructions_section(instructions) {
            parts.push(section);
        }
    }
    if let Some(scratch) = scratch {
        parts.push(scratch.to_string());
    }
    parts.join("\n\n")
}

fn goal_placeholder() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\{\{\s*goal\s*\}\}").unwrap())
}

fn loom_placeholder() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\{\{\s*loom\s*\}\}").unwrap())
}

pub(crate) fn profile_instructions_section(instructions: &str) -> Option<String> {
    let instructions = instructions.trim();
    (!instructions.is_empty()).then(|| format!("## Profile instructions\n\n{instructions}"))
}

/// Adopt the explicit work item attached to a launch, if any.
///
/// `--claim <id>` and a GitHub-triggered launch keep the issue association
/// because external work needs a stable mapping. Plain session goals and
/// delegated tasks live in their session channel and return `None`.
/// `source_branch` retains provenance for these cases.
#[allow(clippy::too_many_arguments)]
async fn resolve_explicit_work_item(
    st: &AppState,
    branch: &Branch,
    parent_branch: Option<&str>,
    title: &str,
    description: &str,
    github_repo: Option<&str>,
    github_issue: Option<i64>,
    claim_issue: Option<i64>,
) -> Result<Option<i64>> {
    let source = parent_branch.unwrap_or(&branch.branch).to_string();
    tracing::debug!(branch = %branch.id, source = %source, "resolving explicit work item for session");

    // Claiming an existing Loom issue: that issue *is* the tracker, so the
    // claim must land. Propagate failures so we don't return a tracking id
    // for an unclaimed issue.
    if let Some(id) = claim_issue {
        weaver_core::issue::set_claim(&st.db, id, Some(&branch.branch)).await?;
        events::record(
            &st.db,
            &st.bus,
            &branch.id,
            "issue_claimed",
            json!({ "id": id }),
        )
        .await
        .ok();
        return Ok(Some(id));
    }

    // A GitHub-seeded launch tracks the imported issue row.
    if let Some(number) = github_issue {
        let issue = weaver_core::issue::add(
            &st.db,
            &weaver_core::issue::NewIssue {
                repo_root: branch.repo_root.clone(),
                github_repo: github_repo.map(str::to_string),
                source_branch: Some(source),
                claimed_branch: Some(branch.branch.clone()),
                title: title.to_string(),
                body: description.to_string(),
                github_issue: Some(number),
            },
        )
        .await?;
        events::record(
            &st.db,
            &st.bus,
            &branch.id,
            "issue_added",
            json!({ "id": issue.id, "title": issue.title }),
        )
        .await
        .ok();
        return Ok(Some(issue.id));
    }

    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[serial_test::serial]
    async fn slack_producer_mints_session_token_without_a_slack_user() {
        let db = crate::db::connect_in_memory().await.unwrap();
        crate::auth::add_user(&db, "owner", None, None, None, crate::auth::UserRole::Admin)
            .await
            .unwrap();
        let actor = Actor::producer("slack", "slack");
        let created_by = actor.display_creator();
        assert_eq!(actor.creator_identity(), ("system", "slack".to_string()));
        let owner = crate::auth::session_token_owner("system", created_by.as_deref());
        crate::auth::create_session_token(&db, owner, "session-id", "branch-id")
            .await
            .unwrap();
        let token_owner: String = sqlx::query_scalar(
            "SELECT username FROM api_tokens WHERE bound_session_id = 'session-id'",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(token_owner, "owner");
    }

    #[test]
    fn relay_cleanup_failure_is_internal_with_its_cause_chain() {
        let error = crate::acp::LaunchValidationError::Relay {
            error: anyhow::anyhow!("Docker daemon stalled")
                .context("cleaning up ACP validation relay"),
            validation: None,
        };
        let mapped = map_launch_validation_error("prose-cleanup", error);
        let ProvisionError::Internal(error) = mapped else {
            panic!("relay cleanup must not be an invalid profile selection");
        };
        assert_eq!(
            error.chain().map(ToString::to_string).collect::<Vec<_>>(),
            [
                "could not validate profile 'prose-cleanup' because the ACP relay failed",
                "ACP validation relay failed",
                "cleaning up ACP validation relay",
                "Docker daemon stalled",
            ]
        );
    }

    #[test]
    fn unavailable_launch_selector_remains_invalid() {
        let error = crate::acp::LaunchValidationError::Validation(anyhow::anyhow!(
            "launch mode 'auto' is not available"
        ));
        let mapped = map_launch_validation_error("prose-cleanup", error);
        let ProvisionError::Invalid(message, _) = mapped else {
            panic!("unavailable selector must remain an invalid selection");
        };
        assert!(message.contains("prose-cleanup"));
    }

    #[test]
    fn launch_validation_preserves_adapter_failure_in_client_message() {
        let cause = "ACP session/set_config_option failed: adapter connection closed";
        let error = crate::acp::LaunchValidationError::Validation(
            anyhow::anyhow!(cause).context("failed to select launch model 'advertised-model'"),
        );
        let mapped = map_launch_validation_error("default", error);
        let ProvisionError::Invalid(message, _) = mapped else {
            panic!("validation failure must remain an invalid selection");
        };
        // The client receives a string, so the adapter cause must survive this boundary.
        assert!(message.contains(cause), "{message}");
        assert!(message.contains("advertised-model"), "{message}");
        assert!(message.contains("default"), "{message}");
    }

    #[test]
    fn legacy_create_preserves_explicit_agent_default_selectors() {
        let req = sessions::launch::Input {
            profile: Some(" template ".to_string()),
            agent: Some(" ".to_string()),
            model: Some(" ".to_string()),
            effort: Some(String::new()),
            protocol: Some(" ".to_string()),
            mode: Some(" ".to_string()),
            class: Some(" ".to_string()),
            ..Default::default()
        };
        let selection = legacy_launch_selection(&req);
        assert_eq!(selection.profile, "template");
        assert_eq!(selection.overrides.agent, None);
        assert_eq!(selection.overrides.model.as_deref(), Some(""));
        assert_eq!(selection.overrides.effort.as_deref(), Some(""));
        assert_eq!(selection.overrides.protocol.as_deref(), Some(""));
        assert_eq!(selection.overrides.mode, None);
        assert_eq!(selection.overrides.class, None);
    }

    #[tokio::test]
    async fn explicit_work_items_keep_provenance_without_plain_launch_issues() {
        let db = crate::db::connect_in_memory().await.unwrap();
        let st = AppState {
            ctx: crate::Ctx {
                db: db.clone(),
                bus: crate::events::EventBus::new(),
                addr: "127.0.0.1:0".to_string(),
            },
            ide: std::sync::Arc::new(crate::ide::IdeManager::new(crate::ide::ide_home())),
            trigger: crate::github_trigger::GithubTrigger::production(db.clone()),
            acp: crate::acp::AcpRegistry::new(),
            launch_gate: crate::launch_gate::RepoLaunchGate::default(),
            live_launches: Default::default(),
        };
        let child = branch_mod::upsert(&db, "/r", "weaver/child", "main")
            .await
            .unwrap();

        // Ordinary delegated work lives in the child's channel.
        let plain = resolve_explicit_work_item(
            &st,
            &child,
            Some("weaver/parent"),
            "do it",
            "",
            None,
            None,
            None,
        )
        .await
        .unwrap();
        assert!(plain.is_none());

        // A plain top-level goal uses the same no-issue rule.
        let plain_top_level =
            resolve_explicit_work_item(&st, &child, None, "solo", "", None, None, None)
                .await
                .unwrap();
        assert!(plain_top_level.is_none());

        // Imported GitHub work remains an explicit compatibility work item and
        // retains delegation provenance.
        let imported = resolve_explicit_work_item(
            &st,
            &child,
            Some("weaver/parent"),
            "external task",
            "from GitHub",
            Some("octo/repo"),
            Some(19),
            None,
        )
        .await
        .unwrap()
        .unwrap();
        let imported = weaver_core::issue::get(&db, imported)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(imported.source_branch.as_deref(), Some("weaver/parent"));
        assert_eq!(imported.github_issue, Some(19));

        // Claiming an existing issue reuses it.
        let existing = weaver_core::issue::add(
            &db,
            &weaver_core::issue::NewIssue {
                repo_root: "/r".to_string(),
                title: "preexisting".to_string(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let claimed =
            resolve_explicit_work_item(&st, &child, None, "x", "", None, None, Some(existing.id))
                .await
                .unwrap();
        assert_eq!(claimed, Some(existing.id), "a claim reuses the issue id");
        let reclaimed = weaver_core::issue::get(&db, existing.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            reclaimed.claimed_branch.as_deref(),
            Some("weaver/child"),
            "claiming stamps the new branch"
        );
    }

    #[test]
    fn entrance_note_keeps_catch_up_out_of_the_first_turn() {
        let note = entrance_note(Some(42));
        assert!(note.contains("loom summary"));
        assert!(note.contains("after compaction"));
        assert!(!note.contains("summary` first"));
        assert!(!note.contains("prints the full goal"));
        // It tells the agent exactly how to signal "done".
        assert!(note.contains("Loom issue #42"));
        assert!(note.contains("loom issues close 42"));
        assert!(note.contains("loom status"));
        assert!(note.contains(format!("{AGENT_SCRATCH_DIR}/").as_str()));
        assert!(note.contains(&format!("![alt]({AGENT_SCRATCH_DIR}/<name>)")));
        // Untracked sessions get the orientation with no issue contract.
        let untracked = entrance_note(None);
        assert!(untracked.contains("loom summary"));
        assert!(!untracked.contains("issue"));
    }

    #[test]
    fn restricted_prelude_delivers_the_caller_goal_without_weaver_orientation() {
        let goal = "Rewrite only the issue body.\nBody hash: abc123";
        let entrance = "weaver session metadata";
        assert_eq!(build_launch_prompt(goal, "none", "", entrance, None), goal);
        assert_eq!(
            build_launch_prompt(goal, "weaver", "", entrance, None),
            format!("{goal}\n\n{entrance}")
        );
    }

    #[test]
    fn placeholders_are_replaced_with_the_goal_and_loom_orientation() {
        let instructions = "{{ loom }}\n\nHandle this ticket: {{ goal }}";
        assert_eq!(
            build_launch_prompt("Fix bug X", "weaver", instructions, "Loom context.", None),
            "Loom context.\n\nHandle this ticket: Fix bug X"
        );
    }

    #[test]
    fn defaults_apply_when_neither_placeholder_is_set() {
        let instructions = "Use the organization workflow.";
        assert_eq!(
            build_launch_prompt("do the work", "none", instructions, "unused", None),
            "do the work\n\n## Profile instructions\n\nUse the organization workflow."
        );
        assert_eq!(
            build_launch_prompt("do the work", "weaver", instructions, "Weaver context.", None),
            "do the work\n\nWeaver context.\n\n## Profile instructions\n\nUse the organization workflow."
        );
    }
}
