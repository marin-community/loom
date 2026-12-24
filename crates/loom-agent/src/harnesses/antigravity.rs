//! The Antigravity harness: availability, adapter command, mode vocabulary,
//! credentials, and the model/thinking-level vocabulary its ACP catalogue
//! varies by account.

use serde_json::Value;

use super::{acp_cmd_override, binary_on_path, Harness};
use crate::agent::{AgentLaunchContext, AgentMetadata, AgentType, AntigravityAgentType};
use crate::agent_kind::BuiltinAgentKind;
use crate::catalog::selectors::{self, Selector};
use crate::db::Db;

pub(crate) static ANTIGRAVITY_AGENT_TYPE: AntigravityAgentType = AntigravityAgentType;

/// Antigravity's native ACP server. `WEAVER_ANTIGRAVITY_ACP_CMD` or the
/// `acp.antigravity_cmd` setting override it.
pub async fn acp_cmd(db: &Db) -> String {
    acp_cmd_override(db, "WEAVER_ANTIGRAVITY_ACP_CMD", "acp.antigravity_cmd")
        .await
        .unwrap_or_else(|| "exec agy acp --process-per-session".to_string())
}

impl AgentType for AntigravityAgentType {
    fn metadata(&self) -> AgentMetadata {
        AgentMetadata {
            kind: "antigravity".to_string(),
            label: "Antigravity".to_string(),
            // No code-shipped model list: the picker renders whatever the
            // catalogue probe stored, and a raw id passes validation.
            models: Vec::new(),
            efforts: Vec::new(),
            accepts_raw_model: true,
            supports_hooks: false,
            builtin: true,
            supports_acp: true,
            protocol: "acp".to_string(),
            available: None,
            modes: super::for_kind(BuiltinAgentKind::Antigravity)
                .acp_modes()
                .into_iter()
                .map(str::to_string)
                .collect(),
        }
    }

    fn create<'a>(&'a self, _ctx: AgentLaunchContext<'a>) -> crate::agent::AgentFuture<'a> {
        Box::pin(async { anyhow::bail!("Antigravity requires the ACP protocol") })
    }

    fn adopt<'a>(&'a self, ctx: AgentLaunchContext<'a>) -> crate::agent::AgentFuture<'a> {
        self.create(ctx)
    }
}

pub(super) static HARNESS: AntigravityHarness = AntigravityHarness;

pub(super) struct AntigravityHarness;

impl Harness for AntigravityHarness {
    fn kind(&self) -> BuiltinAgentKind {
        BuiltinAgentKind::Antigravity
    }

    fn label(&self) -> &'static str {
        "Antigravity"
    }

    fn agent_type(&self) -> &'static dyn AgentType {
        &ANTIGRAVITY_AGENT_TYPE
    }

    fn credentials(&self) -> &'static [&'static str] {
        &[
            "GEMINI_API_KEY",
            "GOOGLE_CLOUD_PROJECT",
            "GOOGLE_CLOUD_LOCATION",
        ]
    }

    fn acp_mode_for(&self, posture: &str) -> Option<&'static str> {
        let posture = posture.trim();
        Some(match posture {
            "" | "auto" => "auto",
            "default" => "default",
            "acceptEdits" | "accept-edits" => "accept-edits",
            "plan" => "plan",
            _ => return None,
        })
    }

    fn auto_approves_permissions(&self, _mode: &str) -> bool {
        false
    }

    fn available(&self) -> super::BoxFut<bool> {
        Box::pin(binary_on_path("agy"))
    }

    /// agy can reopen the conversation with the account's defaults after a
    /// process restart, so a `session/load` launch re-applies the last
    /// acknowledged selections.
    fn reapplies_selections_on_load(&self) -> bool {
        true
    }

    /// Antigravity steers a running turn through a plain `session/prompt`
    /// answered immediately with a prompt-shaped result, and advertises
    /// neither `_meta.steering.supported` nor prompt queueing — see the
    /// trait for the full contract.
    fn steers_via_prompt(&self) -> bool {
        true
    }

    fn acp_command<'a>(&'a self, db: &'a Db) -> super::AcpCommandFut<'a> {
        Box::pin(acp_cmd(db))
    }

    fn launch_config_value(
        &self,
        initial_model: Option<&str>,
        initial_effort: Option<&str>,
        selector: Selector,
        desired: &str,
        options: &[Value],
    ) -> Option<String> {
        // Some accounts expose a separate thinking selector and others name
        // each thinking level in the model id.
        if selector == Selector::Model {
            let models = selectors::model_choices(options);
            if !models.iter().any(|model| model.id == desired) {
                for level in ["high", "medium", "low", "xhigh", "max"] {
                    if initial_effort.is_some_and(|effort| effort != level) {
                        continue;
                    }
                    let combined = format!("{desired}-{level}");
                    if models.iter().any(|model| model.id == combined) {
                        return Some(combined);
                    }
                }
            }
        }
        if selector == Selector::Effort {
            if let Some(model) = initial_model {
                if selectors::current_model(options)
                    .as_deref()
                    .and_then(|current| current.strip_prefix(model))
                    .and_then(|suffix| suffix.strip_prefix('-'))
                    == Some(desired)
                {
                    return None;
                }
            }
            if desired == "xhigh" {
                let efforts = selectors::normalize(options).effort;
                if !efforts.iter().any(|effort| effort.id == "xhigh")
                    && efforts.iter().any(|effort| effort.id == "extra")
                {
                    return Some("extra".to_string());
                }
            }
        }
        Some(desired.to_string())
    }

    fn advertised_launch_mode<'a>(&self, mode: &'a str, available: &[String]) -> Option<&'a str> {
        let mode = mode.trim();
        if mode == "auto"
            && !available.iter().any(|mode| mode == "auto")
            && available.iter().any(|mode| mode == "default")
        {
            return Some("default");
        }
        (!mode.is_empty()).then_some(mode)
    }
}
