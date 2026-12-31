//! The terminal-management seam.
//!
//! Loom's programmatic terminal operations — create a session, check liveness,
//! capture the screen, type into it, kill it — go through here rather than
//! poking the supervisor directly, so the call sites read uniformly and the
//! `tapestry`-specific glue (binary resolution, key-name → bytes) lives in one
//! place.
//!
//! Every session is a [`tapestry`] supervisor: a per-session detached PTY process
//! that streams raw PTY bytes, so an attached xterm owns its own scrollback,
//! selection, and search. Its lifetime is independent of `loom server run`, so a loom
//! restart leaves running terminals untouched — the recovery property that keeps
//! agents alive across restarts.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use anyhow::{bail, Result};

use crate::runner;
use weaver_core::db::Db;

/// Supervisor namespace reserved for disposable ACP prompts and launch validation.
pub const TRANSIENT_SESSION_PREFIX: &str = "weaver-acp-prompt-";

/// Names of nondurable supervisors currently owned by this Loom process.
#[derive(Clone, Default)]
pub struct TransientSessionRegistry {
    names: Arc<Mutex<HashSet<String>>>,
}

/// Process-local ownership for a short-lived detached supervisor.
///
/// One-shot ACP prompts need Tapestry's relay transport but do not have a
/// durable session row. The resource reconciler uses this lease to distinguish
/// a live prompt from a relay left behind by a crashed Loom process.
pub struct TransientSessionLease {
    registry: TransientSessionRegistry,
    name: String,
}

impl Drop for TransientSessionLease {
    fn drop(&mut self) {
        self.registry.names.lock().unwrap().remove(&self.name);
    }
}

impl TransientSessionRegistry {
    /// Claim a transient supervisor name until the returned guard is dropped.
    pub fn lease(&self, name: &str) -> TransientSessionLease {
        self.names.lock().unwrap().insert(name.to_string());
        TransientSessionLease {
            registry: self.clone(),
            name: name.to_string(),
        }
    }

    /// Whether this Loom process currently owns the transient supervisor.
    pub fn contains(&self, name: &str) -> bool {
        self.names.lock().unwrap().contains(name)
    }
}

/// Whether a session with this name has a live supervisor.
pub async fn has_session(name: &str) -> bool {
    tapestry::Client::is_alive(name).await
}

#[derive(Debug, PartialEq, Eq)]
pub enum SupervisorState {
    Live,
    Gone,
    Unknown,
}

/// Only a confirmed runtime loss permits startup to revoke its credentials.
pub async fn supervisor_state(name: &str) -> SupervisorState {
    match tapestry::Client::probe(name).await {
        Ok(true) => SupervisorState::Live,
        Ok(false) => SupervisorState::Gone,
        Err(error) => {
            tracing::warn!(session = %name, %error, "could not confirm runtime loss");
            SupervisorState::Unknown
        }
    }
}

/// The delegated cgroup-v2 subtree sessions confine themselves under. Created
/// and chowned to the loom user at container boot by `loom-cgroup-init` (see
/// the Dockerfile); absent (the normal case outside the standalone deploy)
/// the [`memory_prelude`] guard makes the confinement a no-op.
const AGENT_CGROUP_DIR: &str = "/sys/fs/cgroup/agents";

/// The per-session memory ceiling in GiB, from the `session.memory_max_gb`
/// setting. 0 = unlimited; the setting validates as a signed integer, so a
/// stored negative clamps to 0 rather than silently reverting to the default.
pub async fn memory_max_gb(db: &Db) -> u64 {
    let default = weaver_core::config::DEFAULT_SESSION_MEMORY_MAX_GB;
    weaver_core::config::get_or(db, "session.memory_max_gb", &default.to_string())
        .await
        .trim()
        .parse::<i64>()
        .map(|v| v.max(0) as u64)
        .unwrap_or(default as u64)
}

/// Shell prelude that moves the session into its own memory-limited cgroup
/// before the launch script proper runs — every process the session spawns
/// inherits it, so a runaway agent OOMs alone inside its cgroup instead of
/// taking the host down. Runs only where [`AGENT_CGROUP_DIR`] is writable (the
/// delegated subtree the standalone deploy prepares at boot); elsewhere the
/// guard falls through silently. A *failed* confinement attempt, by contrast,
/// warns into the session terminal so an unlimited session is visible.
///
/// The cap is clamped to the host's physical memory at run time: the shell
/// takes the minimum of the configured ceiling and MemTotal.
/// `memory.swap.max` is zeroed so the ceiling can't
/// leak into swap on a host that has any, but best-effort: the file is
/// missing on kernels without swap accounting, and the RAM cap alone is
/// still worth keeping.
fn memory_prelude(name: &str, memory_max_gb: u64) -> String {
    let dir = format!("{AGENT_CGROUP_DIR}/{name}");
    let bytes = memory_max_gb.saturating_mul(1024 * 1024 * 1024);
    format!(
        r#"if [ -w {AGENT_CGROUP_DIR} ]; then
cap={bytes}
total=$(awk '/^MemTotal:/ {{printf "%.0f\n", $2 * 1024}}' /proc/meminfo 2>/dev/null)
if [ -n "$total" ] && [ "$total" -lt "$cap" ]; then
echo "loom: clamping the {memory_max_gb}g session memory limit to the host's physical memory" >&2
cap=$total
fi
if mkdir -p '{dir}' 2>/dev/null && echo "$cap" > '{dir}/memory.max' 2>/dev/null \
&& echo $$ > '{dir}/cgroup.procs' 2>/dev/null; then \
echo 0 > '{dir}/memory.swap.max' 2>/dev/null || true; else \
echo 'loom: warning: could not apply the {memory_max_gb}g session memory limit' >&2; fi; fi
"#
    )
}

fn session_script(name: &str, script: &str, memory_max_gb: u64) -> String {
    match memory_max_gb {
        0 => script.to_string(),
        gb => format!("{}{}", memory_prelude(name, gb), script),
    }
}

/// Create a detached session running `script` via `sh -c` in `cwd`, with `env`
/// applied to the child's process environment. A non-zero `memory_max_gb`
/// prepends the [`memory_prelude`] confining the session to that many GiB.
///
/// `env` is delivered out of band (over stdin to the supervisor, then via
/// `execve`), not `export`-ed into `script`, so secret values never appear on
/// any process's argv. See [`tapestry::spawn_detached`].
pub async fn new_session(
    name: &str,
    cwd: &std::path::Path,
    script: &str,
    env: &[(&str, &str)],
    env_clear: bool,
    memory_max_gb: u64,
) -> Result<()> {
    new_session_with_placement(
        name,
        cwd,
        script,
        env,
        env_clear,
        memory_max_gb,
        SessionPlacement::Configured,
    )
    .await
}

/// Create a detached PTY session directly beside the Loom server process.
///
/// This intentionally bypasses the configured runner and its per-session
/// memory cgroup. It is reserved for the operator scratch shell, whose purpose
/// is to inspect and administer the Loom control-plane host/container itself.
pub async fn new_session_on_host(
    name: &str,
    cwd: &std::path::Path,
    script: &str,
    env: &[(&str, &str)],
    env_clear: bool,
) -> Result<()> {
    new_session_with_placement(name, cwd, script, env, env_clear, 0, SessionPlacement::Host).await
}

/// Ask `owner`'s Tapestry supervisor to launch a sibling PTY session.
///
/// The sibling inherits the owner's complete materialized environment rather
/// than resolving policy or ambient variables again. With the Docker runner it
/// naturally starts inside the owner's container; with the local runner it is
/// another detached process beside the owner.
pub async fn new_session_derived(
    name: &str,
    cwd: &std::path::Path,
    script: &str,
    memory_max_gb: u64,
    owner: &str,
) -> Result<()> {
    tracing::info!(session = %name, cwd = %cwd.display(), memory_max_gb, owner, "spawning derived terminal session");
    let script = session_script(name, script, memory_max_gb);
    let result = tapestry::Client::connect(owner)
        .await?
        .derive(&tapestry::DerivedLaunch {
            name: name.to_string(),
            cwd: cwd.to_path_buf(),
            script,
            cols: 80,
            rows: 24,
        })
        .await;
    match &result {
        Ok(()) => tracing::info!(session = %name, owner, "derived terminal session spawned"),
        Err(error) => {
            tracing::warn!(session = %name, owner, error = %format!("{error:#}"), "failed to spawn derived terminal session")
        }
    }
    result
}

enum SessionPlacement {
    Configured,
    Host,
}

async fn new_session_with_placement(
    name: &str,
    cwd: &std::path::Path,
    script: &str,
    env: &[(&str, &str)],
    env_clear: bool,
    memory_max_gb: u64,
    placement: SessionPlacement,
) -> Result<()> {
    tracing::info!(session = %name, cwd = %cwd.display(), memory_max_gb, "spawning terminal session");
    let script = session_script(name, script, memory_max_gb);
    let supervisor_bin = tapestry_bin();
    let env = crate::env_policy::without_boot_only(env);
    let options = tapestry::LaunchOptions {
        name,
        cwd,
        script: &script,
        env: &env,
        env_clear,
        strip_env: crate::env_policy::BOOT_ONLY_ENV,
        cols: 80,
        rows: 24,
        mode: tapestry::Mode::Pty,
        segment_max_bytes: None,
        supervisor_bin: supervisor_bin.as_deref(),
    };
    let result = match placement {
        SessionPlacement::Configured => runner::spawn(&options, memory_max_gb).await,
        SessionPlacement::Host => runner::spawn_on_host(&options).await,
    };
    match &result {
        Ok(()) => tracing::info!(session = %name, "terminal session spawned"),
        Err(e) => {
            tracing::warn!(session = %name, error = %format!("{e:#}"), "failed to spawn terminal session")
        }
    }
    result
}

/// Create a detached **relay** session: the supervisor spawns `script` via
/// `sh -c` in `cwd` over plain pipes (no PTY), spooling the child's stdout as
/// newline-delimited frames for a subscriber to replay/stream. The seam for ACP
/// agents; PTY sessions keep [`new_session`].
///
/// `env` is delivered out of band exactly as [`new_session`] does it, so secret
/// values never touch argv. [`has_session`]/[`kill_session`] work unchanged for
/// relay sessions (the control socket is the same).
pub async fn new_relay_session(
    name: &str,
    script: &str,
    env: &[(&str, &str)],
    env_clear: bool,
    cwd: &std::path::Path,
    memory_max_gb: u64,
) -> Result<()> {
    tracing::info!(session = %name, cwd = %cwd.display(), memory_max_gb, "spawning relay session");
    let supervisor_bin = tapestry_bin();
    let env = crate::env_policy::without_boot_only(env);
    let options = tapestry::LaunchOptions {
        name,
        cwd,
        script,
        env: &env,
        env_clear,
        strip_env: crate::env_policy::BOOT_ONLY_ENV,
        cols: 80,
        rows: 24,
        mode: tapestry::Mode::Relay,
        segment_max_bytes: None,
        supervisor_bin: supervisor_bin.as_deref(),
    };
    let result = runner::spawn(&options, memory_max_gb).await;
    match &result {
        Ok(()) => tracing::info!(session = %name, "relay session spawned"),
        Err(e) => tracing::warn!(session = %name, error = %e, "failed to spawn relay session"),
    }
    result
}

/// Subscribe to a relay session's frame stream from `cursor`: the returned
/// [`tapestry::RelayStream`] replays every spooled frame with `seq > cursor`,
/// then streams live frames, then a terminal `Exit`. Only one subscriber exists
/// at a time — this evicts any previous one.
pub async fn subscribe_relay(name: &str, cursor: u64) -> Result<tapestry::RelayStream> {
    tapestry::Client::connect(name)
        .await?
        .subscribe(cursor)
        .await
}

/// Append raw bytes to a relay session's child stdin (complete newline-terminated
/// frames; the relay writes them through untouched).
pub async fn relay_write(name: &str, bytes: &[u8]) -> Result<()> {
    let mut c = tapestry::Client::connect(name).await?;
    c.relay_write(bytes).await
}

/// Advance a relay session's retention watermark to `seq` — everything up to and
/// including it has been durably processed, so fully-acked spool segments can be
/// dropped.
pub async fn relay_ack(name: &str, seq: u64) -> Result<()> {
    let mut c = tapestry::Client::connect(name).await?;
    c.relay_ack(seq).await
}

/// Render the session's screen to text; `history` extra scrollback lines.
pub async fn capture(name: &str, history: usize) -> Result<String> {
    let mut c = tapestry::Client::connect(name).await?;
    c.capture(history as u32).await
}

/// Type `text` into the session verbatim (the `send-keys -l` analogue). No
/// trailing newline; pair with [`send_enter`] to submit.
pub async fn send_literal(name: &str, text: &str) -> Result<()> {
    tracing::debug!(session = %name, bytes = text.len(), "sending literal input to terminal");
    let mut c = tapestry::Client::connect(name).await?;
    c.send(text.as_bytes()).await
}

/// Bracketed-paste framing (DECSET 2004), exactly what a terminal emulator emits
/// around a paste. The markers tell the TUI "this block is content, not
/// keystrokes", so a following [`send_enter`] is read as a distinct submit.
const PASTE_START: &[u8] = b"\x1b[200~";
const PASTE_END: &[u8] = b"\x1b[201~";

/// Deliver `text` as a single bracketed-paste block, then pair with [`send_enter`]
/// to submit — the reliable way to hand an agent a multi-line message.
///
/// Typing multi-line text verbatim ([`send_literal`]) and following it with a bare
/// `Enter` does not submit: an agent TUI (Claude Code) treats the burst as a paste
/// and folds the trailing `\r` into the composer as one more newline, so the whole
/// message lands in the entry box unsent. Bracketed-paste markers avoid this —
/// xterm.js frames every paste the same way — and the closing marker ends the
/// paste so the subsequent `Enter` counts as a submit. Newlines are normalized
/// to `\r`, matching xterm.js.
///
/// Loom only drives agents that enable bracketed paste; where 2004 mode is off the
/// markers would land as literal text, so this is not a general typing primitive.
pub async fn paste(name: &str, text: &str) -> Result<()> {
    let framed = frame_paste(text);
    tracing::debug!(session = %name, bytes = framed.len(), "pasting input to terminal");
    let mut c = tapestry::Client::connect(name).await?;
    c.send(&framed).await
}

/// Wrap `text` in bracketed-paste markers, normalizing newlines to `\r` first
/// (what xterm.js does on paste). Split out from [`paste`] so the framing is
/// unit-testable without a live terminal.
fn frame_paste(text: &str) -> Vec<u8> {
    let normalized = text.replace("\r\n", "\r").replace('\n', "\r");
    let mut framed = Vec::with_capacity(PASTE_START.len() + normalized.len() + PASTE_END.len());
    framed.extend_from_slice(PASTE_START);
    framed.extend_from_slice(normalized.as_bytes());
    framed.extend_from_slice(PASTE_END);
    framed
}

/// Send a single named key (e.g. `Enter`, `Escape`) to the session.
pub async fn send_key(name: &str, key: &str) -> Result<()> {
    let bytes = key_bytes(key);
    tracing::debug!(session = %name, bytes = bytes.len(), "sending key to terminal");
    let mut c = tapestry::Client::connect(name).await?;
    c.send(bytes).await
}

/// Submit the current input — a bare `Enter`.
pub async fn send_enter(name: &str) -> Result<()> {
    tracing::debug!(session = %name, "submitting terminal input");
    send_key(name, "Enter").await
}

/// How long a supervisor gets to release its control socket after being killed
/// before the runner removes its runtime out from under it.
const STOP_DEADLINE: std::time::Duration = std::time::Duration::from_secs(15);

/// How long the runner itself gets to remove a session runtime. The container
/// runner talks to a daemon over a socket, so this call is as capable of
/// wedging as the supervisor it is removing.
const RUNTIME_REMOVE_DEADLINE: std::time::Duration = std::time::Duration::from_secs(30);

/// Kill the session. Best-effort: a missing supervisor means already gone.
pub async fn kill_session(name: &str) -> Result<()> {
    if let Ok(mut c) = tapestry::Client::connect(name).await {
        match c.kill().await {
            Ok(()) => tracing::info!(name = %name, "terminal killed"),
            Err(e) => tracing::warn!(name = %name, error = %e, "failed to kill terminal"),
        }
    } else {
        remove_runtime(name).await?;
    }
    Ok(())
}

/// Kill a session and wait until its supervisor has released the control socket.
///
/// A kill request is acknowledged before the supervisor finishes teardown. A
/// caller that immediately reuses the same name (provider handoff does this)
/// must wait, or the replacement can connect to the dying supervisor.
///
/// Every stage is bounded, because this is what session teardown blocks on: a
/// supervisor that stops answering leaves the caller escalating to
/// [`remove_runtime`] rather than waiting on it forever.
pub async fn kill_session_and_wait(name: &str) -> Result<()> {
    let stopped = tokio::time::timeout(STOP_DEADLINE, async {
        kill_session(name).await?;
        wait_until_stopped(|| has_session(name)).await;
        Ok::<(), anyhow::Error>(())
    })
    .await;
    match stopped {
        Ok(result) => result?,
        Err(_) => tracing::warn!(
            name = %name,
            "terminal did not stop within {STOP_DEADLINE:?}; removing its runtime"
        ),
    }
    remove_runtime(name).await?;
    // Docker may acknowledge a second removal while the first is still in
    // progress; the supervisor socket can remain live until that removal ends.
    tokio::time::timeout(STOP_DEADLINE, wait_until_stopped(|| has_session(name)))
        .await
        .map_err(|_| {
            anyhow::anyhow!("terminal {name} is still alive after runtime removal was requested")
        })?;
    Ok(())
}

async fn wait_until_stopped<F, Fut>(mut is_alive: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    while is_alive().await {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

/// Remove a session's runtime through the configured runner, bounded by
/// [`RUNTIME_REMOVE_DEADLINE`].
async fn remove_runtime(name: &str) -> Result<()> {
    tokio::time::timeout(RUNTIME_REMOVE_DEADLINE, runner::remove(name))
        .await
        .unwrap_or_else(|_| bail!("removing the runtime for {name} timed out"))
}

/// Every session with a live supervisor.
pub async fn list_sessions() -> Result<Vec<String>> {
    Ok(tapestry::list_sessions().await)
}

/// The `tapestry` supervisor binary, resolved as a sibling of the running `loom`
/// executable (they ship together), so the detached supervisor is the real
/// `tapestry` binary rather than `loom` (whose `current_exe` lacks a `supervise`
/// subcommand). `None` falls back to `tapestry` on `PATH`. An explicit
/// `WEAVER_TAPESTRY_BIN` overrides both — used by the integration tests, whose
/// `loom` and `tapestry` are built into the same target dir.
fn tapestry_bin() -> Option<std::path::PathBuf> {
    if let Ok(p) = std::env::var("WEAVER_TAPESTRY_BIN") {
        return Some(std::path::PathBuf::from(p));
    }
    std::env::current_exe()
        .ok()
        .as_deref()
        .and_then(std::path::Path::parent)
        .map(|d| d.join("tapestry"))
        .filter(|p| p.exists())
}

/// Translate the small set of key names loom uses into the raw bytes a PTY
/// expects. Unknown names fall through as their literal text.
fn key_bytes(key: &str) -> &[u8] {
    match key {
        "Enter" => b"\r",
        "Escape" => b"\x1b",
        "Tab" => b"\t",
        "Space" => b" ",
        "BSpace" => b"\x7f",
        other => other.as_bytes(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn waits_for_removal_in_progress_to_release_the_supervisor() {
        let checks = std::sync::atomic::AtomicUsize::new(0);
        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            wait_until_stopped(|| async {
                checks.fetch_add(1, std::sync::atomic::Ordering::SeqCst) < 3
            }),
        )
        .await
        .unwrap();
        assert_eq!(checks.load(std::sync::atomic::Ordering::SeqCst), 4);
    }

    #[test]
    fn frame_paste_wraps_in_bracketed_markers_and_normalizes_newlines() {
        let framed = frame_paste("line one\nline two\r\nline three");
        let s = String::from_utf8(framed).unwrap();
        // The block is delimited so the TUI reads it as content and the following
        // Enter as a distinct submit.
        assert!(
            s.starts_with("\x1b[200~"),
            "missing paste-start marker: {s:?}"
        );
        assert!(s.ends_with("\x1b[201~"), "missing paste-end marker: {s:?}");
        // Every newline (both LF and CRLF) collapses to a single CR, matching xterm.js,
        // and no stray LF survives inside the block.
        assert_eq!(
            s, "\x1b[200~line one\rline two\rline three\x1b[201~",
            "newlines should normalize to a single CR"
        );
        assert!(
            !s.contains('\n'),
            "no LF should remain inside the paste block"
        );
    }

    #[test]
    fn memory_prelude_confines_the_session_to_its_named_cgroup() {
        let prelude = memory_prelude("weaver-abc123", 8);
        // Guarded on the delegated subtree, so it no-ops where none exists.
        assert!(prelude.starts_with("if [ -w /sys/fs/cgroup/agents ]; then\n"));
        // The limit lands in this session's own cgroup, in bytes.
        assert!(prelude.contains("mkdir -p '/sys/fs/cgroup/agents/weaver-abc123'"));
        assert!(prelude.contains("cap=8589934592"));
        assert!(
            prelude.contains("echo \"$cap\" > '/sys/fs/cgroup/agents/weaver-abc123/memory.max'")
        );
        // The shell moves itself in, so everything it spawns inherits the cap.
        assert!(prelude.contains("echo $$ > '/sys/fs/cgroup/agents/weaver-abc123/cgroup.procs'"));
        // The cap can't leak into swap (best-effort — see memory_prelude).
        assert!(prelude.contains("echo 0 > '/sys/fs/cgroup/agents/weaver-abc123/memory.swap.max'"));
        // A failed attempt is loud in the session terminal.
        assert!(prelude.contains("could not apply the 8g session memory limit"));
        // Newline-terminated so the launch script proper starts on its own line.
        assert!(prelude.ends_with("fi\n"));
    }

    #[test]
    fn memory_prelude_clamps_the_cap_to_host_memory() {
        let prelude = memory_prelude("weaver-abc123", 8);
        // The cap is the minimum of the configured ceiling and MemTotal,
        // printed as a plain integer so shell arithmetic accepts it...
        assert!(
            prelude.contains("awk '/^MemTotal:/ {printf \"%.0f\\n\", $2 * 1024}' /proc/meminfo")
        );
        // ...taken at run time, so an over-host ceiling is reduced, loudly.
        assert!(prelude.contains("if [ -n \"$total\" ] && [ \"$total\" -lt \"$cap\" ]"));
        assert!(prelude.contains("cap=$total"));
        assert!(prelude.contains("clamping the 8g session memory limit"));
        // An unreadable MemTotal leaves the configured ceiling alone.
        assert!(prelude.contains("[ -n \"$total\" ]"));
    }

    #[tokio::test]
    async fn memory_max_gb_reads_the_setting_and_defaults_to_8() {
        let db = weaver_core::db::connect_in_memory().await.unwrap();
        assert_eq!(memory_max_gb(&db).await, 8);
        weaver_core::config::apply(&db, &[("session.memory_max_gb".into(), Some("12".into()))])
            .await
            .unwrap();
        assert_eq!(memory_max_gb(&db).await, 12);
        weaver_core::config::apply(&db, &[("session.memory_max_gb".into(), Some("0".into()))])
            .await
            .unwrap();
        assert_eq!(memory_max_gb(&db).await, 0);
        // A stored negative (the setting validates as a signed int) clamps to
        // unlimited rather than reverting to the default.
        weaver_core::config::apply(&db, &[("session.memory_max_gb".into(), Some("-1".into()))])
            .await
            .unwrap();
        assert_eq!(memory_max_gb(&db).await, 0);
    }

    #[test]
    fn memory_prelude_saturates_an_absurd_limit_instead_of_wrapping() {
        let prelude = memory_prelude("s", u64::MAX / 2);
        assert!(prelude.contains(&format!("cap={}", u64::MAX)));
    }
}
