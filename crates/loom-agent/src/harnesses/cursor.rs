//! The Cursor harness: availability, adapter command, launch stages, mode
//! vocabulary, credentials, and the per-model picker opt-in its adapter needs.

use serde_json::Value;

use super::{acp_cmd_override, binary_on_path, Harness};
use crate::agent::{
    join_args, sh_single_quote, spaced, start_terminal, AgentLaunchContext, AgentMetadata,
    AgentType, CursorAgentType, LaunchMode,
};
use crate::agent_kind::BuiltinAgentKind;
use crate::db::Db;

pub(crate) static CURSOR_AGENT_TYPE: CursorAgentType = CursorAgentType;

/// How to invoke Cursor's CLI agent: the Homebrew `cursor-agent` binary when
/// present, else the `cursor agent` subcommand. `None` when neither is on
/// `PATH`.
pub(super) async fn bin() -> Option<&'static str> {
    if binary_on_path("cursor-agent").await {
        Some("cursor-agent")
    } else if binary_on_path("cursor").await {
        Some("cursor agent")
    } else {
        None
    }
}

/// Cursor's built-in ACP server (`cursor-agent acp`, or `cursor agent acp`);
/// `WEAVER_CURSOR_ACP_CMD` or the `acp.cursor_cmd` setting override it.
pub async fn acp_cmd(db: &Db) -> String {
    if let Some(cmd) = acp_cmd_override(db, "WEAVER_CURSOR_ACP_CMD", "acp.cursor_cmd").await {
        return cmd;
    }
    format!("{} acp", bin().await.unwrap_or("cursor-agent"))
}

impl AgentType for CursorAgentType {
    fn metadata(&self) -> AgentMetadata {
        AgentMetadata {
            kind: "cursor-agent".to_string(),
            label: "Cursor".to_string(),
            // The picker reads models from the stored catalogue.
            models: Vec::new(),
            efforts: Vec::new(),
            accepts_raw_model: true,
            supports_hooks: false,
            builtin: true,
            supports_acp: true,
            protocol: "acp".to_string(),
            available: None,
            modes: super::for_kind(BuiltinAgentKind::CursorAgent)
                .acp_modes()
                .into_iter()
                .map(str::to_string)
                .collect(),
        }
    }

    fn create<'a>(&'a self, ctx: AgentLaunchContext<'a>) -> crate::agent::AgentFuture<'a> {
        Box::pin(async move {
            let bin = bin().await.unwrap_or("cursor-agent");
            start_terminal(&ctx, "cursor-agent", &command(bin, &ctx, LaunchMode::Fresh)).await
        })
    }

    fn adopt<'a>(&'a self, ctx: AgentLaunchContext<'a>) -> crate::agent::AgentFuture<'a> {
        Box::pin(async move {
            let bin = bin().await.unwrap_or("cursor-agent");
            start_terminal(&ctx, "cursor-agent", &command(bin, &ctx, LaunchMode::Adopt)).await
        })
    }
}

/// Cursor's CLI as the terminal fallback: `--continue` resumes, a fresh run
/// takes the goal positionally. `--model` is passed through verbatim (Cursor
/// scopes effort inside the model id / bracket parameters).
pub fn command(bin: &str, ctx: &AgentLaunchContext<'_>, mode: LaunchMode) -> String {
    let args = spaced(join_args([(!ctx.model.trim().is_empty())
        .then(|| format!("--model {}", sh_single_quote(ctx.model.trim())))]));
    match (mode, ctx.goal_file.or(ctx.primer_file)) {
        (LaunchMode::Adopt, _) => format!("{bin} --continue{args}"),
        (LaunchMode::Fresh, Some(f)) => {
            format!(
                "{bin}{args} \"$(cat {})\"",
                crate::agent::sh_single_quote_path(f)
            )
        }
        (LaunchMode::Fresh, None) => format!("{bin}{args}"),
    }
}

pub(super) static HARNESS: CursorAgentHarness = CursorAgentHarness;

pub(super) struct CursorAgentHarness;

impl Harness for CursorAgentHarness {
    fn kind(&self) -> BuiltinAgentKind {
        BuiltinAgentKind::CursorAgent
    }

    fn label(&self) -> &'static str {
        "Cursor"
    }

    fn agent_type(&self) -> &'static dyn AgentType {
        &CURSOR_AGENT_TYPE
    }

    fn credentials(&self) -> &'static [&'static str] {
        &["CURSOR_API_KEY", "CURSOR_AUTH_TOKEN"]
    }

    fn initialize_meta(&self) -> Option<Value> {
        // Cursor opts into separate per-model options. Without this, the
        // adapter bundles effort and fast into the model id and no selector
        // appears.
        Some(serde_json::json!({ "parameterizedModelPicker": true }))
    }

    fn acp_mode_for(&self, posture: &str) -> Option<&'static str> {
        // Cursor advertises `agent`, `plan` and `ask`; its `agent` mode always
        // routes tool approval through the client, so it has no bypass or
        // accepted-edits posture either.
        let posture = posture.trim();
        Some(match posture {
            "default" | "auto" | "" | "agent" => "agent",
            "plan" => "plan",
            "ask" => "ask",
            _ => return None,
        })
    }

    fn auto_approves_permissions(&self, mode: &str) -> bool {
        // Cursor's `agent` mode prompts for every tool call; only the bypass
        // posture id is a no-prompt mode in its vocabulary.
        mode.trim() == "bypassPermissions"
    }

    fn available(&self) -> super::BoxFut<bool> {
        Box::pin(async { bin().await.is_some() })
    }

    /// Cursor's adapter rejects back-to-back option reads, so the catalogue
    /// probe paces its per-model fetches.
    fn probe_pace(&self) -> std::time::Duration {
        std::time::Duration::from_millis(200)
    }

    /// Cursor persists `session/set_config_option` selections to its account
    /// config (`cli-config.json`): whatever model a catalogue probe last
    /// fetched would become every cursor session's default. The probe points
    /// Cursor's config and data dirs at a throwaway directory so it can only
    /// ever steer itself.
    fn probe_env(&self, scratch: &std::path::Path) -> Vec<(String, String)> {
        let dir = scratch.display().to_string();
        vec![
            ("CURSOR_CONFIG_DIR".to_string(), dir.clone()),
            ("CURSOR_DATA_DIR".to_string(), dir),
        ]
    }

    /// Cursor restores the *account* default model after a process restart —
    /// whatever the account config last recorded, not this session's last
    /// live choice — so a `session/load` launch re-applies the last
    /// acknowledged selections, the same rule as antigravity.
    fn reapplies_selections_on_load(&self) -> bool {
        true
    }

    fn acp_command<'a>(&'a self, db: &'a Db) -> super::AcpCommandFut<'a> {
        Box::pin(acp_cmd(db))
    }
}
