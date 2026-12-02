use super::super::*;

pub(crate) struct CodexAgentType;

impl AgentType for CodexAgentType {
    fn metadata(&self) -> AgentMetadata {
        AgentMetadata {
            kind: "codex".to_string(),
            label: "Codex".to_string(),
            models: Vec::new(),
            efforts: Vec::new(),
            accepts_raw_model: false,
            supports_hooks: false,
            builtin: true,
            supports_acp: true,
            protocol: "acp".to_string(),
            available: None,
            modes: BuiltinAgentKind::Codex
                .acp_modes()
                .into_iter()
                .map(str::to_string)
                .collect(),
        }
    }

    fn create<'a>(&'a self, ctx: AgentLaunchContext<'a>) -> AgentFuture<'a> {
        Box::pin(async move { start_terminal(&ctx, "codex", &codex_command(&ctx)).await })
    }

    fn adopt<'a>(&'a self, ctx: AgentLaunchContext<'a>) -> AgentFuture<'a> {
        Box::pin(async move { start_terminal(&ctx, "codex", &codex_command(&ctx)).await })
    }
}

pub(crate) fn codex_command(ctx: &AgentLaunchContext<'_>) -> String {
    let args = join_args([codex_model_arg(ctx.model), codex_effort_arg(ctx.effort)]);
    let args = if args.is_empty() {
        String::new()
    } else {
        format!(" {args}")
    };
    match ctx.goal_file.or(ctx.primer_file) {
        Some(f) => format!(
            "codex --disable apps{args} \"$(cat {})\"",
            sh_single_quote_path(f)
        ),
        None => format!("codex --disable apps{args}"),
    }
}

/// The `codex-acp` adapter command: `WEAVER_CODEX_ACP_CMD` (env) wins, then the
/// `acp.codex_cmd` setting, else the npm default (the package bundles a
/// compatible `@openai/codex`).
pub(crate) async fn codex_acp_cmd(db: &Db) -> String {
    if let Ok(cmd) = std::env::var("WEAVER_CODEX_ACP_CMD") {
        let cmd = cmd.trim();
        if !cmd.is_empty() {
            return cmd.to_string();
        }
    }
    if let Some(cmd) = weaver_core::config::get(db, "acp.codex_cmd")
        .await
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
    {
        return cmd;
    }
    npm_adapter_cmd("codex-acp", "@agentclientprotocol/codex-acp")
}

impl super::Harness for CodexAgentType {
    fn agent_type(&self) -> &'static dyn AgentType {
        &super::super::CODEX_AGENT_TYPE
    }

    fn available(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + '_>> {
        Box::pin(async { binary_on_path("codex").await })
    }

    fn acp_command<'a>(
        &'a self,
        db: &'a Db,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = String> + Send + 'a>> {
        Box::pin(codex_acp_cmd(db))
    }

    fn credential_names(&self) -> &'static [&'static str] {
        &["OPENAI_API_KEY"]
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
pub(crate) fn configure_codex_acp(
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
        None => Value::Object(codex_acp_config(model, effort)),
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

pub(crate) fn codex_acp_config(model: &str, effort: &str) -> Map<String, Value> {
    let mut cfg = Map::new();
    let model = model.trim();
    if !model.is_empty() {
        cfg.insert("model".to_string(), json!(model));
    }
    if let Some(e) = effort_flag(effort) {
        cfg.insert("model_reasoning_effort".to_string(), json!(e));
    }
    cfg
}

/// Map the launch mode onto a codex-acp `INITIAL_AGENT_MODE` id. The create API
/// speaks the claude-flavored vocabulary; codex's own ids pass through, so an
/// operator can name `read-only`/`agent`/`agent-full-access` directly. An id
/// codex has no equivalent for is rejected rather than silently booting in
/// `agent` — a different permission posture than the caller asked for.
pub(crate) fn codex_acp_mode(mode: &str) -> Result<String> {
    match acp_mode_for(BuiltinAgentKind::Codex, mode) {
        Some(mapped) => Ok(mapped.to_string()),
        None => Err(anyhow::anyhow!(
            "codex has no '{mode}' mode (modes: {})",
            BuiltinAgentKind::Codex.acp_modes().join(", ")
        )),
    }
}
