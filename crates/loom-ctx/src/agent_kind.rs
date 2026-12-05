//! Provider-neutral agent-kind ids shared by the storage and protocol layers.
//!
//! Only the wire spelling lives here — `agent_kind` column values, picker ids,
//! and the enum the rest of loom keys on. Every *behaviour* keyed by a harness
//! (modes, credentials, availability, adapter commands) lives in
//! `loom-agent`'s harness registry, which this crate cannot see.

/// The protected compatibility profile selected when no profile is named.
pub const DEFAULT_PROFILE: &str = "default";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BuiltinAgentKind {
    Claude,
    Codex,
    OpenCode,
    CursorAgent,
    Antigravity,
}

impl BuiltinAgentKind {
    pub const ALL: [BuiltinAgentKind; 5] = [
        Self::Claude,
        Self::Codex,
        Self::OpenCode,
        Self::CursorAgent,
        Self::Antigravity,
    ];

    /// The wire id — what a session's `agent_kind` column and the picker store.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::OpenCode => "opencode",
            Self::CursorAgent => "cursor-agent",
            Self::Antigravity => "antigravity",
        }
    }

    pub fn parse(kind: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|candidate| candidate.as_str() == kind)
    }
}

/// Whether `kind` names one of the code-shipped runtimes.
pub fn is_builtin_agent_kind(kind: &str) -> bool {
    BuiltinAgentKind::parse(kind).is_some()
}
