use super::super::*;

pub(crate) struct OpenCodeAgentType;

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
            modes: BuiltinAgentKind::OpenCode
                .acp_modes()
                .into_iter()
                .map(str::to_string)
                .collect(),
        }
    }

    fn create<'a>(&'a self, ctx: AgentLaunchContext<'a>) -> AgentFuture<'a> {
        Box::pin(async move {
            start_terminal(&ctx, "opencode", &opencode_command(&ctx, LaunchMode::Fresh)).await
        })
    }

    fn adopt<'a>(&'a self, ctx: AgentLaunchContext<'a>) -> AgentFuture<'a> {
        Box::pin(async move {
            start_terminal(&ctx, "opencode", &opencode_command(&ctx, LaunchMode::Adopt)).await
        })
    }
}

/// The Opencode TUI is the terminal fallback for the ACP builtin: `--continue`
/// resumes in an existing worktree, a fresh run preloads the goal via
/// `--prompt`.
pub(crate) fn opencode_command(ctx: &AgentLaunchContext<'_>, mode: LaunchMode) -> String {
    let args = spaced(join_args([
        model_flag(ctx.model).map(|m| format!("--model {}", sh_single_quote(m)))
    ]));
    match (mode, ctx.goal_file.or(ctx.primer_file)) {
        (LaunchMode::Adopt, _) => format!("opencode --continue{args}"),
        (LaunchMode::Fresh, Some(f)) => {
            format!(
                "opencode{args} --prompt \"$(cat {})\"",
                sh_single_quote_path(f)
            )
        }
        (LaunchMode::Fresh, None) => format!("opencode{args}"),
    }
}

/// Opencode's built-in ACP server (`opencode acp`); `WEAVER_OPENCODE_ACP_CMD`
/// or the `acp.opencode_cmd` setting override it.
pub(crate) async fn opencode_acp_cmd(db: &Db) -> String {
    acp_cmd_override(db, "WEAVER_OPENCODE_ACP_CMD", "acp.opencode_cmd")
        .await
        .unwrap_or_else(|| "opencode acp".to_string())
}

impl super::Harness for OpenCodeAgentType {
    fn agent_type(&self) -> &'static dyn AgentType {
        &super::super::OPENCODE_AGENT_TYPE
    }

    fn available(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + '_>> {
        Box::pin(async { binary_on_path("opencode").await })
    }

    fn acp_command<'a>(
        &'a self,
        db: &'a Db,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = String> + Send + 'a>> {
        Box::pin(opencode_acp_cmd(db))
    }

    fn credential_names(&self) -> &'static [&'static str] {
        &["OPENCODE_CONFIG_CONTENT"]
    }
}
