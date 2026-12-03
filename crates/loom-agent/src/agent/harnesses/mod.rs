mod antigravity;
mod claude;
mod codex;
mod cursor;
mod opencode;

use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use serde_json::Value;

use super::{AgentType, Db};
use crate::agent_kind::BuiltinAgentKind;

pub(crate) trait Harness: Sync {
    fn agent_type(&self) -> &'static dyn AgentType;
    fn available(&self) -> Pin<Box<dyn Future<Output = bool> + Send + '_>>;
    fn acp_command<'a>(&'a self, db: &'a Db) -> Pin<Box<dyn Future<Output = String> + Send + 'a>>;
    fn credential_names(&self) -> &'static [&'static str];
    fn initialize_meta(&self) -> Option<Value> {
        None
    }
    fn probe_pace(&self) -> Duration {
        Duration::ZERO
    }
}

pub(crate) fn get(kind: BuiltinAgentKind) -> &'static dyn Harness {
    match kind {
        BuiltinAgentKind::Claude => &super::CLAUDE_AGENT_TYPE,
        BuiltinAgentKind::Codex => &super::CODEX_AGENT_TYPE,
        BuiltinAgentKind::OpenCode => &super::OPENCODE_AGENT_TYPE,
        BuiltinAgentKind::CursorAgent => &super::CURSOR_AGENT_TYPE,
        BuiltinAgentKind::Antigravity => &super::ANTIGRAVITY_AGENT_TYPE,
    }
}

pub(super) use antigravity::{antigravity_acp_cmd, AntigravityAgentType};
pub(super) use claude::{claude_acp_cmd, claude_acp_meta, ClaudeAgentType};
pub(super) use codex::{codex_acp_cmd, codex_acp_mode, configure_codex_acp, CodexAgentType};
pub(super) use cursor::{cursor_agent_acp_cmd, CursorAgentType};
pub(super) use opencode::{opencode_acp_cmd, OpenCodeAgentType};

#[cfg(test)]
pub(super) use codex::codex_acp_config;

#[cfg(test)]
pub(super) use claude::claude_command;
#[cfg(test)]
pub(super) use codex::codex_command;
#[cfg(test)]
pub(super) use cursor::cursor_agent_command;
#[cfg(test)]
pub(super) use opencode::opencode_command;
