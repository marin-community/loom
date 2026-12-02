use super::super::*;

pub(crate) struct CursorAgentType;

async fn cursor_agent_bin() -> Option<&'static str> {
    if binary_on_path("cursor-agent").await {
        Some("cursor-agent")
    } else if binary_on_path("cursor").await {
        Some("cursor agent")
    } else {
        None
    }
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
            modes: BuiltinAgentKind::CursorAgent
                .acp_modes()
                .into_iter()
                .map(str::to_string)
                .collect(),
        }
    }

    fn create<'a>(&'a self, ctx: AgentLaunchContext<'a>) -> AgentFuture<'a> {
        Box::pin(async move {
            let bin = cursor_agent_bin().await.unwrap_or("cursor-agent");
            start_terminal(
                &ctx,
                "cursor-agent",
                &cursor_agent_command(bin, &ctx, LaunchMode::Fresh),
            )
            .await
        })
    }

    fn adopt<'a>(&'a self, ctx: AgentLaunchContext<'a>) -> AgentFuture<'a> {
        Box::pin(async move {
            let bin = cursor_agent_bin().await.unwrap_or("cursor-agent");
            start_terminal(
                &ctx,
                "cursor-agent",
                &cursor_agent_command(bin, &ctx, LaunchMode::Adopt),
            )
            .await
        })
    }
}

/// Cursor's CLI as the terminal fallback: `--continue` resumes, a fresh run
/// takes the goal positionally. `--model` is passed through verbatim (Cursor
/// scopes effort inside the model id / bracket parameters).
pub(crate) fn cursor_agent_command(
    bin: &str,
    ctx: &AgentLaunchContext<'_>,
    mode: LaunchMode,
) -> String {
    let args = spaced(join_args([
        model_flag(ctx.model).map(|m| format!("--model {}", sh_single_quote(m)))
    ]));
    match (mode, ctx.goal_file.or(ctx.primer_file)) {
        (LaunchMode::Adopt, _) => format!("{bin} --continue{args}"),
        (LaunchMode::Fresh, Some(f)) => {
            format!("{bin}{args} \"$(cat {})\"", sh_single_quote_path(f))
        }
        (LaunchMode::Fresh, None) => format!("{bin}{args}"),
    }
}

/// Cursor's built-in ACP server (`cursor-agent acp`, or `cursor agent acp`);
/// `WEAVER_CURSOR_ACP_CMD` or the `acp.cursor_cmd` setting override it.
pub(crate) async fn cursor_agent_acp_cmd(db: &Db) -> String {
    if let Some(cmd) = acp_cmd_override(db, "WEAVER_CURSOR_ACP_CMD", "acp.cursor_cmd").await {
        return cmd;
    }
    format!("{} acp", cursor_agent_bin().await.unwrap_or("cursor-agent"))
}

impl super::Harness for CursorAgentType {
    fn agent_type(&self) -> &'static dyn AgentType {
        &super::super::CURSOR_AGENT_TYPE
    }

    fn available(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + '_>> {
        Box::pin(async { cursor_agent_bin().await.is_some() })
    }

    fn acp_command<'a>(
        &'a self,
        db: &'a Db,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = String> + Send + 'a>> {
        Box::pin(cursor_agent_acp_cmd(db))
    }

    fn credential_names(&self) -> &'static [&'static str] {
        &["CURSOR_API_KEY", "CURSOR_AUTH_TOKEN"]
    }

    fn initialize_meta(&self) -> Option<serde_json::Value> {
        Some(serde_json::json!({ "parameterizedModelPicker": true }))
    }

    fn probe_pace(&self) -> Duration {
        Duration::from_millis(200)
    }
}
