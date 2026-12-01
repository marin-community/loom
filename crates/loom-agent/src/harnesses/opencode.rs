//! The Opencode harness: availability, adapter command, launch stages, mode
//! vocabulary, and credentials.

use super::{binary_on_path, acp_cmd_override, Harness};
use crate::agent::{
    join_args, sh_single_quote, spaced, start_terminal, AgentLaunchContext, AgentMetadata,
    AgentType, LaunchMode, OpenCodeAgentType,
};
use crate::agent_kind::BuiltinAgentKind;
use crate::db::Db;

pub(crate) static OPENCODE_AGENT_TYPE: OpenCodeAgentType = OpenCodeAgentType;

/// Opencode's built-in ACP server (`opencode acp`); `WEAVER_OPENCODE_ACP_CMD`
/// or the `acp.opencode_cmd` setting override it.
pub async fn acp_cmd(db: &Db) -> String {
    acp_cmd_override(db, "WEAVER_OPENCODE_ACP_CMD", "acp.opencode_cmd")
        .await
        .unwrap_or_else(|| "opencode acp".to_string())
}

impl AgentType for OpenCodeAgentType {
    fn metadata(&self) -> AgentMetadata {
        AgentMetadata {
            kind: "opencode".to_string(),
            label: "Opencode".to_string(),
            // The picker reads models from the stored catalogue.
            models: Vec::new(),
            efforts: Vec::new(),
            accepts_raw_model: true,
            supports_hooks: false,
            builtin: true,
            supports_acp: true,
            protocol: "acp".to_string(),
            available: None,
            modes: super::for_kind(BuiltinAgentKind::OpenCode)
                .acp_modes()
                .into_iter()
                .map(str::to_string)
                .collect(),
        }
    }

    fn create<'a>(&'a self, ctx: AgentLaunchContext<'a>) -> crate::agent::AgentFuture<'a> {
        Box::pin(async move {
            start_terminal(&ctx, "opencode", &command(&ctx, LaunchMode::Fresh)).await
        })
    }

    fn adopt<'a>(&'a self, ctx: AgentLaunchContext<'a>) -> crate::agent::AgentFuture<'a> {
        Box::pin(async move {
            start_terminal(&ctx, "opencode", &command(&ctx, LaunchMode::Adopt)).await
        })
    }
}

/// The Opencode TUI is the terminal fallback for the ACP builtin: `--continue`
/// resumes in an existing worktree, a fresh run preloads the goal via
/// `--prompt`.
pub fn command(ctx: &AgentLaunchContext<'_>, mode: LaunchMode) -> String {
    let args = spaced(join_args(
        [(!ctx.model.trim().is_empty()).then(|| {
            format!("--model {}", sh_single_quote(ctx.model.trim()))
        })],
    ));
    match (mode, ctx.goal_file.or(ctx.primer_file)) {
        (LaunchMode::Adopt, _) => format!("opencode --continue{args}"),
        (LaunchMode::Fresh, Some(f)) => {
            format!(
                "opencode{args} --prompt \"$(cat {})\"",
                crate::agent::sh_single_quote_path(f)
            )
        }
        (LaunchMode::Fresh, None) => format!("opencode{args}"),
    }
}

pub(super) static HARNESS: OpenCodeHarness = OpenCodeHarness;

pub(super) struct OpenCodeHarness;

impl Harness for OpenCodeHarness {
    fn kind(&self) -> BuiltinAgentKind {
        BuiltinAgentKind::OpenCode
    }

    fn label(&self) -> &'static str {
        "Opencode"
    }

    fn agent_type(&self) -> &'static dyn AgentType {
        &OPENCODE_AGENT_TYPE
    }

    /// A credential rotation is applied by the boot import and by the
    /// per-pass list/prune; the payload itself is stripped from the
    /// environment before fingerprinting runs, so it is fingerprinted by name.
    fn credentials(&self) -> &'static [&'static str] {
        &["OPENCODE_CONFIG_CONTENT"]
    }

    fn acp_mode_for(&self, posture: &str) -> Option<&'static str> {
        // Opencode ships two agents: `build` runs tools under its own
        // permission prompts, `plan` is read-only. There is no accepted-edits
        // or bypass posture, so neither is offered rather than silently
        // running with different prompts than the name implies.
        let posture = posture.trim();
        Some(match posture {
            "default" | "auto" | "" | "build" => "build",
            "plan" => "plan",
            _ => return None,
        })
    }

    fn auto_approves_permissions(&self, _mode: &str) -> bool {
        // Opencode prompts per its own permission config in both of its modes.
        false
    }

    fn available(&self) -> super::BoxFut<bool> {
        Box::pin(binary_on_path("opencode"))
    }

    fn acp_command<'a>(&'a self, db: &'a Db) -> super::AcpCommandFut<'a> {
        Box::pin(acp_cmd(db))
    }
}
