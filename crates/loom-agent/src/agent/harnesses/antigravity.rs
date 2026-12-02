use super::super::*;

pub(crate) struct AntigravityAgentType;

impl AgentType for AntigravityAgentType {
    fn metadata(&self) -> AgentMetadata {
        let kind = BuiltinAgentKind::Antigravity;
        AgentMetadata {
            kind: kind.as_str().to_string(),
            label: "Antigravity".to_string(),
            models: Vec::new(),
            efforts: Vec::new(),
            accepts_raw_model: true,
            supports_hooks: false,
            builtin: true,
            supports_acp: true,
            protocol: "acp".to_string(),
            available: None,
            modes: kind.acp_modes().into_iter().map(str::to_string).collect(),
        }
    }

    fn create<'a>(&'a self, _ctx: AgentLaunchContext<'a>) -> AgentFuture<'a> {
        Box::pin(async { anyhow::bail!("Antigravity requires the ACP protocol") })
    }

    fn adopt<'a>(&'a self, ctx: AgentLaunchContext<'a>) -> AgentFuture<'a> {
        self.create(ctx)
    }
}

pub(crate) async fn antigravity_acp_cmd(db: &Db) -> String {
    acp_cmd_override(db, "WEAVER_ANTIGRAVITY_ACP_CMD", "acp.antigravity_cmd")
        .await
        .unwrap_or_else(|| "exec agy acp --process-per-session".to_string())
}

impl super::Harness for AntigravityAgentType {
    fn agent_type(&self) -> &'static dyn AgentType {
        &super::super::ANTIGRAVITY_AGENT_TYPE
    }

    fn available(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + '_>> {
        Box::pin(async { binary_on_path("agy").await })
    }

    fn acp_command<'a>(
        &'a self,
        db: &'a Db,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = String> + Send + 'a>> {
        Box::pin(antigravity_acp_cmd(db))
    }

    fn credential_names(&self) -> &'static [&'static str] {
        &[
            "GEMINI_API_KEY",
            "GOOGLE_CLOUD_PROJECT",
            "GOOGLE_CLOUD_LOCATION",
        ]
    }
}
