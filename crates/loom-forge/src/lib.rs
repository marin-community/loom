//! GitHub integration, repository registry, and session runtime lifecycle.

pub mod github;
pub mod github_app;
pub mod github_manifest;
pub mod github_trigger;
pub mod lifecycle;
pub mod repo;
pub mod runtime;
pub mod user_token;

pub use loom_editor::Ctx;
pub use loom_editor::{
    acp, agent, agent_env, agent_kind, auth, automation, backend, changes, channels, chat, chatlog,
    client_context, conversation_inbox, ctx, custom_agents, custom_mcp, db, env_policy, envfile,
    history, ide, launch, launch_gate, links, logs, loom_config, mcp, paths, profile, profile_data,
    remote_mcp, repo_env, runner, runs, scratch, session, session_layout, session_manager, shell,
    slack_routes, status, terminal, EditorState,
};

/// The session ids whose deferred provisioning tasks are currently running in
/// this process. The monitor consults it before settling a past-grace
/// `launching` row as abandoned: a task that is merely slow — a long clone, a
/// slow ACP handshake — must not be declared dead by its own grace expiring.
/// Process-local by design: a restart empties it, which is exactly when rows
/// really do get stranded.
#[derive(Clone, Default)]
pub struct LiveLaunches {
    inner: std::sync::Arc<tokio::sync::Mutex<std::collections::HashSet<String>>>,
}

impl LiveLaunches {
    pub async fn insert(&self, session_id: &str) {
        self.inner.lock().await.insert(session_id.to_string());
    }

    pub async fn remove(&self, session_id: &str) {
        self.inner.lock().await.remove(session_id);
    }

    pub async fn contains(&self, session_id: &str) -> bool {
        self.inner.lock().await.contains(session_id)
    }
}

/// Shared process state consumed by runtime services and the REST adapter.
#[derive(Clone)]
pub struct AppState {
    pub ctx: Ctx,
    pub ide: std::sync::Arc<ide::IdeManager>,
    pub trigger: std::sync::Arc<github_trigger::GithubTrigger>,
    pub acp: acp::AcpRegistry,
    pub launch_gate: launch_gate::RepoLaunchGate,
    pub live_launches: LiveLaunches,
}

impl AppState {
    pub fn acp_ctx(&self) -> acp::AcpCtx {
        acp::AcpCtx {
            ctx: self.ctx.clone(),
            acp: self.acp.clone(),
        }
    }

    pub fn editor_state(&self) -> EditorState {
        EditorState {
            ctx: self.ctx.clone(),
            ide: self.ide.clone(),
        }
    }
}

impl std::ops::Deref for AppState {
    type Target = Ctx;
    fn deref(&self) -> &Ctx {
        &self.ctx
    }
}

impl axum::extract::FromRef<AppState> for EditorState {
    fn from_ref(state: &AppState) -> Self {
        state.editor_state()
    }
}

pub(crate) use weaver_core::db::Db;
pub(crate) use weaver_core::{branch, config, events, git};
