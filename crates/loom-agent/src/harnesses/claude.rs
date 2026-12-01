//! The Claude Code harness: availability, adapter command, launch stages,
//! mode vocabulary, and credentials.

use serde_json::{json, Map, Value};

use super::{binary_on_path, acp_cmd_override, npm_adapter_cmd, Harness};
use crate::agent::{
    join_args, seed_claude_launch_gates, start_terminal, AgentChoice, AgentLaunchContext,
    AgentMetadata, AgentType, ClaudeAgentType, LaunchMode,
};
use crate::agent_kind::BuiltinAgentKind;
use crate::db::Db;

pub(crate) static CLAUDE_AGENT_TYPE: ClaudeAgentType = ClaudeAgentType;

/// The `claude-agent-acp` adapter command: `WEAVER_CLAUDE_ACP_CMD` (env) wins,
/// then the `acp.claude_cmd` setting, else the npm default.
pub async fn acp_cmd(db: &Db) -> String {
    if let Some(cmd) = acp_cmd_override(db, "WEAVER_CLAUDE_ACP_CMD", "acp.claude_cmd").await {
        return cmd;
    }
    npm_adapter_cmd("claude-agent-acp", "@agentclientprotocol/claude-agent-acp")
}

/// Install the Weaver orientation hooks and the first-run launch gates for a
/// terminal-protocol Claude session.
pub async fn prepare(ctx: &AgentLaunchContext<'_>) {
    let loom_bin = crate::agent::loom_bin_path();

    if ctx.prelude == "weaver" {
        if let Err(e) =
            crate::agent::install_hooks(ctx.work_dir, &loom_bin, weaver_core::agent::HookMode::Terminal)
                .await
        {
            tracing::warn!(work_dir = %ctx.work_dir.display(), error = %e,
                "agent hook setup failed; launching without lifecycle hooks");
        }
    }
    if let Err(e) = seed_claude_launch_gates(ctx.work_dir, ctx.model, ctx.effort).await {
        tracing::warn!(work_dir = %ctx.work_dir.display(), error = %e,
            "agent launch-gate setup failed; agent may stall on first-run prompts");
    }
}

impl AgentType for ClaudeAgentType {
    fn metadata(&self) -> AgentMetadata {
        AgentMetadata {
            kind: "claude".to_string(),
            label: "Claude".to_string(),
            models: AgentChoice::list(MODEL_CHOICES),
            efforts: AgentChoice::list(EFFORT_CHOICES),
            accepts_raw_model: true,
            supports_hooks: true,
            builtin: true,
            supports_acp: true,
            protocol: "acp".to_string(),
            available: None,
            modes: super::for_kind(BuiltinAgentKind::Claude)
                .acp_modes()
                .into_iter()
                .map(str::to_string)
                .collect(),
        }
    }

    fn create<'a>(&'a self, ctx: AgentLaunchContext<'a>) -> crate::agent::AgentFuture<'a> {
        Box::pin(async move {
            prepare(&ctx).await;
            start_terminal(&ctx, "claude", &command(&ctx, LaunchMode::Fresh)).await
        })
    }

    fn adopt<'a>(&'a self, ctx: AgentLaunchContext<'a>) -> crate::agent::AgentFuture<'a> {
        Box::pin(async move {
            prepare(&ctx).await;
            start_terminal(&ctx, "claude", &command(&ctx, LaunchMode::Adopt)).await
        })
    }
}

const MODEL_CHOICES: &[(&str, &str)] = &[
    ("haiku", "Haiku"),
    ("sonnet", "Sonnet"),
    ("opus", "Opus"),
    ("fable", "Fable"),
];

const EFFORT_CHOICES: &[(&str, &str)] = &[
    ("low", "Low"),
    ("medium", "Medium"),
    ("high", "High"),
    ("xhigh", "X-High"),
    ("max", "Max"),
];

/// `--model <tier>` for a chosen model, else empty.
pub fn model_args(model: &str) -> String {
    model_arg(model).map(|m| format!("--model {m}")).unwrap_or_default()
}

/// `--effort <level>` for a known level, else empty.
pub fn effort_args(effort: &str) -> String {
    effort_arg(effort).map(|e| format!("--effort {e}")).unwrap_or_default()
}

/// Combine per-session model and effort selections for the Claude protocol.
pub fn combine_args(model: &str, effort: &str) -> String {
    join_args([
        model_arg(model).map(|m| format!("--model {m}")),
        effort_arg(effort).map(|e| format!("--effort {e}")),
    ])
}

fn model_arg(model: &str) -> Option<&str> {
    let model = model.trim();
    (!model.is_empty()).then_some(model)
}

fn effort_arg(effort: &str) -> Option<&str> {
    let effort = effort.trim();
    (!effort.is_empty()).then_some(effort)
}

/// The terminal-protocol command for a Claude session.
pub fn command(ctx: &AgentLaunchContext<'_>, mode: LaunchMode) -> String {
    let args = combine_args(ctx.model, ctx.effort);
    let args = if args.is_empty() {
        String::new()
    } else {
        format!(" {args}")
    };
    match (mode, ctx.primer_file) {
        (LaunchMode::Adopt, Some(p)) => {
            format!(
                "claude --continue{args} --append-system-prompt-file {}",
                crate::agent::sh_single_quote_path(p)
            )
        }
        (LaunchMode::Fresh, Some(p)) => {
            format!(
                "claude{args} --append-system-prompt-file {}",
                crate::agent::sh_single_quote_path(p)
            )
        }
        (LaunchMode::Adopt, None) => format!("claude --continue{args}"),
        (LaunchMode::Fresh, None) => match ctx.goal_file {
            Some(f) => format!("claude{args} \"$(cat {})\"", crate::agent::sh_single_quote_path(f)),
            None => format!("claude{args}"),
        },
    }
}

/// The `_meta.claudeCode.options` object for the claude adapter — only the
/// fields that are configured (model, the primer as `appendSystemPrompt`, the
/// permission mode). `None` when nothing is set.
pub fn acp_meta(
    model: &str,
    primer: Option<&str>,
    mode: &str,
    restricted: bool,
    allowed_tools_json: &str,
) -> Option<Value> {
    let mut options = Map::new();
    let model = model.trim();
    if !model.is_empty() {
        options.insert("model".to_string(), json!(model));
    }
    if let Some(p) = primer.map(str::trim).filter(|s| !s.is_empty()) {
        options.insert("appendSystemPrompt".to_string(), json!(p));
    }
    let mode = mode.trim();
    if !mode.is_empty() {
        options.insert("permissionMode".to_string(), json!(mode));
    }
    let allowed_tools: Vec<String> = serde_json::from_str(allowed_tools_json).unwrap_or_default();
    if restricted {
        let mut tools = Vec::<String>::new();
        for rule in &allowed_tools {
            let Some(name) = crate::profile::allowed_tool_name(rule) else {
                continue;
            };
            // MCP tools are contributed by the server below. `Read` rules also
            // govern Claude's built-in Glob/Grep paths, so expose that complete
            // read-only trio without adding unscoped allow rules.
            let visible = if name == "Read" {
                &["Read", "Glob", "Grep"][..]
            } else if name.starts_with("mcp__") {
                &[]
            } else {
                if !tools.iter().any(|existing| existing == name) {
                    tools.push(name.to_string());
                }
                continue;
            };
            for visible_name in visible {
                if !tools.iter().any(|existing| existing == visible_name) {
                    tools.push((*visible_name).to_string());
                }
            }
        }
        options.insert("allowedTools".to_string(), json!(allowed_tools));
        options.insert("tools".to_string(), json!(tools));
        options.insert("settingSources".to_string(), json!([]));
        options.insert("strictMcpConfig".to_string(), json!(true));
    }
    if options.is_empty() {
        return None;
    }
    Some(json!({ "claudeCode": { "options": options } }))
}

pub(super) static HARNESS: ClaudeHarness = ClaudeHarness;

pub(super) struct ClaudeHarness;

impl Harness for ClaudeHarness {
    fn kind(&self) -> BuiltinAgentKind {
        BuiltinAgentKind::Claude
    }

    fn label(&self) -> &'static str {
        "Claude"
    }

    fn agent_type(&self) -> &'static dyn AgentType {
        &CLAUDE_AGENT_TYPE
    }

    fn credentials(&self) -> &'static [&'static str] {
        &["ANTHROPIC_API_KEY", "CLAUDE_CODE_OAUTH_TOKEN"]
    }

    fn primer_in_meta(&self) -> bool {
        true
    }

    fn retryable_setup_error(&self, error_text: &str) -> bool {
        // Claude's adapter reports a transient not-ready class while its
        // location plugins activate.
        error_text.contains("ServiceUnavailableError")
            || error_text.contains("Location plugins did not finish activating")
    }

    fn acp_mode_for(&self, posture: &str) -> Option<&'static str> {
        let posture = posture.trim();
        Some(match posture {
            "" => super::DEFAULT_ACP_MODE,
            "auto" => "auto",
            "default" => "default",
            "acceptEdits" => "acceptEdits",
            "plan" => "plan",
            "bypassPermissions" => "bypassPermissions",
            _ => return None,
        })
    }

    fn auto_approves_permissions(&self, mode: &str) -> bool {
        mode.trim() == "bypassPermissions"
    }

    fn available(&self) -> super::BoxFut<bool> {
        Box::pin(binary_on_path("claude"))
    }

    fn acp_command<'a>(&'a self, db: &'a Db) -> super::AcpCommandFut<'a> {
        Box::pin(acp_cmd(db))
    }
}
