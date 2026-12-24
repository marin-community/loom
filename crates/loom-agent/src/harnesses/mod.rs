//! One module per builtin harness, owning every harness-specific behaviour.
//!
//! Adding a harness means adding one module here plus one entry in
//! [`ALL`]; nothing outside this directory should match on a harness id to
//! decide behaviour. [`Harness`] is the surface the rest of loom iterates:
//! availability, the ACP adapter command, credentials, mode vocabulary, and
//! the catalogue probe's per-harness knobs. The launchable [`AgentType`]
//! (terminal-protocol commands and metadata) lives beside its harness too.
//!
//! `loom-ctx` keeps only the wire id ([`BuiltinAgentKind`]) the storage layer
//! persists; everything behavioural lives here.

pub mod antigravity;
pub mod claude;
pub mod codex;
pub mod cursor;
pub mod opencode;

pub use codex::CODEX_AGENT_MODE;

use std::future::Future;
use std::pin::Pin;

use serde_json::Value;

use crate::agent::AgentType;
use crate::agent_kind::BuiltinAgentKind;
use crate::catalog::selectors::Selector;
use crate::db::Db;

/// The ACP mode id every ACP session boots in when none is requested.
///
/// Claude's `auto` mode runs a background classifier and escalates risky calls.
/// Codex maps this posture to its own `agent` mode plus Loom-owned approval.
pub const DEFAULT_ACP_MODE: &str = weaver_core::config::DEFAULT_AGENT_MODE;

/// Loom's launch postures, in the order a reverse lookup prefers.
const LOOM_POSTURES: [&str; 5] = [
    "default",
    "auto",
    "acceptEdits",
    "plan",
    "bypassPermissions",
];

/// The same postures in the order the picker lists them.
const PICKER_POSTURES: [&str; 5] = [
    "auto",
    "default",
    "acceptEdits",
    "plan",
    "bypassPermissions",
];

type BoxFut<T> = Pin<Box<dyn Future<Output = T> + Send>>;

/// The future returned by [`Harness::acp_command`].
pub(super) type AcpCommandFut<'a> = Pin<Box<dyn Future<Output = String> + Send + 'a>>;

/// Whether `bin` resolves to an executable file on `PATH`.
///
/// Reports presence, not health: a binary that exists but misbehaves still
/// counts as available. On Windows every `PATHEXT` suffix is tried, since an
/// npm-installed CLI ships as `bin.cmd`/`bin.ps1` and never `bin.exe`;
/// elsewhere the file must be a regular file with an execute bit. The
/// filesystem walk runs on a blocking thread so a slow `PATH` entry cannot
/// stall the async runtime.
pub(crate) async fn binary_on_path(bin: &str) -> bool {
    let bin = bin.to_string();
    tokio::task::spawn_blocking(move || {
        let Some(path) = std::env::var_os("PATH") else {
            return false;
        };
        let names = candidate_names(&bin);
        std::env::split_paths(&path)
            .any(|dir| names.iter().any(|name| is_executable_file(&dir.join(name))))
    })
    .await
    .unwrap_or(false)
}

#[cfg(windows)]
fn candidate_names(bin: &str) -> Vec<String> {
    let exts = std::env::var_os("PATHEXT")
        .map(|exts| exts.to_string_lossy().into_owned())
        .unwrap_or_else(|| ".COM;.EXE;.BAT;.CMD".to_string());
    let mut names = vec![bin.to_string()];
    for ext in exts.split(';').filter(|ext| !ext.is_empty()) {
        names.push(format!("{bin}{}", ext.to_ascii_lowercase()));
    }
    names
}

#[cfg(not(windows))]
fn candidate_names(bin: &str) -> [String; 1] {
    [bin.to_string()]
}

#[cfg(windows)]
pub(crate) fn is_executable_file(path: &std::path::Path) -> bool {
    path.is_file()
}

#[cfg(not(windows))]
pub(crate) fn is_executable_file(path: &std::path::Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    match std::fs::metadata(path) {
        Ok(meta) => meta.is_file() && meta.permissions().mode() & 0o111 != 0,
        Err(_) => false,
    }
}

/// An operator override for an ACP adapter command: an env var wins, then a
/// config setting.
pub(super) async fn acp_cmd_override(db: &Db, env_var: &str, setting: &str) -> Option<String> {
    if let Ok(cmd) = std::env::var(env_var) {
        let cmd = cmd.trim();
        if !cmd.is_empty() {
            return Some(cmd.to_string());
        }
    }
    weaver_core::config::get(db, setting)
        .await
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// The npm-installed adapter default: the local binary when present, else
/// `npx --yes <package>` (which also installs it on first use).
pub(super) fn npm_adapter_cmd(bin: &str, package: &str) -> String {
    format!("command -v {bin} >/dev/null 2>&1 && exec {bin}; exec npx --yes {package}")
}

/// Everything loom needs to know about one builtin harness beyond its
/// [`AgentType`] launch stages. All of it is reachable through the registry
/// (`for_kind`), so callers never name a harness twice.
pub trait Harness: Sync {
    /// The wire id — what a session's `agent_kind` column and the picker store.
    fn kind(&self) -> BuiltinAgentKind;

    /// The picker label.
    fn label(&self) -> &'static str;

    /// The launchable builtin [`AgentType`].
    fn agent_type(&self) -> &'static dyn AgentType;

    /// Credential names whose value feeds the catalogue's credential
    /// fingerprint: a rotation of any of them is a full refresh. This one list
    /// serves both fingerprinting and the settings-env change hook, so the two
    /// can never disagree.
    fn credentials(&self) -> &'static [&'static str];

    /// The `_meta` object the catalogue probe sends with `initialize`.
    /// `None` sends none.
    fn initialize_meta(&self) -> Option<Value> {
        None
    }

    /// Whether the adapter carries the primer inside `session/new` `_meta`
    /// (Claude's `appendSystemPrompt`). `false` means a primer-only launch
    /// seeds the primer positionally, mirroring the terminal path.
    fn primer_in_meta(&self) -> bool {
        false
    }

    /// Whether a launch-time setup error is the transient "not ready yet"
    /// class worth retrying.
    fn retryable_setup_error(&self, _error_text: &str) -> bool {
        false
    }

    /// Whether a `session/load` reopen can drop the adapter's last selected
    /// model and effort back to account defaults, so the launch re-applies
    /// the last acknowledged selections. Antigravity reopens that way after
    /// a process restart.
    fn reapplies_selections_on_load(&self) -> bool {
        false
    }

    /// Whether this harness steers a live turn through a plain
    /// `session/prompt`: the adapter injects the message into the running
    /// turn and answers the request immediately with a prompt-shaped
    /// acknowledgement, while the turn's own prompt response still settles
    /// at the turn boundary. Antigravity works this way — it has no
    /// `_session/steering` extension and advertises neither that nor
    /// Claude-style prompt queueing, so no initialize handshake can reveal
    /// the capability. The harness declaration is the only signal.
    fn steers_via_prompt(&self) -> bool {
        false
    }

    /// Environment variables isolating a probe's adapter state from the
    /// operator's real account configuration. A probe steers the adapter
    /// through `session/set_config_option` for every model the reconcile
    /// lists, and an adapter that persists that selection (Cursor writes its
    /// account default model) must never be steered at the operator's real
    /// config. The probe hands the harness a throwaway directory; the
    /// harness maps it to whatever its adapter honors.
    fn probe_env(&self, _scratch: &std::path::Path) -> Vec<(String, String)> {
        Vec::new()
    }

    /// The ACP mode id this harness advertises for one of Loom's launch
    /// postures. A harness's own advertised id maps to itself: a live session
    /// persists the adapter id in `Session.current_mode`, and a respawn
    /// replays that value back through this mapping.
    ///
    /// `None` means the harness has no equivalent and the launch must not
    /// silently fall back to a different permission posture.
    fn acp_mode_for(&self, posture: &str) -> Option<&'static str>;

    /// The Loom modes this harness can honour, for the picker and for profile
    /// validation. Every mode here has an [`Harness::acp_mode_for`] mapping.
    fn acp_modes(&self) -> Vec<&'static str> {
        PICKER_POSTURES
            .into_iter()
            .filter(|posture| self.acp_mode_for(posture).is_some())
            .collect()
    }

    /// Whether an ACP mode asks Loom to auto-answer one-shot permission
    /// requests.
    fn auto_approves_permissions(&self, mode: &str) -> bool;

    /// Whether the harness binary is on `PATH` (presence, not health).
    fn available(&self) -> BoxFut<bool>;

    /// How long the catalogue probe waits between this harness's
    /// `session/set_config_option` calls. Cursor's adapter rate-limits
    /// back-to-back option reads and answers them with errors, so it is
    /// paced; the default probes at full speed.
    fn probe_pace(&self) -> std::time::Duration {
        std::time::Duration::ZERO
    }

    /// The ACP adapter command, using the same override precedence as a live
    /// launch: an env var, then a config setting, then the harness default.
    fn acp_command<'a>(&'a self, db: &'a Db) -> Pin<Box<dyn Future<Output = String> + Send + 'a>>;

    /// Adapt a launch selector's desired value to what this harness's option
    /// vocabulary actually accepts. `None` skips the selector.
    fn launch_config_value(
        &self,
        _initial_model: Option<&str>,
        _initial_effort: Option<&str>,
        _selector: Selector,
        desired: &str,
        _options: &[Value],
    ) -> Option<String> {
        Some(desired.to_string())
    }

    /// The mode id to advertise to `session/set_mode` for this launch, given
    /// the adapter's live list. `None` leaves the adapter's default mode.
    fn advertised_launch_mode<'a>(&self, mode: &'a str, _available: &[String]) -> Option<&'a str> {
        let mode = mode.trim();
        (!mode.is_empty()).then_some(mode)
    }
}

/// The descriptor for a harness id, or `None` when it names no builtin.
pub fn for_kind_str(kind: &str) -> Option<&'static dyn Harness> {
    Some(for_kind(BuiltinAgentKind::parse(kind)?))
}

/// The descriptor for a builtin kind. Exhaustive, so a new
/// [`BuiltinAgentKind`] variant forces an entry here.
pub fn for_kind(kind: BuiltinAgentKind) -> &'static dyn Harness {
    match kind {
        BuiltinAgentKind::Claude => &claude::HARNESS,
        BuiltinAgentKind::Codex => &codex::HARNESS,
        BuiltinAgentKind::OpenCode => &opencode::HARNESS,
        BuiltinAgentKind::CursorAgent => &cursor::HARNESS,
        BuiltinAgentKind::Antigravity => &antigravity::HARNESS,
    }
}

/// Every builtin harness, in picker order.
pub fn all() -> impl ExactSizeIterator<Item = &'static dyn Harness> {
    BuiltinAgentKind::ALL
        .into_iter()
        .map(for_kind)
        .collect::<Vec<_>>()
        .into_iter()
}

// ---------------------------------------------------------------------------
// Harness-neutral façades
//
// The free functions below keep the old call sites (`acp_mode_for(kind, …)`)
// working; each just reaches the descriptor. Mode vocabulary remains
// harness-owned data reached through one place.
// ---------------------------------------------------------------------------

/// The ACP mode id each harness advertises for one of Loom's launch postures.
pub fn acp_mode_for(kind: BuiltinAgentKind, mode: &str) -> Option<&'static str> {
    for_kind(kind).acp_mode_for(mode)
}

/// The Loom posture a stored mode id stands for.
///
/// A live session persists its adapter's own id; surfaces that must speak
/// Loom's vocabulary — a handoff to a different harness, which translates the
/// mode fresh for the target — use this to get back to a posture. An id with
/// no Loom equivalent (Cursor's `ask`) has no answer, and the caller must not
/// silently substitute one.
pub fn loom_mode_for(kind: BuiltinAgentKind, mode: &str) -> Option<&'static str> {
    let mode = mode.trim();
    LOOM_POSTURES
        .into_iter()
        .find(|posture| *posture == mode || for_kind(kind).acp_mode_for(posture) == Some(mode))
}

/// Whether an ACP mode asks Loom to auto-answer one-shot permission requests,
/// for the harness named by id. `None` (a custom adapter, or a mode id no
/// builtin uses) falls back to the posture itself.
pub fn auto_approves_permissions_for(kind: Option<BuiltinAgentKind>, mode: &str) -> bool {
    match kind {
        Some(kind) => for_kind(kind).auto_approves_permissions(mode),
        None => auto_approves_permissions(mode),
    }
}

/// The kind-agnostic reading: a posture id names a no-prompt posture in
/// Loom's own vocabulary. Harnesses whose ordinary mode id collides with one
/// of these (Cursor's `agent`) must not be resolved through here.
pub fn auto_approves_permissions(mode: &str) -> bool {
    matches!(
        mode.trim(),
        "bypassPermissions" | "agent-full-access" | codex::CODEX_AGENT_MODE
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_harness_round_trips_its_own_advertised_mode_ids() {
        let native: &[(BuiltinAgentKind, &[&str])] = &[
            (
                BuiltinAgentKind::Claude,
                &[
                    "auto",
                    "default",
                    "acceptEdits",
                    "plan",
                    "bypassPermissions",
                ],
            ),
            (
                BuiltinAgentKind::Codex,
                &["read-only", "agent", "agent-full-access"],
            ),
            (BuiltinAgentKind::OpenCode, &["build", "plan"]),
            (BuiltinAgentKind::CursorAgent, &["agent", "plan", "ask"]),
            (
                BuiltinAgentKind::Antigravity,
                &["auto", "default", "accept-edits", "plan"],
            ),
        ];
        for (kind, ids) in native {
            for id in *ids {
                assert_eq!(
                    acp_mode_for(*kind, id),
                    Some(*id),
                    "{} must replay its own '{id}'",
                    kind.as_str()
                );
            }
        }
    }

    #[test]
    fn a_posture_a_harness_cannot_express_is_still_rejected() {
        for kind in [BuiltinAgentKind::OpenCode, BuiltinAgentKind::CursorAgent] {
            assert_eq!(acp_mode_for(kind, "bypassPermissions"), None);
            assert_eq!(acp_mode_for(kind, "acceptEdits"), None);
            assert_eq!(acp_mode_for(kind, "not-a-mode"), None);
        }
    }

    #[test]
    fn the_registry_covers_every_builtin_kind_once() {
        let mut seen = std::collections::HashSet::new();
        for harness in all() {
            assert!(seen.insert(harness.kind().as_str()));
            assert!(!harness.label().is_empty());
        }
        assert_eq!(seen.len(), BuiltinAgentKind::ALL.len());
    }

    #[test]
    fn only_cursor_paces_the_catalogue_probe() {
        for harness in all() {
            let paced = harness.kind() == BuiltinAgentKind::CursorAgent;
            assert_eq!(
                harness.probe_pace().is_zero(),
                !paced,
                "{} must{} declare a probe pace",
                harness.kind().as_str(),
                if paced { "" } else { " not" }
            );
        }
    }

    #[test]
    fn only_antigravity_steers_through_a_plain_prompt() {
        for harness in all() {
            let steers = harness.kind() == BuiltinAgentKind::Antigravity;
            assert_eq!(
                harness.steers_via_prompt(),
                steers,
                "{} must{} declare prompt steering",
                harness.kind().as_str(),
                if steers { "" } else { " not" }
            );
        }
    }
}
