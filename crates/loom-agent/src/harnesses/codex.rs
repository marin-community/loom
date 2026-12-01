//! The Codex harness: availability, adapter command, launch stages, the
//! `CODEX_CONFIG` sandbox policy, mode vocabulary, and credentials.

use std::collections::HashSet;
use std::path::Path;

use anyhow::{anyhow, Context, Result};
use serde_json::{json, Map, Value};

use super::{binary_on_path, acp_cmd_override, npm_adapter_cmd, Harness};
use crate::agent::{
    join_args, start_terminal, AgentChoice, AgentLaunchContext, AgentMetadata, AgentType,
    CodexAgentType,
};
use crate::agent_kind::BuiltinAgentKind;
use crate::db::Db;

pub(crate) static CODEX_AGENT_TYPE: CodexAgentType = CodexAgentType;

/// Codex's workspace-write mode, with approvals owned by Loom.
pub const CODEX_AGENT_MODE: &str = "agent";

const MODEL_CHOICES: &[(&str, &str)] = &[
    ("gpt-6.2-astra", "GPT-6.2 Astra"),
    ("gpt-6.2-sol", "GPT-6.2 Sol"),
    ("gpt-6.1-sol", "GPT-6.1 Sol"),
    ("gpt-6.1-terra", "GPT-6.1 Terra"),
    ("gpt-6-astra", "GPT-6 Astra"),
    ("gpt-6-sol", "GPT-6 Sol"),
    ("gpt-6-luna", "GPT-6 Luna"),
    ("gpt-5.6-sol", "GPT-5.6 Sol"),
    ("gpt-5.6-terra", "GPT-5.6 Terra"),
    ("gpt-5.6-luna", "GPT-5.6 Luna"),
    ("gpt-5.5", "GPT-5.5"),
    ("gpt-5.4", "GPT-5.4"),
    ("gpt-5.4-mini", "GPT-5.4 Mini"),
    ("gpt-5.3-codex-spark", "GPT-5.3 Codex Spark"),
];

const EFFORT_CHOICES: &[(&str, &str)] = &[
    ("low", "Low"),
    ("medium", "Medium"),
    ("high", "High"),
    ("xhigh", "X-High"),
];

/// The `codex-acp` adapter command: `WEAVER_CODEX_ACP_CMD` (env) wins, then the
/// `acp.codex_cmd` setting, else the npm default (the package bundles a
/// compatible `@openai/codex`).
pub async fn acp_cmd(db: &Db) -> String {
    if let Some(cmd) = acp_cmd_override(db, "WEAVER_CODEX_ACP_CMD", "acp.codex_cmd").await {
        return cmd;
    }
    npm_adapter_cmd("codex-acp", "@agentclientprotocol/codex-acp")
}

impl AgentType for CodexAgentType {
    fn metadata(&self) -> AgentMetadata {
        AgentMetadata {
            kind: "codex".to_string(),
            label: "Codex".to_string(),
            models: AgentChoice::list(MODEL_CHOICES),
            efforts: AgentChoice::list(EFFORT_CHOICES),
            accepts_raw_model: false,
            supports_hooks: false,
            builtin: true,
            supports_acp: true,
            protocol: "acp".to_string(),
            available: None,
            modes: super::for_kind(BuiltinAgentKind::Codex)
                .acp_modes()
                .into_iter()
                .map(str::to_string)
                .collect(),
        }
    }

    fn create<'a>(&'a self, ctx: AgentLaunchContext<'a>) -> crate::agent::AgentFuture<'a> {
        Box::pin(async move { start_terminal(&ctx, "codex", &command(&ctx)).await })
    }

    fn adopt<'a>(&'a self, ctx: AgentLaunchContext<'a>) -> crate::agent::AgentFuture<'a> {
        Box::pin(async move { start_terminal(&ctx, "codex", &command(&ctx)).await })
    }
}

fn model_arg(model: &str) -> Option<String> {
    let model = model.trim();
    if model.is_empty() {
        return None;
    }
    Some(format!("--model {model}"))
}

fn effort_value(effort: &str) -> Option<String> {
    let trimmed = effort.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn effort_arg(effort: &str) -> Option<String> {
    effort_value(effort).map(|e| format!("-c model_reasoning_effort=\\\"{e}\\\""))
}

/// The terminal-protocol command for a Codex session.
pub fn command(ctx: &AgentLaunchContext<'_>) -> String {
    let args = join_args([model_arg(ctx.model), effort_arg(ctx.effort)]);
    let args = if args.is_empty() {
        String::new()
    } else {
        format!(" {args}")
    };
    match ctx.goal_file.or(ctx.primer_file) {
        Some(f) => format!(
            "codex --disable apps{args} \"$(cat {})\"",
            crate::agent::sh_single_quote_path(f)
        ),
        None => format!("codex --disable apps{args}"),
    }
}

/// Apply Loom's Codex policy on top of the shared provider login and any
/// operator-supplied adapter config.
///
/// `agent` mode's on-request approval policy needs Loom in the loop to apply
/// its deterministic one-shot decisions, so the default reviewer is `user`
/// unless `CODEX_CONFIG` already names one. Weaver commands still need to
/// reach Loom from inside that sandbox, so `agent` mode also enables Codex's
/// network proxy for the control plane and, when GitHub auth is enabled, GitHub.
pub fn configure_acp(
    env: &mut Vec<(String, String)>,
    model: &str,
    effort: &str,
    codex_mode: &str,
) -> Result<Vec<String>> {
    let mut config = match env
        .iter()
        .rev()
        .find_map(|(name, value)| (name == "CODEX_CONFIG").then_some(value))
    {
        Some(value) => serde_json::from_str::<Value>(value).context("invalid CODEX_CONFIG JSON")?,
        None => Value::Object(acp_config(model, effort)),
    };
    let config = config
        .as_object_mut()
        .ok_or_else(|| anyhow!("CODEX_CONFIG must be a JSON object"))?;
    if codex_mode.trim() == CODEX_AGENT_MODE {
        config
            .entry("approvals_reviewer".to_string())
            .or_insert_with(|| json!("user"));

        let sandbox = config
            .entry("sandbox_workspace_write".to_string())
            .or_insert_with(|| json!({}));
        let sandbox = sandbox
            .as_object_mut()
            .ok_or_else(|| anyhow!("CODEX_CONFIG.sandbox_workspace_write must be a JSON object"))?;
        sandbox.insert("network_access".to_string(), json!(true));
    }
    let features = config
        .entry("features".to_string())
        .or_insert_with(|| json!({}));
    let features = features
        .as_object_mut()
        .ok_or_else(|| anyhow!("CODEX_CONFIG.features must be a JSON object"))?;
    features.insert("apps".to_string(), json!(false));
    if codex_mode.trim() == CODEX_AGENT_MODE {
        let proxy = features
            .entry("network_proxy".to_string())
            .or_insert_with(|| json!({}));
        if proxy.is_boolean() {
            *proxy = json!({});
        }
        let proxy = proxy
            .as_object_mut()
            .ok_or_else(|| anyhow!("CODEX_CONFIG.features.network_proxy must be a JSON object"))?;
        proxy.insert("enabled".to_string(), json!(true));
        // The Docker control-plane alias resolves to a private address. Domain
        // allow rules alone do not bypass Codex's separate private-network gate.
        proxy.insert("allow_local_binding".to_string(), json!(true));
        let api_host = env
            .iter()
            .rev()
            .find_map(|(name, value)| (name == "WEAVER_API").then_some(value))
            .map(|value| reqwest::Url::parse(value))
            .transpose()
            .context("invalid session WEAVER_API URL")?
            .and_then(|url| url.host_str().map(str::to_string));
        let domains = proxy
            .entry("domains".to_string())
            .or_insert_with(|| json!({}));
        let domains = domains.as_object_mut().ok_or_else(|| {
            anyhow!("CODEX_CONFIG.features.network_proxy.domains must be a JSON object")
        })?;
        for host in ["127.0.0.1", "localhost"]
            .into_iter()
            .chain(api_host.as_deref())
        {
            domains.insert(host.to_string(), json!("allow"));
        }
        if env.iter().any(|(name, value)| {
            name == "LOOM_GITHUB_AUTH_MODE" && matches!(value.as_str(), "broker" | "direct")
        }) {
            // Credential brokerage and GitHub transport need separate network
            // access. Preserve an operator's explicit GitHub deny rule.
            for host in ["github.com", "api.github.com"] {
                domains.entry(host.to_string()).or_insert(json!("allow"));
            }
        }
    }

    // The adapter supplies its own sandbox policy on every turn. Configured
    // writable roots must also travel in the ACP session's additionalDirectories.
    let mut additional_directories: Vec<String> = config
        .get("sandbox_workspace_write")
        .and_then(|sandbox| sandbox.get("writable_roots"))
        .map(|roots| serde_json::from_value(roots.clone()))
        .transpose()
        .context("CODEX_CONFIG.sandbox_workspace_write.writable_roots must be an array of paths")?
        .unwrap_or_default();
    anyhow::ensure!(
        additional_directories
            .iter()
            .all(|root| Path::new(root).is_absolute()),
        "CODEX_CONFIG.sandbox_workspace_write.writable_roots must contain absolute paths"
    );
    let mut seen = HashSet::new();
    additional_directories.retain(|root| seen.insert(root.clone()));

    env.retain(|(name, _)| name != "CODEX_CONFIG");
    env.push((
        "CODEX_CONFIG".to_string(),
        Value::Object(config.clone()).to_string(),
    ));
    Ok(additional_directories)
}

pub(crate) fn acp_config(model: &str, effort: &str) -> Map<String, Value> {
    let mut cfg = Map::new();
    let model = model.trim();
    if !model.is_empty() {
        cfg.insert("model".to_string(), json!(model));
    }
    if let Some(e) = effort_value(effort) {
        cfg.insert("model_reasoning_effort".to_string(), json!(e));
    }
    cfg
}

/// Map the launch mode onto a codex-acp `INITIAL_AGENT_MODE` id. The create API
/// speaks the claude-flavored vocabulary; codex's own ids pass through, so an
/// operator can name `read-only`/`agent`/`agent-full-access` directly. An id
/// codex has no equivalent for is rejected rather than silently booting in
/// `agent` — a different permission posture than the caller asked for.
pub fn acp_mode(mode: &str) -> Result<String> {
    match super::for_kind(BuiltinAgentKind::Codex).acp_mode_for(mode) {
        Some(mapped) => Ok(mapped.to_string()),
        None => Err(anyhow!(
            "codex has no '{mode}' mode (modes: {})",
            super::for_kind(BuiltinAgentKind::Codex)
                .acp_modes()
                .join(", ")
        )),
    }
}

pub(super) static HARNESS: CodexHarness = CodexHarness;

pub(super) struct CodexHarness;

impl Harness for CodexHarness {
    fn kind(&self) -> BuiltinAgentKind {
        BuiltinAgentKind::Codex
    }

    fn label(&self) -> &'static str {
        "Codex"
    }

    fn agent_type(&self) -> &'static dyn AgentType {
        &CODEX_AGENT_TYPE
    }

    fn credentials(&self) -> &'static [&'static str] {
        &["OPENAI_API_KEY"]
    }

    fn acp_mode_for(&self, posture: &str) -> Option<&'static str> {
        let posture = posture.trim();
        Some(match posture {
            "bypassPermissions" => "agent-full-access",
            // codex-acp has no distinct auto-approve mode. `agent` supplies the
            // workspace sandbox; Loom answers its one-shot approval requests.
            "acceptEdits" | "default" | "auto" | "" => CODEX_AGENT_MODE,
            "plan" => "read-only",
            other => return codex_passthrough(other),
        })
    }

    fn auto_approves_permissions(&self, mode: &str) -> bool {
        matches!(
            mode.trim(),
            "bypassPermissions" | "agent-full-access" | CODEX_AGENT_MODE
        )
    }

    fn available(&self) -> super::BoxFut<bool> {
        Box::pin(binary_on_path("codex"))
    }

    fn acp_command<'a>(&'a self, db: &'a Db) -> super::AcpCommandFut<'a> {
        Box::pin(acp_cmd(db))
    }
}

/// Codex's own mode ids pass through so an operator can name one directly —
/// `agent` is the id a live session persists for its ordinary posture.
fn codex_passthrough(mode: &str) -> Option<&'static str> {
    match mode {
        "agent" => Some(CODEX_AGENT_MODE),
        "read-only" => Some("read-only"),
        "agent-full-access" => Some("agent-full-access"),
        _ => None,
    }
}
