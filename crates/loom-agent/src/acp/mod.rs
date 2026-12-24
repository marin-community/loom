//! Loom's Agent Client Protocol client.
//!
//! For an ACP session (`protocol='acp'`) the agent is a headless adapter
//! subprocess under a detached tapestry *relay* supervisor. Loom drives it over
//! JSON-RPC 2.0, newline-delimited, spooled and replayed by the relay (see
//! `crate::backend::{new_relay_session, subscribe_relay, ...}`). One
//! [`tokio`] task per live session — a [`Session`](Task) — owns the relay
//! subscription, a JSON-RPC id map, the delta-consolidation buffers, the
//! [journal](crate::chat) writer, and a per-session [`broadcast`] the `/chat/stream`
//! SSE route tails.
//!
//! ## Journal blocks
//!
//! The task consolidates streaming chunks in memory and writes one journal block
//! per *block* boundary; live updates ride SSE only. Block `kind`s + payloads:
//!
//! - `user_message`   `{ text, by }` — a dispatched prompt, journaled once at
//!   dispatch ([`Task::start_turn`]). Adapter-streamed `user_message_chunk`s are
//!   never journaled: loom is the only prompt source, so every user chunk is an
//!   echo or a history replay (`session/load`, post-`/compact` context replay)
//!   and journaling it would duplicate the transcript.
//! - `agent_message`  `{ text }` — a whole consolidated agent message.
//! - `thought`        `{ text, ms }` — a whole consolidated reasoning passage.
//! - `tool_call`      `{ tool_call_id, title, name, input, tool_kind, status,
//!   content, locations }`
//!   — written once at terminal status; live state rides `tool` SSE.
//! - `plan`           `{ entries: [{content, status}] }`.
//! - `permission_request` `{ request_id, tool_call_id, title, options, outcome }`
//!   — inserted with any automatic outcome. Open requests are updated in place
//!   when answered.
//! - `mode_change`    `{ mode_id, by }`.
//! - `usage`          `{ used, size, cost? }` (or an internal null marker at a
//!   provider boundary).
//! - `turn_end`       `{ stop_reason }`.
//! - `handoff`        `{ from, to, model, effort, prompt_version,
//!   summary_status, summary_model, summary, through_turn, through_seq }` — the
//!   provider boundary and best-effort digest provenance that replace the
//!   synthetic bootstrap prompt in the visible journal.
//!
//! ## Acking
//!
//! Every agent→client frame carries a spool seq. The task acks a frame only after
//! the sqlite write for any block that frame *completed* has committed: the ack
//! watermark is held back to just before the earliest frame still feeding an open
//! consolidation buffer, a live tool call, or an unanswered permission request
//! (block-boundary acking). Journal writes are idempotent (conflicts ignored on
//! `(session_id, turn, seq)`, plus upstream-id guards for tool calls and turn
//! ends), so a replay after a loom restart re-ingests without duplicating.

mod images;
pub mod probe;
pub(crate) mod relay;
mod wire;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::future::Future;
use std::pin::Pin;
use tokio::sync::{broadcast, mpsc, oneshot};

use agent_client_protocol::v1::{ConnectionTo, Dispatch, Responder, ResponseRouter};
use agent_client_protocol::UntypedMessage;

use crate::chat::{self, kind, ChatBlockView, PermissionAuthor};
use crate::db::{now_iso, Db};
use crate::session;
use crate::Ctx;
use weaver_api::{AcpCost, AcpUsage};
use weaver_core::tags;
use wire::{
    method, PermissionOption, RequestPermissionParams, SessionNotification, SessionUpdate,
    ToolCall, ToolCallContent, ToolCallLocation,
};

/// Persisting the relay cursor on every streaming delta would turn a restart
/// replay into thousands of SQLite writes; this bounds the duplicate replay
/// while letting catch-up run at spool speed.
const ACK_FLUSH_INTERVAL: Duration = Duration::from_millis(250);

/// How often a live ACP session restamps `last_activity_at`, throttled so a
/// chatty adapter doesn't turn every delta into a write.
const ACTIVITY_TOUCH_INTERVAL: Duration = Duration::from_secs(30);

/// Setup requests retry this many times when the adapter reports that its
/// location plugins are still activating.
const SETUP_READINESS_RETRIES: u32 = 2;

/// Base backoff between setup readiness retries, multiplied by the attempt.
const SETUP_READINESS_BACKOFF: Duration = Duration::from_millis(500);

/// How long a cancelled turn waits for the adapter's prompt response before
/// Loom settles the turn locally. Matches opencode's cancel-drain budget.
const CANCEL_SETTLE_TIMEOUT: Duration = Duration::from_secs(5);

/// How long a launch goal turn runs before automatic delivery may interrupt
/// it; the same delay a normal-urgency input waits for a turn boundary.
const GOAL_TURN_GRACE: Duration = crate::conversation_inbox::NORMAL_INTERRUPT_DELAY;

/// Whether an adapter's setup error is the transient "not ready yet" class.
/// A builtin consults its harness descriptor; a custom adapter command may
/// still be the claude adapter under an operator's name, so its setup-error
/// class applies as the fallback.
fn retryable_setup_error(harness: &str, error_text: &str) -> bool {
    match crate::harnesses::for_kind_str(harness) {
        Some(harness) => harness.retryable_setup_error(error_text),
        None => crate::harnesses::for_kind(crate::agent_kind::BuiltinAgentKind::Claude)
            .retryable_setup_error(error_text),
    }
}

// ---------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------

/// How to open the ACP session at [`start`]: a fresh `session/new`, or a
/// `session/load` replay of an existing agent session id.
#[derive(Debug, Clone)]
pub enum NewOrLoad {
    /// A fresh session in `cwd`; `meta` is the optional `_meta` object for
    /// adapter options (e.g. `{"claudeCode":{"options":{...}}}`).
    New { cwd: PathBuf, meta: Option<Value> },
    /// Reopen the agent's existing on-disk session by id (`session/load`).
    Load {
        acp_session_id: String,
        /// Adapter options are restated when a new adapter process resumes the
        /// provider session. Restricted sessions rely on this to preserve the
        /// stamped settings and tool boundary across server restarts.
        meta: Option<Value>,
    },
}

/// Everything [`start`] needs to bring an ACP session up.
#[derive(Debug, Clone)]
pub struct AcpLaunch {
    /// The shell command the relay runs to launch the adapter over stdio.
    pub adapter_cmd: String,
    /// The relay child's working directory.
    pub cwd: PathBuf,
    /// Out-of-band environment for the adapter process (delivered over the
    /// supervisor, never on argv).
    pub env: Vec<(String, String)>,
    pub env_clear: bool,
    /// Provider-neutral ACP v1 stdio MCP server descriptors.
    pub mcp_servers: Vec<Value>,
    /// Operator-approved writable directories outside the session workspace.
    pub additional_directories: Vec<String>,
    /// Open a fresh session or reload an existing one.
    pub new_or_load: NewOrLoad,
    /// The initial permission posture (`bypassPermissions`, `acceptEdits`,
    /// `default`, `plan`), applied via `session/set_mode` after setup. `None`
    /// leaves the adapter's default mode.
    pub mode: Option<String>,
    /// Resolved launch selector to reconcile with the adapter's live config
    /// controls. Some adapters pass this to the underlying runtime before
    /// constructing their ACP `configOptions`, so the model can be correct
    /// while the advertised picker still shows its own default.
    pub initial_model: Option<String>,
    /// The matching reasoning-effort selector, when the launch pinned one.
    pub initial_effort: Option<String>,
    /// Canonical fast selector (`true` / `false`). Empty leaves the adapter's default.
    pub initial_fast: Option<String>,
    /// Builtin harness id, so a launch can write the observed options back
    /// into the catalogue. Empty for a custom adapter.
    pub harness: String,
    /// The session's goal, sent as the first `session/prompt` (journaled as the
    /// first `user_message`). `None` waits for the first REST prompt.
    pub goal: Option<String>,
    /// Maximum time to wait for one ACP setup response. Kept on the launch so
    /// integration tests can exercise a silent adapter without a 30-second wait.
    pub setup_timeout: Duration,
}

const ONE_SHOT_INPUT_MAX_BYTES: usize = 128 * 1024;
const ONE_SHOT_OUTPUT_MAX_BYTES: usize = 32 * 1024;

/// A completed prompt from a transient ACP session. `model` is the exact
/// adapter-advertised value used for the prompt, when the adapter exposes one.
#[derive(Debug)]
pub struct AcpPromptOutput {
    pub text: String,
    pub model: Option<String>,
}

/// How a transient prompt chooses the model from the adapter's live ACP
/// configuration. API callers request one exact advertised value; handoff
/// summarization instead searches for the first economy-class name.
pub enum AcpPromptModel<'a> {
    Default,
    Exact(&'a str),
    FirstContaining(&'a [&'a str]),
}

/// Exact effort is part of the public one-shot contract; handoff merely prefers
/// low effort because some otherwise-valid economy models expose no effort
/// control.
pub enum AcpPromptEffort<'a> {
    Default,
    Exact(&'a str),
    Prefer(&'a str),
}

#[derive(Debug)]
pub enum LaunchValidationError {
    Validation(anyhow::Error),
    Relay {
        error: anyhow::Error,
        validation: Option<anyhow::Error>,
    },
}

impl std::fmt::Display for LaunchValidationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Validation(error) => write!(f, "{error:#}"),
            Self::Relay { validation, .. } => {
                f.write_str("ACP validation relay failed")?;
                if let Some(validation) = validation {
                    write!(f, "; ACP validation also failed: {validation:#}")?;
                }
                Ok(())
            }
        }
    }
}

impl std::error::Error for LaunchValidationError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Validation(error) | Self::Relay { error, .. } => Some(error.as_ref()),
        }
    }
}

fn finish_launch_validation(
    validation: Result<()>,
    cleanup: Result<()>,
) -> std::result::Result<(), LaunchValidationError> {
    match (validation, cleanup) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(error), Ok(())) => Err(LaunchValidationError::Validation(error)),
        (validation, Err(error)) => Err(LaunchValidationError::Relay {
            error: error.context("cleaning up ACP validation relay"),
            validation: validation.err(),
        }),
    }
}

/// Open and configure a disposable ACP session without sending a prompt.
///
/// Validates the model/effort/mode selectors against the real adapter
/// handshake, since entitlements aren't reliably known from static metadata.
/// The detached relay is always removed before returning.
pub async fn validate_launch(
    db: &Db,
    transient_sessions: &crate::backend::TransientSessionRegistry,
    launch: AcpLaunch,
    timeout: Duration,
) -> std::result::Result<(), LaunchValidationError> {
    if !matches!(launch.new_or_load, NewOrLoad::New { .. }) {
        return Err(LaunchValidationError::Validation(anyhow!(
            "ACP launch validation requires a fresh session"
        )));
    }

    let relay_name = format!(
        "{}{:016x}",
        crate::backend::TRANSIENT_SESSION_PREFIX,
        rand::random::<u64>()
    );
    let _relay_lease = transient_sessions.lease(&relay_name);
    let env: Vec<(&str, &str)> = launch
        .env
        .iter()
        .map(|(name, value)| (name.as_str(), value.as_str()))
        .collect();
    crate::backend::new_relay_session(
        &relay_name,
        &launch.adapter_cmd,
        &env,
        launch.env_clear,
        &launch.cwd,
        crate::backend::memory_max_gb(db).await,
    )
    .await
    .map_err(|error| LaunchValidationError::Relay {
        error: error.context("starting ACP validation relay"),
        validation: None,
    })?;

    let operation = async {
        let stream = crate::backend::subscribe_relay(&relay_name, 0).await?;
        run_transient(stream, |cx, _output| {
            let launch = launch.clone();
            async move { validate_session(&cx, &launch).await }
        })
        .await
    };
    let result = match tokio::time::timeout(timeout, operation).await {
        Ok(result) => result,
        Err(_) => Err(anyhow!("timed out validating ACP launch after {timeout:?}")),
    };
    let cleanup = crate::backend::kill_session_and_wait(&relay_name).await;
    finish_launch_validation(result, cleanup)
}

/// Run one isolated prompt through an ordinary ACP adapter launch. Model and
/// effort are selected through the adapter's live `configOptions`, never a
/// provider CLI. The relay and provider session are transient and always torn
/// down, so nothing here leaks into the session that follows.
pub async fn prompt_once(
    db: &Db,
    transient_sessions: &crate::backend::TransientSessionRegistry,
    launch: AcpLaunch,
    prompt: &str,
    model: AcpPromptModel<'_>,
    effort: AcpPromptEffort<'_>,
    timeout: Duration,
) -> Result<Option<AcpPromptOutput>> {
    if prompt.len() > ONE_SHOT_INPUT_MAX_BYTES {
        return Ok(None);
    }
    if !matches!(launch.new_or_load, NewOrLoad::New { .. }) {
        bail!("one-shot ACP prompts require a fresh session");
    }

    let relay_name = format!(
        "{}{:016x}",
        crate::backend::TRANSIENT_SESSION_PREFIX,
        rand::random::<u64>()
    );
    // No database row, so the lease keeps the periodic reconciler from
    // treating this in-flight prompt as crash debris; dropping it after
    // cleanup makes a crashed relay reclaimable on restart.
    let _relay_lease = transient_sessions.lease(&relay_name);
    let env: Vec<(&str, &str)> = launch
        .env
        .iter()
        .map(|(name, value)| (name.as_str(), value.as_str()))
        .collect();
    crate::backend::new_relay_session(
        &relay_name,
        &launch.adapter_cmd,
        &env,
        launch.env_clear,
        &launch.cwd,
        crate::backend::memory_max_gb(db).await,
    )
    .await?;

    let operation = async {
        let stream = crate::backend::subscribe_relay(&relay_name, 0).await?;
        run_transient(stream, |cx, output| {
            let launch = launch.clone();
            let prompt = prompt.to_string();
            async move { run_prompt(&cx, &launch, &prompt, model, effort, output).await }
        })
        .await
    };
    let result = match tokio::time::timeout(timeout, operation).await {
        Ok(result) => result,
        Err(_) => Err(anyhow!(
            "timed out waiting for transient ACP prompt after {timeout:?}"
        )),
    };
    let cleanup = crate::backend::kill_session_and_wait(&relay_name).await;
    match (result, cleanup) {
        (Ok(output), Ok(())) => Ok(output),
        (Err(error), Ok(())) => Err(error),
        (Ok(_), Err(cleanup)) => Err(cleanup.context("cleaning up transient ACP prompt relay")),
        (Err(error), Err(cleanup)) => Err(anyhow!(
            "{error}; failed to clean up transient ACP prompt relay: {cleanup}"
        )),
    }
}

fn validate_mcp_capabilities(
    launch: &AcpLaunch,
    capabilities: &wire::AgentCapabilities,
) -> Result<()> {
    let needs_http = launch
        .mcp_servers
        .iter()
        .any(|server| server["type"] == "http");
    if needs_http && !capabilities.mcp_capabilities.http {
        bail!("the ACP agent does not advertise remote HTTP MCP support");
    }
    Ok(())
}

/// Agent prose a one-shot prompt has collected so far, filled by the
/// connection's dispatch handler and read once the prompt settles.
#[derive(Default)]
struct TransientOutput {
    text: String,
    oversized: bool,
}

/// One transient relay session driven through the `agent-client-protocol`
/// crate: [`relay::bridge`] maps the relay onto the crate's line transport,
/// and the dispatch handler cancels permission requests, names other agent
/// requests unsupported, and collects agent prose into the shared output.
///
/// Frames are acked as their handler completes: a transient session never
/// re-attaches, so there is no journal to hold acks back for.
async fn run_transient<T, F, Fut>(stream: tapestry::RelayStream, body: F) -> Result<T>
where
    F: FnOnce(ConnectionTo<agent_client_protocol::Agent>, Arc<Mutex<TransientOutput>>) -> Fut,
    Fut: Future<Output = Result<T>> + Send,
    T: Send,
{
    let (bridge, transport, driver) = relay::bridge(stream);
    let seqs = bridge.seqs.clone();
    let output = Arc::new(Mutex::new(TransientOutput::default()));
    let handler_output = output.clone();
    weaver_core::spawn_boxed(Box::pin(driver.run()));
    let (result_tx, result_rx) = oneshot::channel::<Result<T>>();
    let connected = agent_client_protocol::Client
        .v1()
        .name("loom")
        .on_receive_dispatch(
            async move |dispatch: Dispatch<UntypedMessage, UntypedMessage>, _cx| {
                let outcome: Result<(), agent_client_protocol::Error> = match dispatch {
                    Dispatch::Request(request, responder) => {
                        // A transient prompt surfaces permission requests to
                        // nobody: cancel rather than reply with a shapeless
                        // empty result, and name any other request
                        // unsupported. The payload rides wire's pinned
                        // nested shape: a strict adapter deserializes the
                        // response as RequestPermissionResponse.
                        if request.method == method::SESSION_REQUEST_PERMISSION {
                            responder.respond(wire::permission_cancelled())
                        } else {
                            responder.respond_with_error(
                                agent_client_protocol::Error::method_not_found(),
                            )
                        }
                    }
                    Dispatch::Notification(notification) => {
                        collect_agent_text(&handler_output, notification);
                        Ok(())
                    }
                    Dispatch::Response(result, router) => router.route_with_result(result),
                };
                if let Some(seq) = seqs.pop() {
                    let _ = bridge.ack(seq);
                }
                outcome
            },
            agent_client_protocol::on_receive_dispatch!(),
        )
        .connect_with(transport, move |cx| {
            let run = body(cx, output);
            async move {
                // The body's own error carries the anyhow context chain the
                // caller reports; hand it out intact and let the connection
                // wind down cleanly rather than routing it through the
                // transport error type, which flattens it.
                let _ = result_tx.send(run.await);
                Ok::<(), agent_client_protocol::Error>(())
            }
        })
        .await;
    match result_rx.await {
        Ok(result) => result,
        // The channel only drops without a result when the connection died
        // before the body finished; surface the transport-level cause.
        Err(_) => match connected {
            Err(error) => Err(anyhow!("transient ACP session failed: {error}")),
            Ok(()) => Err(anyhow!("transient ACP session ended before it finished")),
        },
    }
}

/// Append one `session/update` notification's agent prose to the output.
fn collect_agent_text(
    output: &Mutex<TransientOutput>,
    notification: agent_client_protocol::UntypedMessage,
) {
    if notification.method != method::SESSION_UPDATE {
        return;
    }
    let Ok(update) =
        serde_json::from_value::<wire::SessionNotification>(notification.params.clone())
    else {
        return;
    };
    if let wire::SessionUpdate::AgentMessageChunk { content } = update.update {
        let Some(text) = content.text() else {
            return;
        };
        let mut output = output.lock().unwrap();
        if output.text.len() + text.len() <= ONE_SHOT_OUTPUT_MAX_BYTES {
            output.text.push_str(text);
        } else {
            output.oversized = true;
        }
    }
}

/// Send one request and await its response. `timeout` bounds the wait; `None`
/// defers to the caller's overall budget.
async fn acp_request(
    cx: &ConnectionTo<agent_client_protocol::Agent>,
    method_name: &str,
    params: Value,
    timeout: Option<Duration>,
) -> Result<Value> {
    let sent = cx
        .send_request::<UntypedMessage>(UntypedMessage::new(method_name, params)?)
        .block_task();
    let result = match timeout {
        Some(timeout) => match tokio::time::timeout(timeout, sent).await {
            Ok(result) => result,
            Err(_) => bail!("timed out waiting for ACP {method_name} after {timeout:?}"),
        },
        None => sent.await,
    };
    result.with_context(|| format!("ACP {method_name} failed"))
}

/// Initialize the adapter and open a fresh session. `validate` only runs for a
/// fresh session (asserted by its callers).
async fn open_new_session(
    cx: &ConnectionTo<agent_client_protocol::Agent>,
    launch: &AcpLaunch,
) -> Result<wire::NewSessionResult> {
    let initialized = acp_request(
        cx,
        method::INITIALIZE,
        wire::initialize_params(&launch.harness),
        Some(launch.setup_timeout),
    )
    .await?;
    let initialized: wire::InitializeResult =
        serde_json::from_value(initialized).context("invalid ACP initialize response")?;
    validate_mcp_capabilities(launch, &initialized.agent_capabilities)?;
    let (cwd, meta) = match &launch.new_or_load {
        NewOrLoad::New { cwd, meta } => (cwd, meta.as_ref()),
        NewOrLoad::Load { .. } => bail!("transient ACP operation requires a fresh session"),
    };
    let opened = acp_request(
        cx,
        method::SESSION_NEW,
        wire::new_session_params(
            &cwd.to_string_lossy(),
            &launch.mcp_servers,
            &launch.additional_directories,
            meta,
        ),
        Some(launch.setup_timeout),
    )
    .await?;
    let opened: wire::NewSessionResult =
        serde_json::from_value(opened).context("invalid ACP session/new response")?;
    Ok(opened)
}

async fn set_config_option(
    cx: &ConnectionTo<agent_client_protocol::Agent>,
    session_id: &str,
    id: &str,
    raw: Value,
    timeout: Duration,
) -> Result<Vec<Value>> {
    let result = acp_request(
        cx,
        method::SESSION_SET_CONFIG_OPTION,
        wire::set_config_option_params(session_id, id, raw),
        Some(timeout),
    )
    .await?;
    let result: wire::SetConfigOptionResult =
        serde_json::from_value(result).context("invalid ACP session/set_config_option response")?;
    Ok(result.config_options)
}

/// Validate a launch's model/effort/mode selectors against the real adapter
/// handshake, since entitlements aren't reliably known from static metadata.
async fn validate_session(
    cx: &ConnectionTo<agent_client_protocol::Agent>,
    launch: &AcpLaunch,
) -> Result<()> {
    let opened = open_new_session(cx, launch).await?;
    let mut options = opened.config_options.unwrap_or_default();
    let session_id = opened.session_id.clone();

    for (kind, desired) in launch_config_steps(launch) {
        let Some(selector) = launch_selector(kind) else {
            continue;
        };
        let Some(desired) = launch_config_value(launch, &options, selector, desired) else {
            continue;
        };
        let Some(matched) = crate::catalog::selectors::find(&options, selector) else {
            // Some adapters apply launch selectors out of band and do not
            // advertise a matching ACP control. session/new is authoritative
            // for those runtimes, just as it is during the durable handshake.
            continue;
        };
        if matched.current.as_deref() == Some(desired.as_str()) {
            continue;
        }
        let Some(raw) = crate::catalog::selectors::raw_value(&options, selector, &desired) else {
            bail!(
                "launch {kind} '{desired}' is not an available value{}",
                advertised_suffix(&options, &matched.id, kind)
            );
        };
        options = set_config_option(cx, &session_id, &matched.id, raw, launch.setup_timeout)
            .await
            .with_context(|| {
                format!(
                    "failed to select launch {kind} '{desired}'{}",
                    advertised_suffix(&options, &matched.id, kind)
                )
            })?;
    }

    let available = opened
        .modes
        .as_ref()
        .map(|modes| mode_ids(&modes.available_modes))
        .unwrap_or_default();
    if let Some(mode) = advertised_launch_mode(launch, &available) {
        if !available.is_empty() && !available.iter().any(|candidate| candidate == mode) {
            bail!(
                "launch mode '{mode}' is not available (available modes: {})",
                available.join(", ")
            );
        }
        acp_request(
            cx,
            method::SESSION_SET_MODE,
            wire::set_mode_params(&session_id, mode),
            Some(launch.setup_timeout),
        )
        .await
        .with_context(|| format!("failed to select launch mode '{mode}'"))?;
    }
    Ok(())
}

/// Run one isolated prompt to completion. Model and effort are selected
/// through the adapter's live `configOptions`, never a provider CLI.
async fn run_prompt(
    cx: &ConnectionTo<agent_client_protocol::Agent>,
    launch: &AcpLaunch,
    prompt: &str,
    model: AcpPromptModel<'_>,
    effort: AcpPromptEffort<'_>,
    output: Arc<Mutex<TransientOutput>>,
) -> Result<Option<AcpPromptOutput>> {
    let opened = open_new_session(cx, launch).await?;
    let session_id = opened.session_id.clone();
    let mut options = opened.config_options.unwrap_or_default();

    let model = match model {
        AcpPromptModel::Default => crate::catalog::selectors::current_model(&options),
        AcpPromptModel::Exact(value) => {
            let Some((model_config, model)) =
                preferred_config_value(&options, "model", &[value], false)
            else {
                return Ok(None);
            };
            options = set_config_option(
                cx,
                &session_id,
                &model_config,
                Value::String(model.clone()),
                launch.setup_timeout,
            )
            .await?;
            Some(model)
        }
        AcpPromptModel::FirstContaining(preferences) => {
            let Some((model_config, model)) =
                preferred_config_value(&options, "model", preferences, true)
            else {
                return Ok(None);
            };
            options = set_config_option(
                cx,
                &session_id,
                &model_config,
                Value::String(model.clone()),
                launch.setup_timeout,
            )
            .await?;
            Some(model)
        }
    };
    match effort {
        AcpPromptEffort::Default => {}
        AcpPromptEffort::Exact(value) => {
            let Some((effort_config, effort)) =
                preferred_config_value(&options, "effort", &[value], false)
            else {
                return Ok(None);
            };
            set_config_option(
                cx,
                &session_id,
                &effort_config,
                Value::String(effort),
                launch.setup_timeout,
            )
            .await?;
        }
        AcpPromptEffort::Prefer(value) => {
            if let Some((effort_config, effort)) =
                preferred_config_value(&options, "effort", &[value], false)
            {
                set_config_option(
                    cx,
                    &session_id,
                    &effort_config,
                    Value::String(effort),
                    launch.setup_timeout,
                )
                .await?;
            }
        }
    }
    if let Some(mode) = opened
        .modes
        .as_ref()
        .and_then(|modes| preferred_mode(&modes.available_modes))
    {
        acp_request(
            cx,
            method::SESSION_SET_MODE,
            wire::set_mode_params(&session_id, &mode),
            Some(launch.setup_timeout),
        )
        .await?;
    } else if let Some((mode_config, mode)) =
        preferred_config_value(&options, "mode", &["plan", "read-only"], false)
    {
        set_config_option(
            cx,
            &session_id,
            &mode_config,
            Value::String(mode),
            launch.setup_timeout,
        )
        .await?;
    }

    {
        let mut buffer = output.lock().unwrap();
        buffer.text.clear();
        buffer.oversized = false;
    }
    let result = acp_request(
        cx,
        method::SESSION_PROMPT,
        wire::prompt_params(&session_id, prompt, &[]),
        None,
    )
    .await?;
    let result: wire::PromptResult =
        serde_json::from_value(result).context("invalid ACP session/prompt response")?;
    let (text, oversized) = {
        let buffer = output.lock().unwrap();
        (buffer.text.clone(), buffer.oversized)
    };
    if result.stop_reason == "cancelled" || oversized {
        return Ok(None);
    }
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }
    Ok(Some(AcpPromptOutput {
        text: text.to_string(),
        model,
    }))
}

/// The parenthetical the launch error uses when the adapter listed choices.
fn advertised_suffix(options: &[Value], id: &str, kind: &str) -> String {
    let Some(values) = options.iter().find_map(|option| {
        (option.get("id").and_then(Value::as_str) == Some(id)).then(|| {
            option
                .get("options")
                .and_then(Value::as_array)
                .map(|entries| {
                    entries
                        .iter()
                        .filter_map(|choice| choice.get("value").and_then(Value::as_str))
                        .map(str::to_string)
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default()
        })
    }) else {
        return String::new();
    };
    if values.is_empty() {
        String::new()
    } else {
        format!(" (advertised {kind}s: {})", values.join(", "))
    }
}

fn launch_selector(kind: &str) -> Option<crate::catalog::selectors::Selector> {
    match kind {
        "model" => Some(crate::catalog::selectors::Selector::Model),
        "effort" => Some(crate::catalog::selectors::Selector::Effort),
        "fast" => Some(crate::catalog::selectors::Selector::Fast),
        _ => None,
    }
}

fn launch_config_steps(launch: &AcpLaunch) -> Vec<(&'static str, String)> {
    let trimmed = |value: Option<&str>| {
        value
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    };
    let mut steps = Vec::new();
    if let Some(model) = trimmed(launch.initial_model.as_deref()) {
        steps.push(("model", model));
    }
    if let Some(effort) = trimmed(launch.initial_effort.as_deref()) {
        steps.push(("effort", effort));
    }
    if let Some(fast) = trimmed(launch.initial_fast.as_deref()) {
        steps.push(("fast", fast));
    }
    steps
}

fn launch_config_value(
    launch: &AcpLaunch,
    options: &[Value],
    selector: crate::catalog::selectors::Selector,
    desired: String,
) -> Option<String> {
    match crate::harnesses::for_kind_str(&launch.harness) {
        Some(harness) => harness.launch_config_value(
            launch.initial_model.as_deref(),
            launch.initial_effort.as_deref(),
            selector,
            &desired,
            options,
        ),
        // A custom adapter takes launch selectors as written.
        None => Some(desired),
    }
}

fn advertised_launch_mode<'a>(launch: &'a AcpLaunch, available: &[String]) -> Option<&'a str> {
    match crate::harnesses::for_kind_str(&launch.harness) {
        Some(harness) => harness.advertised_launch_mode(launch.mode.as_deref()?, available),
        // A custom adapter's mode namespace is its own: pass the id through.
        None => {
            let mode = launch.mode.as_deref()?.trim();
            (!mode.is_empty()).then_some(mode)
        }
    }
}

fn mode_ids(modes: &[Value]) -> Vec<String> {
    modes
        .iter()
        .filter_map(|mode| mode.get("id").and_then(Value::as_str).map(str::to_string))
        .collect()
}

fn preferred_config_value(
    config_options: &[Value],
    kind: &str,
    preferences: &[&str],
    allow_contains: bool,
) -> Option<(String, String)> {
    let selector = match kind {
        "model" => crate::catalog::selectors::Selector::Model,
        "effort" => crate::catalog::selectors::Selector::Effort,
        "mode" => crate::catalog::selectors::Selector::Mode,
        _ => return None,
    };
    let option = config_options
        .iter()
        .find(|option| crate::catalog::selectors::classify(option) == Some(selector))?;
    let id = option.get("id")?.as_str()?.to_string();
    let values = option
        .get("options")
        .and_then(Value::as_array)?
        .iter()
        .filter_map(|choice| choice.get("value").and_then(Value::as_str))
        .collect::<Vec<_>>();
    for preference in preferences {
        if let Some(value) = values
            .iter()
            .find(|value| value.eq_ignore_ascii_case(preference))
        {
            return Some((id, (*value).to_string()));
        }
    }
    if allow_contains {
        for preference in preferences {
            let preference = preference.to_ascii_lowercase();
            if let Some(value) = values
                .iter()
                .find(|value| value.to_ascii_lowercase().contains(&preference))
            {
                return Some((id, (*value).to_string()));
            }
        }
    }
    None
}

fn preferred_mode(modes: &[Value]) -> Option<String> {
    ["plan", "read-only"].into_iter().find_map(|preferred| {
        modes
            .iter()
            .filter_map(|mode| mode.get("id").and_then(Value::as_str))
            .find(|id| *id == preferred)
            .map(str::to_string)
    })
}

/// Whether a prompt was queued or started, plus the turn it belongs to.
#[derive(Debug, Clone)]
pub struct PromptAck {
    pub queued: bool,
    pub turn: Option<i64>,
}

// ---------------------------------------------------------------------------
// Connection frames
//
// The crate's event loop dispatches every incoming message through one
// handler; that handler forwards each one to the task over the frames channel
// and waits for the task's `done` signal, so the task still processes frames
// strictly one at a time — the same serial ordering the relay-pump loop had.
// ---------------------------------------------------------------------------

/// One accepted message, waiting for the task to process it.
struct Frame {
    seq: u64,
    message: FrameMessage,
    done: oneshot::Sender<()>,
}

enum FrameMessage {
    /// An agent→client request. Only permission requests reach the task;
    /// anything else is answered `method not found` in the handler.
    Request {
        id: Value,
        params: Value,
        responder: Responder<Value>,
    },
    Notification {
        method: String,
        params: Value,
    },
    /// A response to one of this connection's requests, or — replayed from a
    /// previous process — to a request the bridge diverted. A live response
    /// carries the router that wakes its awaiter; the raw result keeps the
    /// peer's error verbatim (harnesses classify setup failures by markers
    /// in its `data`).
    Response {
        id: Value,
        raw: Result<Value, agent_client_protocol::Error>,
        router: Option<ResponseRouter<Value>>,
    },
    /// The bridge's end-of-stream sentinel: the last frame the pipeline can
    /// deliver. Reaching it proves every preceding frame's journal handling
    /// completed, so the task may end itself without losing trailing frames.
    Ended,
}

/// A response held until its turn settles (steering/queueing deferrals). Its
/// awaiter was already routed by the time it is deferred, so only the
/// result/error pair travels.
#[derive(Clone)]
struct DeferredResponse {
    result: Option<Value>,
    error: Option<Value>,
}

impl DeferredResponse {
    /// The `(result, error)` pair the turn-boundary code consumes.
    fn split(&self) -> (Option<Value>, Option<Value>) {
        (self.result.clone(), self.error.clone())
    }
}

/// The error object the old wire frames carried, for messages that report one.
fn acp_error_value(error: &agent_client_protocol::Error) -> Value {
    let mut value = json!({ "code": error.code, "message": error.message });
    // Harnesses classify setup failures by markers that travel in `data`
    // (e.g. Claude's `ServiceUnavailableError`), so it must round-trip.
    if let Some(data) = &error.data {
        value["data"] = data.clone();
    }
    value
}

/// A response awaiter held until its frame is processed, so the peer never
/// sees a spurious cancellation for a request whose handling continues.
type Awaiter = Pin<Box<dyn Future<Output = Result<Value, agent_client_protocol::Error>> + Send>>;

/// A request reserved but not yet published.
type Prepared = agent_client_protocol::v1::PreparedRequest<Value>;

/// The outcome of answering a permission request over the HTTP API.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PermAnswer {
    /// Answered — the JSON-RPC response was sent and the block resolved.
    Ok,
    /// No permission request with that id (404).
    NotFound,
    /// The request was already resolved (409).
    AlreadyResolved,
}

/// One SSE event the `/chat/stream` route emits: an event name (`block`, `delta`,
/// `tool`, `turn`, `queue`, `metadata`) and its JSON data.
#[derive(Debug, Clone, Serialize)]
pub struct SseEvent {
    pub event: String,
    pub data: Value,
}

/// The live buffers and the broadcast tail captured at the same task boundary.
pub struct AcpSubscription {
    pub snapshot: SseEvent,
    pub events: broadcast::Receiver<SseEvent>,
}

/// Agent-owned controls for the conversation composer, kept as ACP-shaped
/// JSON: command inputs and config options are open-ended, so loom forwards
/// fields it doesn't render instead of dropping them.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct AcpMetadata {
    pub commands: Vec<Value>,
    pub config_options: Vec<Value>,
    pub modes: Vec<Value>,
    /// Whether this adapter advertises injected live-turn input.
    pub steering_supported: bool,
    /// Native prompt queueing avoids Claude's preemptive steering priority.
    pub prompt_queueing_supported: bool,
}

/// A live session's handle, held in the [`AcpRegistry`]: send commands to its
/// task and subscribe to its SSE stream.
#[derive(Clone)]
pub struct AcpHandle {
    cmd_tx: mpsc::Sender<Command>,
    events_tx: broadcast::Sender<SseEvent>,
    metadata: Arc<Mutex<AcpMetadata>>,
}

impl AcpHandle {
    /// Subscribe to the session's SSE broadcast.
    pub fn subscribe(&self) -> broadcast::Receiver<SseEvent> {
        self.events_tx.subscribe()
    }

    pub async fn subscribe_with_snapshot(&self) -> Result<AcpSubscription> {
        let (reply, response) = oneshot::channel();
        self.cmd_tx.send(Command::Subscribe { reply }).await?;
        Ok(response.await?)
    }

    /// Snapshot the latest agent-owned composer metadata. The `/chat` snapshot
    /// carries this before the browser tails updates over SSE.
    pub fn metadata(&self) -> AcpMetadata {
        self.metadata.lock().unwrap().clone()
    }

    /// Send a user message: prompt when idle, otherwise use the adapter's
    /// native queue or steering. Input still in Loom's queue interrupts after
    /// the normal delay; agent-owned input is never cancelled and replayed.
    pub async fn prompt(
        &self,
        text: String,
        by: Option<String>,
        resources: Vec<Value>,
    ) -> Result<PromptAck> {
        self.send_prompt(text, by, PromptDelivery::Queue, resources)
            .await
    }

    /// Deliver immediate input by cancelling a live turn and starting the
    /// message normally. A live `/compact` is allowed to finish; the message is
    /// queued for its next turn instead.
    pub async fn stop_and_send(
        &self,
        text: String,
        by: Option<String>,
        resources: Vec<Value>,
    ) -> Result<PromptAck> {
        self.send_prompt(text, by, PromptDelivery::StopAndSend, resources)
            .await
    }

    async fn send_prompt(
        &self,
        text: String,
        by: Option<String>,
        delivery: PromptDelivery,
        resources: Vec<Value>,
    ) -> Result<PromptAck> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(Command::Prompt {
                text,
                by,
                delivery,
                resources,
                reply: tx,
            })
            .await
            .map_err(|_| anyhow!("acp task is gone"))?;
        rx.await
            .map_err(|_| anyhow!("acp task dropped the reply"))?
    }

    /// Send a queued input now, cancelling a live turn first when necessary.
    /// The task reads the queue itself so the browser
    /// cannot accidentally send stale or partial text.
    /// A delivery key selects one input; otherwise the oldest input is sent.
    pub async fn force_pending(&self, delivery_key: Option<String>) -> Result<PromptAck> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(Command::ForcePending {
                delivery_key,
                reply: tx,
            })
            .await
            .map_err(|_| anyhow!("acp task is gone"))?;
        rx.await
            .map_err(|_| anyhow!("acp task dropped the reply"))?
    }

    /// Notice immutable submitted feedback in the protected conversation inbox.
    /// Starts it immediately unless Stop has paused automatic work or another
    /// submitted review already owns the live turn. Other queued inputs remain intact.
    pub async fn notify_pending(&self) -> Result<PromptAck> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(Command::NotifyPending { reply: tx })
            .await
            .map_err(|_| anyhow!("acp task is gone"))?;
        rx.await
            .map_err(|_| anyhow!("acp task dropped the reply"))?
    }

    /// Wake session updates, interrupting ordinary work when delivery is due.
    /// An explicit human Stop still holds automatic delivery.
    pub async fn notify_queue(&self) -> Result<PromptAck> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(Command::NotifyQueue { reply: tx })
            .await
            .map_err(|_| anyhow!("acp task is gone"))?;
        rx.await
            .map_err(|_| anyhow!("acp task dropped the reply"))?
    }

    /// Atomically retract an editable queued input. This runs on
    /// the ACP task so a turn boundary cannot dispatch the same text while the
    /// browser is moving it back into the composer.
    pub async fn retract_pending(&self, delivery_key: Option<String>) -> Result<String> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(Command::RetractPending {
                delivery_key,
                reply: tx,
            })
            .await
            .map_err(|_| anyhow!("acp task is gone"))?;
        rx.await
            .map_err(|_| anyhow!("acp task dropped the reply"))?
    }

    /// Cancel one queued input's automatic interruption deadline so it waits
    /// for the turn boundary instead. Runs on the ACP task, serialized with
    /// turn-boundary dispatch like `retract_pending`.
    pub async fn defer_pending(&self, delivery_key: String) -> Result<()> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(Command::DeferPending {
                delivery_key,
                reply: tx,
            })
            .await
            .map_err(|_| anyhow!("acp task is gone"))?;
        rx.await
            .map_err(|_| anyhow!("acp task dropped the reply"))?
    }

    /// Interrupt the in-flight turn (`session/cancel`).
    pub async fn cancel(&self) -> Result<()> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(Command::Cancel { reply: tx })
            .await
            .map_err(|_| anyhow!("acp task is gone"))?;
        rx.await
            .map_err(|_| anyhow!("acp task dropped the reply"))?
    }

    /// Answer a pending permission request.
    pub async fn answer_permission(
        &self,
        request_id: String,
        option_id: String,
        by: String,
    ) -> Result<PermAnswer> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(Command::AnswerPermission {
                request_id,
                option_id,
                by,
                reply: tx,
            })
            .await
            .map_err(|_| anyhow!("acp task is gone"))?;
        rx.await
            .map_err(|_| anyhow!("acp task dropped the reply"))?
    }

    /// Change the session mode (`session/set_mode`), journaling a `mode_change`.
    pub async fn set_mode(&self, mode_id: String, by: Option<String>) -> Result<()> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(Command::SetMode {
                mode_id,
                by,
                reply: tx,
            })
            .await
            .map_err(|_| anyhow!("acp task is gone"))?;
        rx.await
            .map_err(|_| anyhow!("acp task dropped the reply"))?
    }
    /// Change an ACP session configuration option (`model`, reasoning effort,
    /// mode, or another adapter-defined value). Waits for the agent's full
    /// refreshed option set before acknowledging, and returns that
    /// authoritative state to the caller.
    pub async fn set_config_option(&self, config_id: String, value: Value) -> Result<AcpMetadata> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(Command::SetConfigOption {
                config_id,
                value,
                reply: tx,
            })
            .await
            .map_err(|_| anyhow!("acp task is gone"))?;
        rx.await
            .map_err(|_| anyhow!("acp task dropped the reply"))?
    }

    /// Record the durable journal cutoff and quiesce the idle task for handoff.
    /// Ordered with prompts on the same channel; the reply arrives only after
    /// the task has removed its registry slot and will accept no more work, so
    /// the cutoff cannot race a later completed turn.
    pub async fn prepare_handoff(&self) -> Result<Option<(i64, i64)>> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(Command::PrepareHandoff { reply: tx })
            .await
            .map_err(|_| anyhow!("acp task is gone"))?;
        rx.await
            .map_err(|_| anyhow!("acp task dropped the handoff reply"))?
    }
}

/// What an ACP session task needs to run: loom's durable state plus the
/// registry the task lives in. This narrow state keeps the protocol layer
/// independent of the live editor, GitHub, and admission registries in the
/// process-wide application state. Derefs to [`Ctx`], so `st.db` and `st.bus`
/// keep their ordinary field syntax.
#[derive(Clone)]
pub struct AcpCtx {
    pub ctx: Ctx,
    pub acp: AcpRegistry,
}

impl std::ops::Deref for AcpCtx {
    type Target = Ctx;
    fn deref(&self) -> &Ctx {
        &self.ctx
    }
}

/// The registry of live ACP work and transient prompt tasks, held on
/// [`crate::AppState`]. Clone-cheap (through `Arc`); handlers look a session up
/// to drive it or tail its stream. Each work-session registration carries a
/// generation so a task that exits after it has been superseded (stopped then
/// re-attached) removes only its own slot.
#[derive(Clone, Default)]
pub struct AcpRegistry {
    inner: Arc<Mutex<RegistryInner>>,
    transient_sessions: crate::backend::TransientSessionRegistry,
}

#[derive(Default)]
struct RegistryInner {
    map: HashMap<String, RegistryEntry>,
    next_gen: u64,
}

struct RegistryEntry {
    generation: u64,
    // Claim a replacement before cancelling the current inbox turn. Both
    // leases must stay fenced until their own guards are dropped.
    active_inbox_claims: HashSet<String>,
    handle: AcpHandle,
}

pub(crate) struct ActiveInboxClaim {
    registry: AcpRegistry,
    session_id: String,
    generation: u64,
    owner: String,
}

impl ActiveInboxClaim {
    pub(crate) fn owner(&self) -> &str {
        &self.owner
    }
}

impl Drop for ActiveInboxClaim {
    fn drop(&mut self) {
        self.registry
            .clear_inbox_claim(&self.session_id, self.generation, &self.owner);
    }
}

struct InflightInbox {
    delivery_key: String,
    review_id: Option<i64>,
    claim_token: String,
    /// Present only for a claim activated by this process. A recovered turn is
    /// fenced durably by `sessions.acp_inflight` instead.
    active_claim: Option<ActiveInboxClaim>,
}

struct InflightDelivery {
    item: crate::conversation_inbox::InboxItem,
    // Recovered requests are fenced by the durable input_request_id.
    active_claim: Option<ActiveInboxClaim>,
    /// How the adapter was asked to take this input. Fixed when the request
    /// is written because the plain `session/prompt` wire method carries two
    /// different response contracts.
    kind: InputDeliveryKind,
}

/// How a live turn takes queued input, decided in [`Task::start_input_delivery`].
/// The same `session/prompt` request means different things per adapter:
/// Claude's native queue runs the input as its next turn and answers at that
/// turn's boundary, while Antigravity injects the input into the running turn
/// and answers immediately.
#[derive(Clone, Copy, PartialEq, Eq)]
enum InputDeliveryKind {
    /// Claude's native prompt queue: a `session/prompt` the adapter runs as
    /// its next turn, answering the request when that turn ends.
    QueuedPrompt,
    /// Antigravity's steering: a plain `session/prompt` injected into the
    /// live turn and acknowledged immediately with a prompt-shaped result
    /// while the turn keeps running.
    PromptSteering,
    /// The `_session/steering` extension, answered with a `SteeringResult`.
    SteeringMethod,
}

impl InputDeliveryKind {
    /// The wire method this delivery travels over. Both prompt-shaped kinds
    /// share `session/prompt`, so the recorded kind — not the method — is
    /// what response handling distinguishes.
    fn method(self) -> &'static str {
        match self {
            Self::QueuedPrompt | Self::PromptSteering => method::SESSION_PROMPT,
            Self::SteeringMethod => method::SESSION_STEERING,
        }
    }

    /// The kind of an in-flight delivery rebuilt after a restart, derived
    /// from the persisted wire method and the adapter's queueing
    /// advertisement — the kind itself is not durable. A plain
    /// `session/prompt` delivery is queueing when the adapter advertises it
    /// and Antigravity-style prompt steering otherwise: those are the only
    /// two ways one starts.
    fn recovered(item: &crate::conversation_inbox::InboxItem, prompt_queueing: bool) -> Self {
        match item.input_method.as_deref() {
            Some(method::SESSION_PROMPT) if prompt_queueing => Self::QueuedPrompt,
            Some(method::SESSION_PROMPT) => Self::PromptSteering,
            _ => Self::SteeringMethod,
        }
    }
}

fn is_agent_queued_prompt(delivery: &InflightDelivery) -> bool {
    delivery.kind == InputDeliveryKind::QueuedPrompt
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum InputDeliveryDisposition {
    Injected,
    Rejected,
    Unconfirmed,
}

#[cfg(test)]
pub(crate) struct ClaimLivenessProbe {
    _receiver: mpsc::Receiver<Command>,
}

impl AcpRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn transient_sessions(&self) -> &crate::backend::TransientSessionRegistry {
        &self.transient_sessions
    }

    /// The live handle for `session_id`, or `None` when no task is running.
    pub fn get(&self, session_id: &str) -> Option<AcpHandle> {
        self.inner
            .lock()
            .unwrap()
            .map
            .get(session_id)
            .map(|entry| entry.handle.clone())
    }

    /// Whether `session_id` has a live, driveable task.
    pub fn is_live(&self, session_id: &str) -> bool {
        self.inner
            .lock()
            .unwrap()
            .map
            .get(session_id)
            .is_some_and(|entry| !entry.handle.cmd_tx.is_closed())
    }

    /// Stop a live session: drop its handle so the task's command channel closes
    /// and it winds down. Returns whether a task was registered. (Tests use this
    /// to simulate a loom-side crash before re-attaching.)
    pub fn stop(&self, session_id: &str) -> bool {
        self.inner.lock().unwrap().map.remove(session_id).is_some()
    }

    fn register(&self, session_id: &str, handle: AcpHandle) -> u64 {
        let mut inner = self.inner.lock().unwrap();
        let generation = inner.next_gen;
        inner.next_gen += 1;
        inner.map.insert(
            session_id.to_string(),
            RegistryEntry {
                generation,
                active_inbox_claims: HashSet::new(),
                handle,
            },
        );
        generation
    }

    /// Register a probe in place of a real session task, so a test can assert
    /// which sessions the delivery worker wakes without standing up an
    /// adapter. Not `#[cfg(test)]`: callers live in upper crates, and a cfg
    /// flag only applies within the crate that sets it.
    pub fn register_review_wake_probe(
        &self,
        session_id: &str,
        acknowledge: bool,
        wakes: Arc<std::sync::atomic::AtomicUsize>,
    ) {
        let (cmd_tx, mut cmd_rx) = mpsc::channel(8);
        let (events_tx, _) = broadcast::channel(8);
        self.register(
            session_id,
            AcpHandle {
                cmd_tx,
                events_tx,
                metadata: Arc::new(Mutex::new(AcpMetadata::default())),
            },
        );
        weaver_core::spawn_boxed(Box::pin(async move {
            while let Some(command) = cmd_rx.recv().await {
                if let Command::NotifyPending { reply } = command {
                    wakes.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    if acknowledge {
                        let _ = reply.send(Ok(PromptAck {
                            queued: false,
                            turn: Some(0),
                        }));
                    } else {
                        std::future::pending::<()>().await;
                    }
                }
            }
        }));
    }

    /// Register a prompt probe in place of a real session task.
    ///
    /// Upper-crate delivery tests use this to prove an integration hands a
    /// follow-up to the ACP conversation, not merely acknowledges the
    /// transport event. Production code never registers probes.
    pub fn register_prompt_probe(
        &self,
        session_id: &str,
        prompts: mpsc::UnboundedSender<(String, Option<String>)>,
    ) {
        let (cmd_tx, mut cmd_rx) = mpsc::channel(8);
        let (events_tx, _) = broadcast::channel(8);
        self.register(
            session_id,
            AcpHandle {
                cmd_tx,
                events_tx,
                metadata: Arc::new(Mutex::new(AcpMetadata::default())),
            },
        );
        weaver_core::spawn_boxed(Box::pin(async move {
            while let Some(command) = cmd_rx.recv().await {
                if let Command::Prompt {
                    text, by, reply, ..
                } = command
                {
                    let _ = prompts.send((text, by));
                    let _ = reply.send(Ok(PromptAck {
                        queued: false,
                        turn: Some(0),
                    }));
                }
            }
        }));
    }

    /// Remove this generation's slot, returning whether it owned the slot.
    fn remove_own(&self, session_id: &str, generation: u64) -> bool {
        let mut inner = self.inner.lock().unwrap();
        if inner.map.get(session_id).map(|entry| entry.generation) == Some(generation) {
            inner.map.remove(session_id);
            return true;
        }
        false
    }

    /// Whether `generation` is still the registered task for `session_id`.
    /// `stop` drops the handle without aborting the task future, so a stopped
    /// or superseded task can linger on a final turn boundary; it must not
    /// consume shared durable state (the prompt queue) its successor owns.
    fn is_current(&self, session_id: &str, generation: u64) -> bool {
        self.inner
            .lock()
            .unwrap()
            .map
            .get(session_id)
            .map(|entry| entry.generation)
            == Some(generation)
    }

    pub(crate) fn activate_inbox_claim(
        &self,
        session_id: &str,
        generation: u64,
    ) -> Option<ActiveInboxClaim> {
        let mut inner = self.inner.lock().unwrap();
        let entry = inner.map.get_mut(session_id)?;
        if entry.generation != generation || entry.handle.cmd_tx.is_closed() {
            return None;
        }
        let mut token = [0_u8; 16];
        rand::rng().fill_bytes(&mut token);
        let token = hex::encode(token);
        entry.active_inbox_claims.insert(token.clone());
        Some(ActiveInboxClaim {
            registry: self.clone(),
            session_id: session_id.to_string(),
            generation,
            owner: token,
        })
    }

    fn clear_inbox_claim(&self, session_id: &str, generation: u64, owner: &str) {
        let mut inner = self.inner.lock().unwrap();
        let Some(entry) = inner.map.get_mut(session_id) else {
            return;
        };
        if entry.generation == generation {
            entry.active_inbox_claims.remove(owner);
        }
    }

    pub fn is_claim_owner_live(&self, session_id: &str, owner: &str) -> bool {
        self.inner
            .lock()
            .unwrap()
            .map
            .get(session_id)
            .is_some_and(|entry| {
                !entry.handle.cmd_tx.is_closed() && entry.active_inbox_claims.contains(owner)
            })
    }

    #[cfg(test)]
    pub(crate) fn register_claim_liveness_probe(
        &self,
        session_id: &str,
    ) -> (u64, ClaimLivenessProbe) {
        let (cmd_tx, cmd_rx) = mpsc::channel(1);
        let (events_tx, _) = broadcast::channel(1);
        let generation = self.register(
            session_id,
            AcpHandle {
                cmd_tx,
                events_tx,
                metadata: Arc::new(Mutex::new(AcpMetadata::default())),
            },
        );
        (generation, ClaimLivenessProbe { _receiver: cmd_rx })
    }
}

/// Spawn a fresh ACP session: create the relay running `launch.adapter_cmd`,
/// `initialize`, open (or load) the ACP session, store its id on the session row,
/// send the goal as the first prompt when present, then run the session task.
pub async fn start(state: &AcpCtx, session_id: &str, launch: AcpLaunch) -> Result<()> {
    start_inner(state, session_id, launch, None).await
}

/// Start a fresh provider against an existing loom session. The opening prompt
/// carries the provider-neutral history to the adapter, while `handoff` is the
/// compact block journaled in its place.
pub async fn start_handoff(
    state: &AcpCtx,
    session_id: &str,
    launch: AcpLaunch,
    handoff: Value,
) -> Result<()> {
    start_inner(state, session_id, launch, Some(handoff)).await
}

/// Everything a session task needs from one relay subscription, minus the
/// task itself: the socket driver (spawn this), the bridged transport (the
/// dispatch handler is built alongside), and the frames channel the task
/// drains. The handler forwards every accepted message to the channel and
/// holds the event loop until the task signals `done`, so the task processes
/// frames strictly one at a time — the same serial ordering the relay-pump
/// loop had. The bridge rewrites what the crate would drop before dispatch
/// (a spool-replayed response to a request the *previous* process sent, an
/// unparsable line) into synthetic notifications riding the same pipeline,
/// and appends an end-of-stream sentinel at EOF — the frame the task ends
/// itself on, which is what guarantees every earlier frame was processed.
struct SessionConnection {
    bridge: relay::RelayBridge,
    driver: relay::BridgeDriver,
    handler: SessionHandler,
    frames_rx: mpsc::Receiver<Frame>,
    transport: agent_client_protocol::Lines<relay::Outgoing, relay::Incoming>,
}

/// The dispatch handler for one session connection: forwards accepted
/// messages over the frames channel, holding the event loop on each frame
/// until the task processes it.
struct SessionHandler {
    frames_tx: mpsc::Sender<Frame>,
    seqs: Arc<relay::SeqQueue>,
}

impl SessionHandler {
    async fn handle(
        &self,
        dispatch: Dispatch<UntypedMessage, UntypedMessage>,
    ) -> Result<(), agent_client_protocol::Error> {
        use agent_client_protocol::Error;
        // Every dispatched message pairs with exactly one relay frame, so the
        // seq pops up front — including for the request arms answered inline
        // below, which never reach the task. A strand here would offset every
        // later frame's pairing: the driver pushed one seq per frame, and the
        // handler must pop exactly one per dispatched message, in order.
        let seq = self.seqs.pop().unwrap_or(0);
        let message = match dispatch {
            // Loom implements only permission requests; answer anything else
            // the agent asks for as unsupported so it never waits forever.
            // The frame's seq is already consumed, so the pairing holds.
            Dispatch::Request(request, responder) => {
                if request.method != method::SESSION_REQUEST_PERMISSION {
                    return responder.respond_with_error(Error::method_not_found());
                }
                let id = serde_json::to_value(responder.raw_id()).map_err(Error::from)?;
                FrameMessage::Request {
                    id,
                    params: request.params,
                    responder,
                }
            }
            Dispatch::Notification(notification) => {
                // A line the bridge rewrote because the crate would drop it
                // before dispatch. The end-of-stream sentinel ends the task;
                // the diverted response carries turn settlement for a request
                // a previous process sent (its router is gone — no awaiter
                // exists — so only the raw pair reaches the task); an
                // unparsable line is dropped on the floor, its seq already
                // consumed.
                if notification.method == relay::RELAY_ENDED {
                    FrameMessage::Ended
                } else if notification.method == relay::UNPARSED {
                    FrameMessage::Notification {
                        method: notification.method,
                        params: Value::Null,
                    }
                } else if notification.method == relay::DIVERTED_RESPONSE {
                    let params = notification.params;
                    let id = params.get("id").cloned().unwrap_or(Value::Null);
                    let raw = match (params.get("result"), params.get("error")) {
                        (Some(result), None) => Ok(result.clone()),
                        (_, Some(error)) => Err(serde_json::from_value(error.clone())
                            .unwrap_or_else(|_| agent_client_protocol::Error::internal_error())),
                        (None, None) => Ok(Value::Null),
                    };
                    FrameMessage::Response {
                        id,
                        raw,
                        router: None,
                    }
                } else {
                    FrameMessage::Notification {
                        method: notification.method,
                        params: notification.params,
                    }
                }
            }
            Dispatch::Response(result, router) => {
                let id = serde_json::to_value(router.raw_id()).map_err(Error::from)?;
                FrameMessage::Response {
                    id,
                    raw: result,
                    router: Some(router),
                }
            }
        };
        let (done_tx, done) = oneshot::channel();
        self.frames_tx
            .send(Frame {
                seq,
                message,
                done: done_tx,
            })
            .await
            .map_err(|_| Error::internal_error())?;
        // Hold the event loop until the task has processed the frame, so
        // frames journal strictly in arrival order.
        let _ = done.await;
        Ok(())
    }
}

/// Bridge a relay for a session task. The socket driver must be spawned; the
/// connection itself starts with [`SessionConnection::connect`].
fn session_connection(stream: tapestry::RelayStream) -> SessionConnection {
    let (frames_tx, frames_rx) = mpsc::channel::<Frame>(32);
    let (bridge, transport, driver) = relay::bridge(stream);
    let seqs = bridge.seqs.clone();

    SessionConnection {
        bridge,
        driver,
        handler: SessionHandler { frames_tx, seqs },
        frames_rx,
        transport,
    }
}

impl SessionConnection {
    /// Spawn the socket driver and the connection. `body` builds and runs the
    /// session task inside the connection, receiving the connection handle,
    /// the frames channel, and the relay bridge.
    fn connect<B, Fut>(self, body: B)
    where
        B: FnOnce(
                ConnectionTo<agent_client_protocol::Agent>,
                mpsc::Receiver<Frame>,
                relay::RelayBridge,
            ) -> Fut
            + Send
            + 'static,
        Fut: Future<Output = ()> + Send,
    {
        let SessionConnection {
            bridge,
            driver,
            handler,
            frames_rx,
            transport,
        } = self;
        weaver_core::spawn_boxed(Box::pin(driver.run()));
        weaver_core::spawn_boxed(Box::pin(async move {
            let connected = agent_client_protocol::Client
                .v1()
                .name("loom")
                .on_receive_dispatch(
                    async move |dispatch, _cx| handler.handle(dispatch).await,
                    agent_client_protocol::on_receive_dispatch!(),
                )
                .connect_with(transport, move |cx| {
                    let run = body(cx, frames_rx, bridge);
                    async move {
                        run.await;
                        Ok::<(), agent_client_protocol::Error>(())
                    }
                })
                .await;
            let _ = connected;
        }));
    }
}

async fn start_inner(
    state: &AcpCtx,
    session_id: &str,
    mut launch: AcpLaunch,
    handoff: Option<Value>,
) -> Result<()> {
    let session = session::get(&state.db, session_id)
        .await?
        .ok_or_else(|| anyhow!("session {session_id} not found"))?;
    // A harness whose adapter reopens with account defaults (the registry's
    // `reapplies_selections_on_load`) must reapply the last acknowledged
    // selections on a load launch.
    if matches!(launch.new_or_load, NewOrLoad::Load { .. })
        && crate::harnesses::for_kind_str(&launch.harness)
            .is_some_and(|harness| harness.reapplies_selections_on_load())
    {
        use crate::catalog::selectors::{self, Selector};

        let metadata = Task::load_persisted_metadata(&state.db, session_id).await?;
        launch.initial_model = selectors::current_model(&metadata.config_options);
        launch.initial_effort = selectors::find(&metadata.config_options, Selector::Effort)
            .and_then(|option| option.current);
    }
    let relay_name = session.term_session.clone();

    let env: Vec<(&str, &str)> = launch
        .env
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    crate::backend::new_relay_session(
        &relay_name,
        &launch.adapter_cmd,
        &env,
        launch.env_clear,
        &launch.cwd,
        crate::backend::memory_max_gb(&state.db).await,
    )
    .await?;
    let (events_tx, _) = broadcast::channel(256);
    // From this point onward the detached relay exists. Any failure must tear it
    // down and clear partially-persisted provider state before returning, or the
    // caller gets a stuck row plus a relay name handoff cannot safely reuse.
    let prepared: Result<()> = async {
        // Claim the driver slot before subscribing — see [`attach`].
        let driver_epoch = session::claim_acp_driver(&state.db, session_id).await?;
        let stream = crate::backend::subscribe_relay(&relay_name, 0).await?;
        let connection = session_connection(stream);
        let (cmd_tx, cmd_rx) = mpsc::channel(64);
        let (started_tx, started_rx) = oneshot::channel::<Result<()>>();
        let state = state.clone();
        let session = session.clone();
        let session_id = session_id.to_string();
        let relay_name_for_task = relay_name.clone();
        let launch = launch.clone();
        let handoff = handoff.clone();
        let events_tx_for_task = events_tx.clone();
        connection.connect(move |cx, frames_rx, bridge| {
            let mut cmd_rx = cmd_rx;
            async move {
                // Build the task, register it so REST can reach the setup phase
                // (`session/load` may replay an unanswered permission request and
                // wait for the client response before returning), then handshake.
                let mut task = match Task::fresh(
                    &state,
                    &session,
                    relay_name_for_task,
                    cx,
                    frames_rx,
                    bridge,
                    events_tx_for_task,
                )
                .await
                {
                    Ok(task) => task,
                    Err(error) => {
                        let _ = started_tx.send(Err(error));
                        return;
                    }
                };
                task.driver_epoch = driver_epoch;
                let metadata = task.metadata.clone();
                task.generation = state.acp.register(
                    &session_id,
                    AcpHandle {
                        cmd_tx,
                        events_tx,
                        metadata,
                    },
                );
                if let Err(error) = task
                    .handshake(&launch, handoff.as_ref().cloned(), &mut cmd_rx)
                    .await
                {
                    let _ = task.registry.remove_own(&task.session_id, task.generation);
                    let _ = started_tx.send(Err(error));
                    return;
                }
                let _ = started_tx.send(Ok(()));
                task.run(cmd_rx).await;
            }
        });
        started_rx
            .await
            .map_err(|_| anyhow!("the ACP connection ended during setup"))?
    }
    .await;
    match prepared {
        Ok(()) => Ok(()),
        Err(error) => {
            let latest = session::get(&state.db, session_id).await.ok().flatten();
            if let Some(turn) = latest.as_ref().and_then(session::acp_inflight_turn) {
                let _ = chat::close_abandoned_turn(&state.db, session_id, turn).await;
            }
            let retryable = retryable_setup_error(&launch.harness, &format!("{error:#}"));
            // The abandoned turn claim must not outlive this cleanup even
            // when the kill below fails: the retry path that would re-attach
            // reads `acp_inflight` and would otherwise resurrect the
            // just-closed turn as live, refusing suspend and skipping
            // auto-suspend forever. Only the claim goes here — the durable
            // adapter state is settled after the kill below.
            let _ = session::set_inflight(&state.db, session_id, None).await;
            if retryable {
                // An adapter that is still activating is not an invalid
                // session id: keep it so the next attempt can session/load
                // instead of opening a fresh conversation and re-sending
                // the goal. Replay from the beginning of the journal.
                let _ = session::set_ack_seq(&state.db, session_id, 0).await;
            }
            // Kill the relay BEFORE clearing the durable adapter state: a
            // kill that fails must leave the session attachable
            // (acp_session_id intact), or the retry wedges on "has no
            // acp_session_id" with no fresh-open fallback while a healthy
            // relay keeps running.
            if let Err(cleanup) = crate::backend::kill_session_and_wait(&relay_name).await {
                return Err(anyhow!(
                    "{error}; failed to clean up ACP relay after setup error: {cleanup}"
                ));
            }
            if !retryable {
                let _ = session::clear_acp_state(&state.db, session_id).await;
            }
            Err(error)
        }
    }
}

/// Re-attach to an ACP session whose relay outlived a loom restart: subscribe from
/// the persisted ack cursor, re-adopt the in-flight request state and the block
/// cursor from the journal, and run the session task. Un-acked frames replay and
/// re-ingest idempotently.
pub async fn attach(state: &AcpCtx, session_id: &str) -> Result<()> {
    let session = session::get(&state.db, session_id)
        .await?
        .ok_or_else(|| anyhow!("session {session_id} not found"))?;
    if session.protocol != "acp" {
        bail!("session {session_id} is not an acp session");
    }
    let acp_session_id = session
        .acp_session_id
        .clone()
        .ok_or_else(|| anyhow!("session {session_id} has no acp_session_id"))?;
    let relay_name = session.term_session.clone();
    let cursor = session.acp_ack_seq.max(0) as u64;
    // Claim the driver slot *before* subscribing: the subscribe evicts whatever
    // driver the relay had, and the evicted task must already be fenced out of
    // the row by the time its stream ends.
    let driver_epoch = session::claim_acp_driver(&state.db, session_id).await?;
    // Frames already spooled before attachment are needed for journal recovery.
    let mut relay = tapestry::Client::connect(&relay_name).await?;
    let replay_through = relay.ping().await?.spooled;
    let stream = relay.subscribe(cursor).await?;
    let connection = session_connection(stream);

    // Responses to requests the previous process sent replay from the spool;
    // the bridge diverts every response whose id is not one this connection
    // published, so their turn settlement survives the crate's
    // no-awaiter drop without any up-front registration.
    let (events_tx, _) = broadcast::channel(256);
    let (cmd_tx, cmd_rx) = mpsc::channel(64);
    let (started_tx, started_rx) = oneshot::channel::<Result<()>>();
    let state = state.clone();
    let session_id = session_id.to_string();
    let relay_name_for_task = relay_name;
    connection.connect(move |cx, frames_rx, bridge| async move {
        let mut task = match Task::recover(
            &state,
            &session,
            acp_session_id,
            relay_name_for_task,
            cx,
            frames_rx,
            bridge,
            events_tx,
        )
        .await
        {
            Ok(task) => task,
            Err(error) => {
                let _ = started_tx.send(Err(error));
                return;
            }
        };
        task.driver_epoch = driver_epoch;
        task.activity_replay_through = replay_through;
        let metadata = task.metadata.clone();
        task.generation = state.acp.register(
            &session_id,
            AcpHandle {
                cmd_tx,
                events_tx: task.events_tx.clone(),
                metadata,
            },
        );
        let _ = started_tx.send(Ok(()));
        task.run(cmd_rx).await;
    });
    started_rx
        .await
        .map_err(|_| anyhow!("the ACP connection ended during recovery"))?
}

// ---------------------------------------------------------------------------
// Commands (REST → task)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum PromptDelivery {
    /// Preserve the conversation composer's queue-first behavior.
    Queue,
    /// Immediate input: cancel and restart immediately, except while the
    /// provider is compacting its conversation.
    StopAndSend,
}

#[derive(Clone, Copy)]
enum InputDispatch<'a> {
    Automatic,
    Force(&'a str),
}

enum Command {
    Subscribe {
        reply: oneshot::Sender<AcpSubscription>,
    },
    Prompt {
        text: String,
        by: Option<String>,
        delivery: PromptDelivery,
        resources: Vec<Value>,
        reply: oneshot::Sender<Result<PromptAck>>,
    },
    ForcePending {
        delivery_key: Option<String>,
        reply: oneshot::Sender<Result<PromptAck>>,
    },
    NotifyPending {
        reply: oneshot::Sender<Result<PromptAck>>,
    },
    NotifyQueue {
        reply: oneshot::Sender<Result<PromptAck>>,
    },
    RetractPending {
        delivery_key: Option<String>,
        reply: oneshot::Sender<Result<String>>,
    },
    DeferPending {
        delivery_key: String,
        reply: oneshot::Sender<Result<()>>,
    },
    Cancel {
        reply: oneshot::Sender<Result<()>>,
    },
    AnswerPermission {
        request_id: String,
        option_id: String,
        by: String,
        reply: oneshot::Sender<Result<PermAnswer>>,
    },
    SetMode {
        mode_id: String,
        by: Option<String>,
        reply: oneshot::Sender<Result<()>>,
    },
    SetConfigOption {
        config_id: String,
        value: Value,
        reply: oneshot::Sender<Result<AcpMetadata>>,
    },
    PrepareHandoff {
        reply: oneshot::Sender<Result<Option<(i64, i64)>>>,
    },
}

struct PendingMode {
    mode_id: String,
    by: Option<String>,
    reply: oneshot::Sender<Result<()>>,
}

// ---------------------------------------------------------------------------
// Task state
// ---------------------------------------------------------------------------

/// An open consolidation buffer accumulating chunk deltas of one `kind` until a
/// semantic boundary flushes it.
struct ChunkBuf {
    kind: &'static str,
    text: String,
    first_seq: u64,
}

/// Presentation-only prose some adapters emit after `session/cancel`. Loom's
/// durable `turn_end(cancelled)` block is the canonical interruption boundary;
/// keeping this late notice as agent prose can attach it to the next turn.
const ADAPTER_INTERRUPT_NOTICE: &str = "Conversation interrupted";

/// The last-known state of a tool call, tracked from `tool_call`/`tool_call_update`
/// until it reaches a terminal status.
struct LiveTool {
    id: String,
    first_seq: u64,
    title: Option<String>,
    name: Option<String>,
    input: Option<Value>,
    kind: Option<String>,
    status: Option<String>,
    content: Vec<ToolCallContent>,
    locations: Vec<ToolCallLocation>,
}

impl LiveTool {
    fn new(id: &str, first_seq: u64) -> Self {
        Self {
            id: id.to_string(),
            first_seq,
            title: None,
            name: None,
            input: None,
            kind: None,
            status: None,
            content: Vec::new(),
            locations: Vec::new(),
        }
    }

    fn merge(&mut self, tc: &ToolCall) {
        if tc.title.is_some() {
            self.title = tc.title.clone();
        }
        if tc.name.is_some() {
            self.name = tc.name.clone();
        }
        if tc.raw_input.is_some() {
            self.input = tc.raw_input.clone();
        }
        if tc.kind.is_some() {
            self.kind = tc.kind.clone();
        }
        if tc.status.is_some() {
            self.status = tc.status.clone();
        }
        if let Some(c) = &tc.content {
            self.content = c.clone();
        }
        if let Some(l) = &tc.locations {
            self.locations = l.clone();
        }
    }

    fn is_terminal(&self) -> bool {
        matches!(
            self.status.as_deref(),
            Some("completed") | Some("failed") | Some("cancelled")
        )
    }

    /// Map ACP content into the journal contract's content array.
    fn content_json(&self) -> Vec<Value> {
        let mut out = Vec::new();
        for c in &self.content {
            match c {
                ToolCallContent::Content { content } => match content {
                    wire::ContentBlock::Text { text } => out.push(json!({
                        "type": "text",
                        "text": text,
                    })),
                    wire::ContentBlock::Image {
                        data,
                        mime_type,
                        uri,
                    } => out.push(json!({
                        "type": "image",
                        "data": data,
                        "mime_type": mime_type,
                        "uri": uri,
                    })),
                    wire::ContentBlock::ResourceLink { .. } | wire::ContentBlock::Other => {}
                },
                ToolCallContent::Diff {
                    path,
                    old_text,
                    new_text,
                } => out.push(json!({
                    "type": "diff",
                    "path": path.clone(),
                    "old": old_text.clone(),
                    "new": new_text.clone(),
                })),
                ToolCallContent::Other => {}
            }
        }
        out
    }

    fn locations_json(&self) -> Vec<Value> {
        self.locations
            .iter()
            .map(|l| json!({ "path": l.path.clone(), "line": l.line }))
            .collect()
    }

    /// The status to journal: a live tool flushed at turn end reads as `cancelled`.
    fn terminal_status(&self) -> &str {
        match self.status.as_deref() {
            Some(s @ ("completed" | "failed" | "cancelled")) => s,
            _ => "cancelled",
        }
    }

    fn block_payload(&self) -> Value {
        json!({
            "tool_call_id": self.id.clone(),
            "first_seq": self.first_seq,
            "title": self.title.clone().unwrap_or_default(),
            "name": self.name.clone(),
            "input": self.input.clone(),
            "tool_kind": self.kind.clone().unwrap_or_else(|| "other".to_string()),
            "status": self.terminal_status().to_string(),
            "content": self.content_json(),
            "locations": self.locations_json(),
        })
    }

    fn sse(&self, turn: i64) -> Value {
        json!({
            "turn": turn,
            "tool_call_id": self.id.clone(),
            "first_seq": self.first_seq,
            "title": self.title.clone().unwrap_or_default(),
            "name": self.name.clone(),
            "input": self.input.clone(),
            "tool_kind": self.kind.clone().unwrap_or_else(|| "other".to_string()),
            "status": self.status.clone().unwrap_or_else(|| "pending".to_string()),
            "content": self.content_json(),
            "locations": self.locations_json(),
        })
    }
}

/// An unanswered permission request awaiting a client answer: its JSON-RPC id (to
/// echo in the response) and the frame seq (held un-acked until answered).
struct PendingPerm {
    /// The responder the adapter is waiting on; held until a human (or the
    /// auto-answer policy) decides, so the frame's journal handling stays
    /// open without blocking the connection.
    responder: Responder<Value>,
    frame_seq: u64,
    allow_once_option_id: Option<String>,
    match_key: Option<String>,
    synthetic_always_allow: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum TurnEndSource {
    MatchingPromptResponse,
    UserCancellation,
    UpdatePolicyCancellation,
    Synthetic,
}

impl TurnEndSource {
    fn inbox_claim_settlement(self) -> crate::conversation_inbox::InboxClaimSettlement {
        match self {
            Self::MatchingPromptResponse => {
                crate::conversation_inbox::InboxClaimSettlement::MatchingPromptResponse
            }
            Self::UserCancellation | Self::UpdatePolicyCancellation => {
                crate::conversation_inbox::InboxClaimSettlement::UserCancelled
            }
            Self::Synthetic => crate::conversation_inbox::InboxClaimSettlement::Abandoned,
        }
    }
}

#[derive(Debug)]
enum TaskStopReason {
    AgentExit { status: Option<i32> },
    CommandChannelClosed,
    Handoff,
    JournalFailure,
    RelayClosed,
}

impl TaskStopReason {
    fn failure_message(&self) -> Option<String> {
        match self {
            Self::AgentExit { status: Some(status) } => Some(format!(
                "The ACP agent exited unexpectedly (status {status}). Select Adopt to restart it."
            )),
            Self::AgentExit { status: None } => Some(
                "The ACP agent exited unexpectedly. Select Adopt to restart it.".to_string(),
            ),
            Self::JournalFailure => Some(
                "Loom could not persist ACP output. The session was detached to preserve the relay backlog; select Adopt to retry."
                    .to_string(),
            ),
            Self::RelayClosed => Some(
                "Loom lost its connection to the ACP agent. The agent may still be running; select Adopt to reconnect."
                    .to_string(),
            ),
            Self::CommandChannelClosed | Self::Handoff => None,
        }
    }
}

struct Task {
    db: Db,
    /// The loom event bus — used to drive the turn-boundary status/idle lifecycle
    /// through [`crate::status::record_acp_lifecycle`] (working at turn start,
    /// idle at turn end), the sole reason the acp task holds it.
    bus: crate::events::EventBus,
    registry: AcpRegistry,
    /// This task's registry generation — used to remove only its own slot on exit.
    generation: u64,
    /// Durable ownership of the session's ACP driver slot.
    driver_epoch: i64,
    session_id: String,
    branch_id: String,
    work_dir: PathBuf,
    relay_name: String,
    acp_session_id: String,
    events_tx: broadcast::Sender<SseEvent>,
    cx: ConnectionTo<agent_client_protocol::Agent>,
    frames: mpsc::Receiver<Frame>,
    bridge: relay::RelayBridge,
    /// Response awaiters for published requests, keyed by wire id. Each is
    /// dropped once its response is routed; all die with the connection.
    /// Mutex so the boxed futures inside (not `Sync`) don't infect the task.
    awaits: Mutex<HashMap<String, Awaiter>>,

    /// The in-flight `session/prompt` request id + its turn, mirrored on the
    /// session row so a replayed turn-end response is recognized after a restart.
    inflight_prompt: Option<(String, i64)>,
    /// A protected inbox claim stays recoverable until the matching ACP
    /// prompt response proves that the adapter accepted the attempted write.
    inflight_inbox: Option<InflightInbox>,
    inflight_delivery: Option<InflightDelivery>,
    /// A prompt response can race its steer response. Keep its frame unacked
    /// and its turn open until the steer's disposition is known.
    deferred_prompt_response: Option<(u64, DeferredResponse)>,
    deferred_queued_response: Option<(u64, DeferredResponse)>,
    input_delivery_unavailable_turn: Option<i64>,

    current_turn: i64,
    next_seq: i64,
    turns_dispatched: i64,
    turn_live: bool,
    /// When the launch's goal turn started: set when the handshake starts one
    /// (a fresh open re-orienting the session from its goal) and cleared at
    /// that turn's end. For [`GOAL_TURN_GRACE`] after it starts, automatic
    /// delivery does not interrupt it — input already overdue at a respawn
    /// would otherwise cancel the goal turn immediately, racing the freshly
    /// respawned adapter (the 5ijvbegy failure). After the grace, the goal
    /// turn is ordinary work: a long first turn must not hold queued input
    /// indefinitely. Explicit sends are never held.
    goal_turn_started: Option<Instant>,
    /// A provider-owned `/compact` mutates the conversation state behind the
    /// ACP session. Ordinary incoming messages wait for that turn boundary so
    /// `session/cancel` cannot leave the provider's context half-compacted.
    compaction_turn: bool,

    message_buf: Option<ChunkBuf>,
    thought_buf: Option<ChunkBuf>,
    tools: HashMap<String, LiveTool>,
    /// Held permission responders. `Responder` boxes a `FnOnce` that is not
    /// `Sync`, so the map is mutexed like `awaits`.
    pending_perms: Mutex<HashMap<String, PendingPerm>>,
    /// Client-side "Always allow" grants recorded for this session when an
    /// adapter only offers `allow_once` / `reject_once` (e.g. `agy acp`).
    always_allowed_perms: HashSet<String>,

    /// Permission posture captured when the active turn started. `current_mode`
    /// may advance while that turn is running, but a provider cannot retroactively
    /// rebuild the turn's approval policy or sandbox.
    effective_mode: Option<String>,
    current_mode: Option<String>,
    /// The builtin harness this task drives. Mode ids are only meaningful
    /// within one harness's vocabulary (Cursor's ordinary mode is `agent`, which
    /// is Codex's no-prompt posture), so the approval gate needs to know it.
    harness: Option<crate::agent_kind::BuiltinAgentKind>,
    /// The profile this session runs on. The catalogue is probed with the
    /// default profile's credentials, so a write-through from another profile
    /// must not attest its fingerprint.
    profile: String,
    metadata: Arc<Mutex<AcpMetadata>>,
    pending_mode: HashMap<String, PendingMode>,
    pending_config: HashMap<String, oneshot::Sender<Result<AcpMetadata>>>,
    /// A recovered adapter-owned turn with no prompt response id. Normal turns
    /// are closed by their prompt response instead.
    external_turn: bool,
    /// A cancelled turn may be followed by the adapter's presentation-only
    /// "Conversation interrupted" prose after the next turn has already begun.
    /// Consume that one notice rather than journaling it under the wrong turn.
    pending_interrupt_notice_through: Option<i64>,
    /// A successful user Stop prevents every automatic source (the ordinary
    /// queue and protected inbox notifier) from opening another turn. An
    /// explicit prompt/force-send clears the latch. The newest durable
    /// `turn_end(cancelled)` restores it when this task is re-adopted.
    automatic_dispatch_paused: bool,
    /// Latched for the duration of a `session/load` replay: the adapter re-streams
    /// the whole conversation as `session/update` notifications, but we already
    /// hold it in the journal, so journal writes are suppressed (and the seq
    /// cursor left untouched) until the load response lands.
    suppress_journal: bool,

    highest_seq: u64,
    acked: u64,
    /// Latched when a journal write fails: the ack watermark freezes (so the
    /// un-journaled frames replay after a restart) and the failure is logged.
    journal_failed: bool,
    /// When this task last stamped `last_activity_at`. See [`Task::touch_activity`].
    last_activity_touch: Option<Instant>,
    activity_replay_through: u64,
}

impl Task {
    async fn load_persisted_metadata(db: &Db, session_id: &str) -> Result<AcpMetadata> {
        let Some(stored) = session::get_acp_metadata(db, session_id).await? else {
            return Ok(AcpMetadata::default());
        };
        serde_json::from_str(&stored).context("decoding persisted ACP metadata")
    }

    async fn persist_metadata(&self) -> Result<()> {
        let metadata = self.metadata.lock().unwrap().clone();
        let encoded = serde_json::to_string(&metadata)?;
        session::set_acp_metadata(&self.db, &self.session_id, &encoded).await
    }

    /// Whether this session's harness steers a live turn through a plain
    /// `session/prompt` ([`Harness::steers_via_prompt`]) — Antigravity, which
    /// no initialize advertisement can reveal. A custom adapter command never
    /// qualifies, even one named after a builtin.
    fn steers_via_prompt(&self) -> bool {
        self.harness
            .map(crate::harnesses::for_kind)
            .is_some_and(|harness| harness.steers_via_prompt())
    }

    async fn fresh(
        state: &AcpCtx,
        session: &session::Session,
        relay_name: String,
        cx: ConnectionTo<agent_client_protocol::Agent>,
        frames: mpsc::Receiver<Frame>,
        bridge: relay::RelayBridge,
        events_tx: broadcast::Sender<SseEvent>,
    ) -> Result<Self> {
        // A replacement process cannot answer the retired adapter's requests.
        // Reattachment uses `recover` instead and keeps them replayable.
        if let Some(item) =
            crate::conversation_inbox::pending_input_delivery(&state.db, &session.id).await?
        {
            let turn = item.input_turn.context("pending input turn is missing")?;
            let seq: i64 = sqlx::query_scalar(
                "SELECT COALESCE(MAX(seq) + 1, 0) FROM chat_blocks WHERE session_id = ? AND turn = ?",
            )
            .bind(&session.id)
            .bind(turn)
            .fetch_one(&state.db)
            .await?;
            let resources: Vec<Value> = serde_json::from_str(&item.resources)?;
            let mut payload = inbox_message_payload(&item, &resources);
            payload["steered"] = json!(true);
            payload["delivery_uncertain"] = json!(true);
            let block = crate::conversation_inbox::record_input_delivery(
                &state.db,
                &item,
                &session.id,
                turn,
                seq,
                &payload,
            )
            .await?;
            let _ = events_tx.send(SseEvent {
                event: "block".to_string(),
                data: serde_json::to_value(block)?,
            });
        }
        let cursor = chat::max_turn_seq(&state.db, &session.id).await?;
        let (current_turn, next_seq, turns_dispatched) = match cursor {
            Some((turn, seq)) => (turn, seq + 1, turn + 1),
            None => (0, 0, 0),
        };
        Ok(Self {
            db: state.db.clone(),
            bus: state.bus.clone(),
            registry: state.acp.clone(),
            generation: 0,
            driver_epoch: session.acp_driver_epoch,
            session_id: session.id.clone(),
            branch_id: session.branch_id.clone(),
            work_dir: PathBuf::from(&session.work_dir),
            relay_name,
            acp_session_id: String::new(),
            events_tx,
            cx,
            frames,
            bridge,
            awaits: Mutex::new(HashMap::new()),
            inflight_prompt: None,
            inflight_inbox: None,
            inflight_delivery: None,
            deferred_prompt_response: None,
            deferred_queued_response: None,
            input_delivery_unavailable_turn: None,
            current_turn,
            next_seq,
            turns_dispatched,
            turn_live: false,
            goal_turn_started: None,
            compaction_turn: false,
            message_buf: None,
            thought_buf: None,
            tools: HashMap::new(),
            pending_perms: Mutex::new(HashMap::new()),
            always_allowed_perms: HashSet::new(),
            effective_mode: None,
            current_mode: None,
            // A fresh task must speak the session's own harness vocabulary:
            // mode ids only mean something within one harness (Cursor's
            // ordinary mode id is `agent`, which the kind-agnostic reading
            // treats as Codex's no-prompt posture and would auto-approve),
            // and the handshake's catalogue write-through attests the
            // profile. `recover` fills both the same way.
            harness: crate::agent_kind::BuiltinAgentKind::parse(&session.agent_kind),
            profile: session.profile.clone(),
            metadata: Arc::new(Mutex::new(AcpMetadata::default())),
            pending_mode: HashMap::new(),
            pending_config: HashMap::new(),
            external_turn: false,
            pending_interrupt_notice_through: None,
            automatic_dispatch_paused: false,
            suppress_journal: false,
            highest_seq: 0,
            acked: 0,
            journal_failed: false,
            last_activity_touch: None,
            activity_replay_through: 0,
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn recover(
        state: &AcpCtx,
        session: &session::Session,
        acp_session_id: String,
        relay_name: String,
        cx: ConnectionTo<agent_client_protocol::Agent>,
        frames: mpsc::Receiver<Frame>,
        bridge: relay::RelayBridge,
        events_tx: broadcast::Sender<SseEvent>,
    ) -> Result<Self> {
        let (max_turn, max_seq) = chat::max_turn_seq(&state.db, &session.id)
            .await?
            .unwrap_or((0, -1));
        let inflight_value = session
            .acp_inflight
            .as_deref()
            .and_then(|s| serde_json::from_str::<Value>(s).ok());
        let live_turn = inflight_value
            .as_ref()
            .and_then(|v| v.get("turn"))
            .and_then(Value::as_i64);
        let external_turn = inflight_value
            .as_ref()
            .and_then(|v| v.get("external"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let compaction_turn = inflight_value
            .as_ref()
            .and_then(|v| v.get("compaction"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let inflight = inflight_value.as_ref().and_then(|v| {
            Some((
                // A pre-migration binary wrote the id as a JSON number
                // (its u64 counter); a crash in that upgrade window must
                // still recover its live turn.
                json_id_string(v.get("prompt_id")?)?,
                v.get("turn")?.as_i64()?,
            ))
        });
        let inbox_claim = inflight_value.as_ref().and_then(|value| {
            Some((
                value.get("delivery_key")?.as_str()?.to_string(),
                value.get("review_claim_token")?.as_str()?.to_string(),
            ))
        });
        let inflight_inbox = if let Some((delivery_key, claim_token)) = inbox_claim {
            Some(InflightInbox {
                review_id: sqlx::query_scalar(
                    "SELECT review_id FROM conversation_inbox WHERE delivery_key = ?",
                )
                .bind(&delivery_key)
                .fetch_one(&state.db)
                .await?,
                delivery_key,
                claim_token,
                active_claim: None,
            })
        } else {
            None
        };
        let effective_mode = inflight_value
            .as_ref()
            .and_then(|v| v.get("mode"))
            .and_then(Value::as_str)
            .map(str::to_string);
        let current_turn = live_turn.unwrap_or(max_turn);
        let automatic_dispatch_paused = live_turn.is_none()
            && chat::latest_turn_was_user_stopped(&state.db, &session.id).await?;
        // The journal always holds at least this turn's `user_message`, so
        // `max_seq + 1` continues the turn without colliding.
        let next_seq = max_seq + 1;
        let turns_dispatched = if max_seq < 0 { 0 } else { current_turn + 1 };

        let metadata = Self::load_persisted_metadata(&state.db, &session.id).await?;
        let inflight_delivery =
            crate::conversation_inbox::pending_input_delivery(&state.db, &session.id)
                .await?
                .map(|item| InflightDelivery {
                    kind: InputDeliveryKind::recovered(&item, metadata.prompt_queueing_supported),
                    item,
                    active_claim: None,
                });
        Ok(Self {
            db: state.db.clone(),
            bus: state.bus.clone(),
            registry: state.acp.clone(),
            generation: 0,
            driver_epoch: session.acp_driver_epoch,
            session_id: session.id.clone(),
            branch_id: session.branch_id.clone(),
            work_dir: PathBuf::from(&session.work_dir),
            relay_name,
            acp_session_id,
            events_tx,
            cx,
            frames,
            bridge,
            awaits: Mutex::new(HashMap::new()),
            inflight_prompt: inflight,
            inflight_inbox,
            inflight_delivery,
            deferred_prompt_response: None,
            deferred_queued_response: None,
            input_delivery_unavailable_turn: None,
            current_turn,
            next_seq,
            turns_dispatched,
            turn_live: live_turn.is_some(),
            goal_turn_started: None,
            compaction_turn,
            message_buf: None,
            thought_buf: None,
            tools: HashMap::new(),
            pending_perms: Mutex::new(HashMap::new()),
            always_allowed_perms: HashSet::new(),
            // Old in-flight records have no mode. Keep that unknown rather than
            // applying a newer session selection to an older turn.
            effective_mode,
            current_mode: session.current_mode.clone(),
            harness: crate::agent_kind::BuiltinAgentKind::parse(&session.agent_kind),
            profile: session.profile.clone(),
            metadata: Arc::new(Mutex::new(metadata)),
            pending_mode: HashMap::new(),
            pending_config: HashMap::new(),
            external_turn,
            pending_interrupt_notice_through: None,
            automatic_dispatch_paused,
            suppress_journal: false,
            highest_seq: session.acp_ack_seq.max(0) as u64,
            acked: session.acp_ack_seq.max(0) as u64,
            journal_failed: false,
            last_activity_touch: None,
            activity_replay_through: 0,
        })
    }

    fn emit(&self, event: &str, data: Value) {
        let _ = self.events_tx.send(SseEvent {
            event: event.to_string(),
            data,
        });
    }

    fn subscription(&self) -> AcpSubscription {
        // A journal read cannot recover chunks still being consolidated. Capture
        // those buffers and subscribe here, where no frame can slip between the
        // snapshot and its tail. Keep the journal's semantic block boundaries.
        let deltas: Vec<_> = [&self.message_buf, &self.thought_buf]
            .into_iter()
            .flatten()
            .map(|buffer| {
                json!({ "turn": self.current_turn, "kind": buffer.kind, "text": buffer.text })
            })
            .collect();
        let tools: Vec<_> = self
            .tools
            .values()
            .map(|tool| tool.sse(self.current_turn))
            .collect();
        let live_turn = (self.turn_live || !deltas.is_empty() || !tools.is_empty())
            .then_some(self.current_turn);
        AcpSubscription {
            snapshot: SseEvent {
                event: "snapshot".to_string(),
                data: json!({
                    "live_turn": live_turn,
                    "effective_mode": self.effective_mode,
                    "deltas": deltas,
                    "tools": tools,
                }),
            },
            events: self.events_tx.subscribe(),
        }
    }

    async fn emit_queue(&self) {
        match crate::conversation_inbox::pending_inputs(&self.db, &self.session_id).await {
            Ok(pending) => self.emit("queue", json!({ "pending_inputs": pending })),
            Err(error) => {
                tracing::warn!(session = %self.session_id, %error, "could not read input queue")
            }
        }
    }

    fn emit_metadata(&self) {
        let metadata = self.metadata.lock().unwrap().clone();
        self.emit(
            "metadata",
            serde_json::to_value(metadata).unwrap_or(Value::Null),
        );
    }

    fn replace_commands(&self, commands: Vec<Value>, emit: bool) {
        self.metadata.lock().unwrap().commands = commands;
        if emit {
            self.emit_metadata();
        }
    }

    fn replace_config_options(&mut self, config_options: Vec<Value>, emit: bool) {
        if let Some(mode) = config_options.iter().find_map(|option| {
            let is_mode = option.get("category").and_then(Value::as_str) == Some("mode")
                || option.get("id").and_then(Value::as_str) == Some("mode");
            is_mode
                .then(|| option.get("currentValue").and_then(Value::as_str))
                .flatten()
                .map(str::to_string)
        }) {
            self.current_mode = Some(mode);
        }
        self.metadata.lock().unwrap().config_options = config_options;
        if emit {
            self.emit_metadata();
        }
    }

    fn replace_modes(&mut self, modes: wire::SessionModeState, emit: bool) {
        self.current_mode = Some(modes.current_mode_id.clone());
        self.metadata.lock().unwrap().modes = modes.available_modes;
        if emit {
            self.emit_metadata();
        }
    }

    /// Bring the adapter-owned model/effort controls into line with Loom's
    /// resolved launch selectors. Claude's adapter, for example, forwards the
    /// `_meta` model to the SDK but independently seeds its config option from
    /// settings/defaults; going through the ordinary ACP config method gives
    /// both sides one acknowledged state before the first prompt.
    async fn reconcile_initial_config(
        &mut self,
        launch: &AcpLaunch,
        cmd_rx: &mut mpsc::Receiver<Command>,
    ) -> Result<()> {
        for (kind, desired) in launch_config_steps(launch) {
            let Some(selector) = launch_selector(kind) else {
                continue;
            };
            let options = self.metadata.lock().unwrap().config_options.clone();
            let Some(desired) = launch_config_value(launch, &options, selector, desired) else {
                continue;
            };
            let Some(matched) = crate::catalog::selectors::find(&options, selector) else {
                // The live session does not advertise this selector.
                continue;
            };
            let Some(raw) = crate::catalog::selectors::raw_value(&options, selector, &desired)
            else {
                continue;
            };
            if matched.current.as_deref() == Some(desired.as_str()) {
                continue;
            }

            let (prepared, _id) = self.prepare_request(
                method::SESSION_SET_CONFIG_OPTION,
                wire::set_config_option_params(&self.acp_session_id, &matched.id, raw),
            )?;
            let (result, error) = self
                .await_response(
                    Box::pin(prepared.block_task()),
                    method::SESSION_SET_CONFIG_OPTION,
                    launch.setup_timeout,
                    cmd_rx,
                )
                .await?;
            let result = result.ok_or_else(|| {
                anyhow!(
                    "session/set_config_option failed while applying launch {kind} '{desired}': {error:?}"
                )
            })?;
            let updated: wire::SetConfigOptionResult =
                serde_json::from_value(result).with_context(|| {
                    format!(
                        "session/set_config_option returned invalid launch {kind} state for '{desired}'"
                    )
                })?;
            self.replace_config_options(updated.config_options, false);
        }
        let options = self.metadata.lock().unwrap().config_options.clone();
        if let Some(model) = crate::catalog::selectors::current_model(&options) {
            crate::catalog::write_through(
                &self.db,
                &launch.harness,
                &model,
                &self.profile,
                &options,
            )
            .await;
        }
        Ok(())
    }

    // -- handshake ----------------------------------------------------------

    async fn handshake(
        &mut self,
        launch: &AcpLaunch,
        handoff: Option<Value>,
        cmd_rx: &mut mpsc::Receiver<Command>,
    ) -> Result<()> {
        let (prepared, _id) =
            self.prepare_request(method::INITIALIZE, wire::initialize_params(&launch.harness))?;
        let (res, err) = self
            .await_response(
                Box::pin(prepared.block_task()),
                method::INITIALIZE,
                launch.setup_timeout,
                cmd_rx,
            )
            .await?;
        let res = res.ok_or_else(|| anyhow!("initialize failed: {err:?}"))?;
        let init: wire::InitializeResult =
            serde_json::from_value(res).context("invalid ACP initialize response")?;
        validate_mcp_capabilities(launch, &init.agent_capabilities)?;
        // Antigravity steers through a plain `session/prompt` without
        // advertising anything, so the harness declaration folds in here:
        // the flag means "this adapter takes mid-turn input", whichever way.
        self.metadata.lock().unwrap().steering_supported =
            init.meta.steering.supported || self.steers_via_prompt();
        self.metadata.lock().unwrap().prompt_queueing_supported =
            init.agent_capabilities.meta.claude_code.prompt_queueing;

        match &launch.new_or_load {
            NewOrLoad::New { cwd, meta } => {
                let params = wire::new_session_params(
                    &cwd.to_string_lossy(),
                    &launch.mcp_servers,
                    &launch.additional_directories,
                    meta.as_ref(),
                );
                let mut attempts = 0;
                let (res, err) = loop {
                    let (prepared, _id) =
                        self.prepare_request(method::SESSION_NEW, params.clone())?;
                    let (res, err) = self
                        .await_response(
                            Box::pin(prepared.block_task()),
                            method::SESSION_NEW,
                            launch.setup_timeout,
                            cmd_rx,
                        )
                        .await?;
                    if res.is_none()
                        && err.as_ref().is_some_and(|error| {
                            retryable_setup_error(&launch.harness, &error.to_string())
                        })
                        && attempts < SETUP_READINESS_RETRIES
                    {
                        attempts += 1;
                        tokio::time::sleep(SETUP_READINESS_BACKOFF * attempts).await;
                        continue;
                    }
                    break (res, err);
                };
                let res = res.ok_or_else(|| anyhow!("session/new failed: {err:?}"))?;
                let ns: wire::NewSessionResult = serde_json::from_value(res)?;
                self.acp_session_id = ns.session_id.clone();
                if let Some(m) = ns.modes {
                    self.replace_modes(m, false);
                }
                if let Some(options) = ns.config_options {
                    self.replace_config_options(options, false);
                }
            }
            NewOrLoad::Load {
                acp_session_id,
                meta,
            } => {
                self.acp_session_id = acp_session_id.clone();
                // Continue the *existing* journal: seed the turn/seq cursor so
                // a post-load prompt opens a fresh turn instead of colliding
                // with `Task::fresh`'s zeroed counters (`turns_dispatched > 0`
                // then advances the turn on the next `start_turn`).
                let (max_turn, max_seq) = chat::max_turn_seq(&self.db, &self.session_id)
                    .await?
                    .unwrap_or((0, -1));
                self.current_turn = max_turn;
                self.next_seq = max_seq + 1;
                self.turns_dispatched = if max_seq < 0 { 0 } else { max_turn + 1 };
                // The adapter re-streams the whole conversation as `session/update`
                // notifications during the load — we already hold it — so suppress
                // re-journaling for the duration of the call.
                self.suppress_journal = true;
                let params = wire::load_session_params(
                    acp_session_id,
                    &launch.cwd.to_string_lossy(),
                    &launch.mcp_servers,
                    &launch.additional_directories,
                    meta.as_ref(),
                );
                // Full history replays synchronously before the response, so allow more time.
                let load_timeout = launch.setup_timeout.saturating_mul(4);
                let mut attempts = 0;
                let (res, err) = loop {
                    let (prepared, _id) =
                        self.prepare_request(method::SESSION_LOAD, params.clone())?;
                    let (res, err) = self
                        .await_response(
                            Box::pin(prepared.block_task()),
                            method::SESSION_LOAD,
                            load_timeout,
                            cmd_rx,
                        )
                        .await?;
                    if res.is_none()
                        && err.as_ref().is_some_and(|error| {
                            retryable_setup_error(&launch.harness, &error.to_string())
                        })
                        && attempts < SETUP_READINESS_RETRIES
                    {
                        attempts += 1;
                        // The failed attempt may have streamed part of the replay.
                        self.message_buf = None;
                        self.thought_buf = None;
                        self.tools.clear();
                        tokio::time::sleep(SETUP_READINESS_BACKOFF * attempts).await;
                        continue;
                    }
                    break (res, err);
                };
                self.suppress_journal = false;
                // Drop any consolidation the suppressed replay left half-open
                // so it can't flush stale history into a later turn.
                self.message_buf = None;
                self.thought_buf = None;
                self.tools.clear();
                if res.is_none() {
                    bail!("session/load failed: {err:?}");
                }
                if let Some(load) =
                    res.and_then(|r| serde_json::from_value::<wire::LoadSessionResult>(r).ok())
                {
                    if let Some(m) = load.modes {
                        self.replace_modes(m, false);
                    }
                    if let Some(options) = load.config_options {
                        self.replace_config_options(options, false);
                    }
                }
            }
        }
        session::set_acp(&self.db, &self.session_id, &self.acp_session_id).await?;

        self.reconcile_initial_config(launch, cmd_rx).await?;

        let available = mode_ids(&self.metadata.lock().unwrap().modes);
        if let Some(mode) = advertised_launch_mode(launch, &available) {
            let (prepared, _id) = self.prepare_request(
                method::SESSION_SET_MODE,
                wire::set_mode_params(&self.acp_session_id, mode),
            )?;
            let (result, error) = self
                .await_response(
                    Box::pin(prepared.block_task()),
                    method::SESSION_SET_MODE,
                    launch.setup_timeout,
                    cmd_rx,
                )
                .await?;
            if result.is_none() {
                bail!("session/set_mode failed: {error:?}");
            }
            self.current_mode = Some(mode.to_string());
        }
        if let Some(mode) = &self.current_mode {
            session::set_current_mode(&self.db, &self.session_id, mode).await?;
        }
        self.persist_metadata().await?;

        if let Some(goal) = &launch.goal {
            // The goal turn is the session's reorientation after a (re)spawn:
            // automatic delivery holds queued input back while it is fresh
            // (see `goal_turn_started`).
            self.goal_turn_started = Some(Instant::now());
            match handoff {
                Some(payload) => self.start_handoff_turn(goal.clone(), payload).await?,
                None => self.start_turn(goal.clone(), None, Vec::new()).await?,
            }
        }
        Ok(())
    }

    /// Await the response to a published setup request, pumping frames and
    /// setup commands while it is in flight. Interleaved notifications,
    /// permission requests, and other responses process normally. Used only
    /// during the synchronous handshake.
    async fn await_response(
        &mut self,
        sent: Awaiter,
        method_name: &str,
        timeout: Duration,
        cmd_rx: &mut mpsc::Receiver<Command>,
    ) -> Result<(Option<Value>, Option<Value>)> {
        let deadline = tokio::time::Instant::now() + timeout;
        let mut sent = sent;
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                bail!("timed out waiting for ACP {method_name} response after {timeout:?}");
            }
            tokio::select! {
                result = &mut sent => {
                    let _ = self.maybe_ack().await;
                    return match result {
                        Ok(value) => Ok((Some(value), None)),
                        Err(error) => Ok((None, Some(acp_error_value(&error)))),
                    };
                }
                frame = self.frames.recv() => match frame {
                    Some(frame) => {
                        if matches!(frame.message, FrameMessage::Ended) {
                            let _ = frame.done.send(());
                            bail!("relay closed during handshake");
                        }
                        self.process_frame(frame).await;
                        if self.journal_replay_needed() {
                            bail!("journal replay is needed");
                        }
                        let _ = self.maybe_ack().await;
                    }
                    None => bail!("relay closed during handshake"),
                },
                cmd = cmd_rx.recv() => match cmd {
                    Some(cmd) => self.on_setup_command(cmd).await,
                    None => bail!("ACP session setup was stopped"),
                },
                _ = tokio::time::sleep_until(deadline) => {
                    bail!("timed out waiting for ACP {method_name} response after {timeout:?}")
                }
            }
        }
    }

    /// During initialize/new/load, only permission answers are safe to drive
    /// — a replayed open permission can be a prerequisite for the
    /// `session/load` response itself. Reject other controls immediately
    /// rather than queue them behind setup or send an empty provider session id.
    async fn on_setup_command(&mut self, cmd: Command) {
        let setup_error = || anyhow!("ACP session setup is still in progress");
        match cmd {
            Command::Subscribe { reply } => {
                let _ = reply.send(self.subscription());
            }
            Command::AnswerPermission {
                request_id,
                option_id,
                by,
                reply,
            } => {
                let answer = self.answer_permission(&request_id, &option_id, &by).await;
                let _ = reply.send(answer);
            }
            Command::Prompt { reply, .. }
            | Command::ForcePending { reply, .. }
            | Command::NotifyPending { reply } => {
                let _ = reply.send(Err(setup_error()));
            }
            Command::NotifyQueue { reply } => {
                let _ = reply.send(Err(setup_error()));
            }
            Command::RetractPending { reply, .. } => {
                let _ = reply.send(Err(setup_error()));
            }
            Command::DeferPending { reply, .. } => {
                let _ = reply.send(Err(setup_error()));
            }
            Command::Cancel { reply } | Command::SetMode { reply, .. } => {
                let _ = reply.send(Err(setup_error()));
            }
            Command::SetConfigOption { reply, .. } => {
                let _ = reply.send(Err(setup_error()));
            }
            Command::PrepareHandoff { reply } => {
                let _ = reply.send(Err(setup_error()));
            }
        }
    }

    // -- main loop ----------------------------------------------------------

    async fn run(mut self, mut cmd_rx: mpsc::Receiver<Command>) {
        if !self.turn_live
            && self
                .inflight_delivery
                .as_ref()
                .is_some_and(is_agent_queued_prompt)
        {
            if let Err(error) = self.activate_queued_prompt().await {
                tracing::error!(session = %self.session_id, %error, "could not recover agent-queued prompt");
                self.journal_failed = true;
            }
        }
        let mut handoff_reply = None;
        let mut ack_tick = tokio::time::interval(ACK_FLUSH_INTERVAL);
        ack_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // Consume interval's immediate first tick; the handshake already
        // flushed everything safe before the main loop starts.
        ack_tick.tick().await;
        let mut inbox_tick = tokio::time::interval(Duration::from_secs(1));
        inbox_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let stop_reason = loop {
            if self.journal_replay_needed() {
                break TaskStopReason::JournalFailure;
            }
            tokio::select! {
                frame = self.frames.recv() => match frame {
                    Some(frame) => {
                        if matches!(frame.message, FrameMessage::Ended) {
                            // The pipeline's last frame: everything before it
                            // is journaled, and nothing can arrive after it.
                            let _ = frame.done.send(());
                            let status = *self.bridge.exit_status.lock().unwrap();
                            break match status {
                                Some(status) => TaskStopReason::AgentExit { status },
                                None => TaskStopReason::RelayClosed,
                            };
                        }
                        self.touch_activity(frame.seq).await;
                        self.process_frame(frame).await;
                        if self.journal_replay_needed() {
                            break TaskStopReason::JournalFailure;
                        }
                    }
                    None => match *self.bridge.exit_status.lock().unwrap() {
                        Some(status) => break TaskStopReason::AgentExit { status },
                        None => break TaskStopReason::RelayClosed,
                    },
                },
                cmd = cmd_rx.recv() => match cmd {
                    Some(Command::PrepareHandoff { reply }) => {
                        let pending = crate::conversation_inbox::pending_inputs(&self.db, &self.session_id).await;
                        match pending {
                            Err(error) => {
                                let _ = reply.send(Err(error));
                            }
                            Ok(pending) if self.turn_live || !pending.is_empty() => {
                                let _ = reply.send(Err(anyhow!("cannot hand off while a turn or queued prompt is active")));
                            }
                            Ok(_) => match chat::max_turn_seq(&self.db, &self.session_id).await {
                                Ok(snapshot) => {
                                    handoff_reply = Some((reply, snapshot));
                                    break TaskStopReason::Handoff;
                                }
                                Err(error) => {
                                    let _ = reply.send(Err(error));
                                }
                            },
                        }
                    }
                    Some(c) => {
                        self.on_command(c).await;
                        if self.journal_replay_needed() {
                            break TaskStopReason::JournalFailure;
                        }
                    }
                    None => break TaskStopReason::CommandChannelClosed,
                },
                _ = ack_tick.tick() => {
                    if let Err(e) = self.maybe_ack().await {
                        tracing::warn!(session = %self.session_id, error = %e, "acp ack failed");
                    }
                },
                _ = inbox_tick.tick() => {
                    if let Err(error) = self.dispatch_queued_input(InputDispatch::Automatic).await {
                        tracing::error!(session = %self.session_id, %error, "could not deliver queued input");
                    }
                },
            }
        };
        // Release the registry slot *before* touching the row: a session must
        // never be both `orphaned` and live, or adoption refuses it and the
        // repair sweep skips it, leaving no way back. `remove_own` also
        // reports whether this task was still the session's driver.
        let owns_registry_slot = self.registry.remove_own(&self.session_id, self.generation);
        let failure_message = stop_reason.failure_message();
        if let Some(message) = &failure_message {
            if owns_registry_slot && self.still_the_durable_driver().await {
                if let TaskStopReason::AgentExit { .. } = stop_reason {
                    self.on_failure(message).await;
                } else {
                    tracing::warn!(session = %self.session_id, reason = message, "acp task failed");
                }
                crate::status::record_acp_failure(
                    &self.db,
                    &self.bus,
                    &self.session_id,
                    self.driver_epoch,
                    message,
                )
                .await;
            } else {
                tracing::info!(
                    session = %self.session_id,
                    epoch = self.driver_epoch,
                    reason = ?stop_reason,
                    "superseded acp task exited without detaching its former session"
                );
            }
        }
        if let Some((reply, snapshot)) = handoff_reply {
            let _ = reply.send(Ok(snapshot));
        }
        tracing::info!(
            session = %self.session_id,
            relay = %self.relay_name,
            reason = ?stop_reason,
            "acp task stopped"
        );
        // Dropping a published request's awaiter asks the peer to cancel the
        // still-outstanding request, and some exits must not: a journal
        // failure detaches precisely so the relay's backlog survives for
        // Adopt to replay, and a cancel sent here would tell a healthy
        // adapter to abandon the turn that replay is meant to settle. The
        // responses no longer matter to this process, so leak the awaiters
        // rather than let their drops speak — a handful of futures that die
        // with the process anyway.
        let leaked = std::mem::take(&mut self.awaits)
            .into_inner()
            .unwrap_or_default();
        std::mem::forget(leaked);
    }

    /// Whether this task still owns the durable ACP driver claim.
    async fn still_the_durable_driver(&self) -> bool {
        match session::get(&self.db, &self.session_id).await {
            Ok(Some(session)) => session.acp_driver_epoch == self.driver_epoch,
            Ok(None) => false,
            Err(error) => {
                tracing::warn!(session = %self.session_id, %error,
                    "could not confirm the ACP driver claim on exit");
                true
            }
        }
    }

    fn journal_replay_needed(&self) -> bool {
        if !self.journal_failed {
            return false;
        }
        tracing::warn!(
            session = %self.session_id,
            acked = self.acked,
            "acp task yielding after journal failure so the durable relay backlog can replay"
        );
        true
    }

    /// Stamp `last_activity_at`, the signal the staleness monitor reads,
    /// throttled to [`ACTIVITY_TOUCH_INTERVAL`].
    ///
    /// Turn boundaries are too coarse a signal — a turn can run for hours —
    /// so this stamps on live frame receipt instead; a wedged turn still goes
    /// stale. Exclude history from `session/load` and frames the relay had
    /// already spooled when reattachment probed it. Output produced after the
    /// probe counts as activity even if it arrived during attachment.
    async fn touch_activity(&mut self, seq: u64) {
        if seq <= self.activity_replay_through || self.suppress_journal {
            return;
        }
        let now = Instant::now();
        if self
            .last_activity_touch
            .is_some_and(|last| now.duration_since(last) < ACTIVITY_TOUCH_INTERVAL)
        {
            return;
        }
        self.last_activity_touch = Some(now);
        if let Err(e) = session::touch(&self.db, &self.session_id).await {
            tracing::warn!(session = %self.session_id, error = %e, "could not stamp session activity");
        }
    }

    /// Process one accepted connection frame, then release the connection's
    /// event loop through the done signal so the next frame can flow.
    async fn process_frame(&mut self, frame: Frame) {
        let Frame { seq, message, done } = frame;
        self.highest_seq = seq;
        match message {
            FrameMessage::Notification {
                method: name,
                params,
            } => {
                if name == method::SESSION_UPDATE {
                    if let Err(e) = self.handle_notification(seq, params).await {
                        tracing::warn!(session = %self.session_id, error = %e, "bad session/update");
                    }
                }
            }
            FrameMessage::Request {
                id,
                params,
                responder,
                ..
            } => {
                // Only permission requests reach the task; the connection
                // answers every other agent request as unsupported.
                if let Err(e) = self.handle_permission(seq, id, params, responder).await {
                    tracing::warn!(session = %self.session_id, error = %e, "bad request_permission");
                }
            }
            FrameMessage::Response { id, raw, router } => {
                let key = id_key(&id);
                self.handle_response(seq, key, raw, router).await;
            }
            // The loops intercept the sentinel before dispatching it; an
            // Ended frame reaching here would mean the pipeline reordered.
            FrameMessage::Ended => {
                tracing::error!(session = %self.session_id, "end-of-stream sentinel dispatched twice");
            }
        }
        let _ = done.send(());
    }

    // -- session/update handling -------------------------------------------

    async fn handle_notification(&mut self, seq: u64, params: Value) -> Result<()> {
        let notif: SessionNotification = serde_json::from_value(params)?;
        match notif.update {
            SessionUpdate::UserMessageChunk => {
                // Never journaled — see the module doc's `user_message` entry.
            }
            SessionUpdate::AgentMessageChunk { content } => {
                if let Some(t) = content.text().map(str::to_string) {
                    self.on_chunk(kind::AGENT_MESSAGE, &t, seq).await;
                }
            }
            SessionUpdate::AgentThoughtChunk { content } => {
                if let Some(t) = content.text().map(str::to_string) {
                    self.on_chunk(kind::THOUGHT, &t, seq).await;
                }
            }
            SessionUpdate::ToolCall(tc) => {
                self.flush_buf().await;
                self.on_tool(seq, tc).await;
            }
            SessionUpdate::ToolCallUpdate(tc) => {
                // Updates describe an already-open tool. They can arrive while
                // prose is streaming and do not start a new prose block.
                // If the adapter omitted the initial call, this is its first
                // observable tool boundary after all.
                if !self.tools.contains_key(&tc.tool_call_id) {
                    self.flush_buf().await;
                }
                self.on_tool(seq, tc).await;
            }
            SessionUpdate::Plan(p) => {
                self.flush_buf().await;
                let entries: Vec<Value> = p
                    .entries
                    .iter()
                    .map(|e| json!({ "content": e.content.clone(), "status": e.status.clone() }))
                    .collect();
                self.journal_block(kind::PLAN, json!({ "entries": entries }))
                    .await;
            }
            SessionUpdate::CurrentModeUpdate { current_mode_id } => {
                self.flush_buf().await;
                if self.current_mode.as_deref() != Some(current_mode_id.as_str()) {
                    self.current_mode = Some(current_mode_id.clone());
                    let _ = session::set_current_mode(&self.db, &self.session_id, &current_mode_id)
                        .await;
                    self.journal_block(
                        kind::MODE_CHANGE,
                        json!({ "mode_id": current_mode_id, "by": Value::Null }),
                    )
                    .await;
                }
            }
            SessionUpdate::UsageUpdate {
                used,
                size,
                cost,
                meta,
            } => {
                // Usage is metadata, not a prose boundary: flushing here would
                // split replies into tiny blocks on a chatty adapter. Ignore a
                // malformed update (missing a context field) rather than
                // publish a misleading 0/0 meter.
                //
                // Exception: claude-agent-acp's cost-bearing task-notification
                // has no `session/prompt` response to close it, so without
                // this marker its prose sits unflushed until the next boundary.
                let closes_task_notification = cost.is_some()
                    && meta
                        .claude_origin
                        .as_ref()
                        .is_some_and(|origin| origin.kind == "task-notification");
                if let (Some(used), Some(size)) = (used, size) {
                    let usage = AcpUsage {
                        used,
                        size,
                        cost: cost.map(|cost| AcpCost {
                            amount: cost.amount,
                            currency: cost.currency,
                        }),
                    };
                    self.journal_block(
                        kind::USAGE,
                        serde_json::to_value(usage).unwrap_or(Value::Null),
                    )
                    .await;
                }
                if closes_task_notification {
                    self.flush_buf().await;
                    // A late delta would show the browser a live continuation,
                    // but the original prompt already ended; mirror that
                    // durable truth without writing a second `turn_end`.
                    if !self.turn_live {
                        self.emit(
                            "turn",
                            json!({
                                "turn": self.current_turn,
                                "state": "ended",
                                "stop_reason": "end_turn",
                            }),
                        );
                    }
                }
            }
            SessionUpdate::SessionInfoUpdate { meta } => {
                let status = meta
                    .codex
                    .and_then(|codex| codex.thread_status)
                    .map(|s| s.kind);
                if self.external_turn && matches!(status.as_deref(), Some("idle" | "systemError")) {
                    self.external_turn = false;
                    let reason = if status.as_deref() == Some("systemError") {
                        "error"
                    } else {
                        "end_turn"
                    };
                    self.on_turn_end(
                        self.current_turn,
                        Some(json!({ "stopReason": reason })),
                        None,
                        TurnEndSource::Synthetic,
                    )
                    .await;
                }
            }
            SessionUpdate::AvailableCommandsUpdate { available_commands } => {
                self.replace_commands(available_commands, true);
                if let Err(error) = self.persist_metadata().await {
                    tracing::warn!(session = %self.session_id, %error, "failed to persist acp metadata");
                }
            }
            SessionUpdate::ConfigOptionUpdate { config_options } => {
                self.replace_config_options(config_options, true);
                if let Err(error) = self.persist_metadata().await {
                    tracing::warn!(session = %self.session_id, %error, "failed to persist acp metadata");
                }
                if let Some(mode) = &self.current_mode {
                    let _ = session::set_current_mode(&self.db, &self.session_id, mode).await;
                }
            }
            SessionUpdate::Other => {}
        }
        Ok(())
    }

    async fn on_chunk(&mut self, kind: &'static str, text: &str, seq: u64) {
        // Pi can alternate thought and prose deltas within one assistant
        // message. A kind switch alone is not a message boundary.
        let slot = match kind {
            kind::AGENT_MESSAGE => &mut self.message_buf,
            kind::THOUGHT => &mut self.thought_buf,
            _ => return,
        };
        let b = slot.get_or_insert_with(|| ChunkBuf {
            kind,
            text: String::new(),
            first_seq: seq,
        });
        b.text.push_str(text);
        self.emit(
            "delta",
            json!({ "turn": self.current_turn, "kind": kind, "text": text }),
        );
    }

    async fn flush_buf(&mut self) {
        let mut buffers: Vec<_> = [self.message_buf.take(), self.thought_buf.take()]
            .into_iter()
            .flatten()
            .collect();
        buffers.sort_by_key(|b| b.first_seq);
        for b in buffers {
            let (kind, payload) = match b.kind {
                kind::AGENT_MESSAGE
                    if self
                        .pending_interrupt_notice_through
                        .is_some_and(|through| self.current_turn <= through)
                        && b.text.trim() == ADAPTER_INTERRUPT_NOTICE =>
                {
                    self.pending_interrupt_notice_through = None;
                    // Journal an empty block so the ordinary `block` SSE clears the
                    // already-streamed shadow in connected browsers. Empty agent
                    // prose is ignored by the renderer and handoff history.
                    (kind::AGENT_MESSAGE, json!({ "text": "" }))
                }
                kind::AGENT_MESSAGE => (kind::AGENT_MESSAGE, json!({ "text": b.text })),
                kind::THOUGHT => (kind::THOUGHT, json!({ "text": b.text, "ms": Value::Null })),
                _ => continue,
            };
            self.journal_block(kind, payload).await;
        }
    }

    async fn on_tool(&mut self, seq: u64, tc: ToolCall) {
        let mut tool = self
            .tools
            .remove(&tc.tool_call_id)
            .unwrap_or_else(|| LiveTool::new(&tc.tool_call_id, seq));
        tool.merge(&tc);
        let should_journal = tool.is_terminal()
            && !chat::tool_call_exists(&self.db, &self.session_id, &tool.id)
                .await
                .unwrap_or(false);
        if should_journal && !self.suppress_journal {
            images::capture_linked_images(&mut tool.content, &self.work_dir).await;
        }
        self.emit("tool", tool.sse(self.current_turn));
        if tool.is_terminal() {
            if should_journal {
                let payload = tool.block_payload();
                self.journal_block(kind::TOOL_CALL, payload).await;
            }
            // Terminal: dropped from the live map.
        } else {
            self.tools.insert(tool.id.clone(), tool);
        }
    }

    // -- responses / turn state machine ------------------------------------

    async fn handle_response(
        &mut self,
        seq: u64,
        id: String,
        raw: Result<Value, agent_client_protocol::Error>,
        router: Option<ResponseRouter<Value>>,
    ) {
        // Wake the awaiter this response was routed to (if the request came
        // from this connection), passing the peer's result through verbatim,
        // and let the held future die completed.
        if let Some(router) = router {
            let _ = router.route_with_result(raw.clone());
            self.awaits.lock().unwrap().remove(&id);
        }
        let (result, error) = match raw {
            Ok(value) => (Some(value), None),
            Err(error) => (None, Some(acp_error_value(&error))),
        };
        if self
            .inflight_delivery
            .as_ref()
            .is_some_and(|steer| steer.item.input_request_id.as_deref() == Some(id.as_str()))
        {
            if self
                .inflight_delivery
                .as_ref()
                .is_some_and(is_agent_queued_prompt)
                && error.is_none()
            {
                self.deferred_queued_response = Some((seq, DeferredResponse { result, error }));
                return;
            }
            if let Err(error) = self
                .handle_input_delivery_response(result.clone(), error.clone())
                .await
            {
                tracing::error!(session = %self.session_id, %error, "could not settle ACP steering");
                self.journal_failed = true;
                return;
            }
            if let Some((_, response)) = self.deferred_prompt_response.take() {
                if let Some((_, turn)) = self.inflight_prompt {
                    let (result, error) = response.split();
                    self.on_turn_end(turn, result, error, TurnEndSource::MatchingPromptResponse)
                        .await;
                }
            }
            return;
        }
        if let Some(pending) = self.pending_mode.remove(&id) {
            let result = if let Some(error) = &error {
                Err(anyhow!("session/set_mode failed: {error}"))
            } else {
                if self.current_mode.as_deref() != Some(pending.mode_id.as_str()) {
                    self.current_mode = Some(pending.mode_id.clone());
                    let _ = session::set_current_mode(&self.db, &self.session_id, &pending.mode_id)
                        .await;
                    let by = pending.by.map(Value::from).unwrap_or(Value::Null);
                    self.journal_block(
                        kind::MODE_CHANGE,
                        json!({ "mode_id": pending.mode_id, "by": by }),
                    )
                    .await;
                }
                Ok(())
            };
            let _ = pending.reply.send(result);
            return;
        }
        if let Some(reply) = self.pending_config.remove(&id) {
            let result = if let Some(error) = &error {
                Err(anyhow!("session/set_config_option failed: {error}"))
            } else {
                match result
                    .clone()
                    .and_then(|v| serde_json::from_value::<wire::SetConfigOptionResult>(v).ok())
                {
                    Some(updated) => {
                        self.replace_config_options(updated.config_options, true);
                        let persisted = self.persist_metadata().await;
                        if let Some(mode) = &self.current_mode {
                            let _ =
                                session::set_current_mode(&self.db, &self.session_id, mode).await;
                        }
                        match persisted {
                            Ok(()) => Ok(self.metadata.lock().unwrap().clone()),
                            Err(error) => Err(error),
                        }
                    }
                    None => Err(anyhow!(
                        "session/set_config_option returned an invalid response"
                    )),
                }
            };
            let _ = reply.send(result);
            return;
        }
        if let Some((pid, turn)) = self.inflight_prompt.clone() {
            if id == pid {
                if self.inflight_delivery.as_ref().is_some_and(|delivery| {
                    // A steering response can race the turn's own prompt
                    // response; hold the turn open until the steer's
                    // disposition is known. A queued prompt is different: its
                    // response *is* the next turn's boundary.
                    !matches!(delivery.kind, InputDeliveryKind::QueuedPrompt)
                }) {
                    self.deferred_prompt_response = Some((seq, DeferredResponse { result, error }));
                    return;
                }
                self.on_turn_end(turn, result, error, TurnEndSource::MatchingPromptResponse)
                    .await;
            }
        }
        // Other responses need no follow-up.
    }

    async fn settle_inflight_inbox(
        &mut self,
        settlement: crate::conversation_inbox::InboxClaimSettlement,
        reason: &'static str,
    ) {
        let Some(inflight) = self.inflight_inbox.take() else {
            return;
        };
        let settled = crate::conversation_inbox::settle_conversation_inbox_claim(
            &self.db,
            &inflight.delivery_key,
            &inflight.claim_token,
            &self.session_id,
            settlement,
        )
        .await;
        // Local ownership ends at a real response or synthetic cancellation
        // regardless of SQLite success. The durable row can then age into
        // recovery instead of a registered-but-idle task fencing it forever.
        drop(inflight.active_claim);
        match settled {
            Ok(true) => {}
            Ok(false) => {
                tracing::warn!(
                    session = %self.session_id,
                    delivery_key = %inflight.delivery_key,
                    %reason,
                    "protected inbox turn no longer owns its inbox claim at settlement"
                );
            }
            Err(error) => {
                tracing::error!(
                    session = %self.session_id,
                    delivery_key = %inflight.delivery_key,
                    %reason,
                    %error,
                    "could not settle protected inbox feedback"
                );
            }
        }
    }

    async fn on_turn_end(
        &mut self,
        turn: i64,
        result: Option<Value>,
        error: Option<Value>,
        source: TurnEndSource,
    ) {
        // A provider-synthesized turn end is not an adapter acknowledgement:
        // settle before going idle. Reviews can retry or rehome; journaled
        // session updates stay consumed. Stop consumes either kind of input.
        let settlement = source.inbox_claim_settlement();
        if settlement == crate::conversation_inbox::InboxClaimSettlement::Abandoned {
            self.settle_inflight_inbox(settlement, "synthetic turn settlement")
                .await;
        }
        self.current_turn = turn;
        self.flush_buf().await;
        // Flush any tool still live at turn end (mapped to `cancelled`).
        let live: Vec<LiveTool> = self.tools.drain().map(|(_, t)| t).collect();
        for t in live {
            if !chat::tool_call_exists(&self.db, &self.session_id, &t.id)
                .await
                .unwrap_or(false)
            {
                self.journal_block(kind::TOOL_CALL, t.block_payload()).await;
            }
        }
        let stop = result
            .as_ref()
            .and_then(|r| serde_json::from_value::<wire::PromptResult>(r.clone()).ok())
            .map(|p| p.stop_reason)
            .unwrap_or_else(|| {
                if error.is_some() {
                    "error".to_string()
                } else {
                    "end_turn".to_string()
                }
            });
        if !chat::has_turn_end(&self.db, &self.session_id, turn)
            .await
            .unwrap_or(false)
        {
            let mut payload = json!({ "stop_reason": stop });
            if source == TurnEndSource::UpdatePolicyCancellation {
                payload["cancelled_by"] = json!("update_policy");
            }
            self.journal_block(kind::TURN_END, payload).await;
        }
        if settlement != crate::conversation_inbox::InboxClaimSettlement::Abandoned {
            let reason = match source {
                TurnEndSource::MatchingPromptResponse => "matching ACP prompt response",
                TurnEndSource::UserCancellation => "authoritative user cancellation",
                TurnEndSource::UpdatePolicyCancellation => "session update interruption",
                TurnEndSource::Synthetic => unreachable!("abandoned settlements run above"),
            };
            self.settle_inflight_inbox(settlement, reason).await;
        }
        self.finish_turn_state(turn, &stop).await;
    }

    async fn finish_turn_state(&mut self, turn: i64, stop: &str) {
        // Settle the durable turn state *before* signalling the end over SSE, so a
        // client that reacts to the event sees a consistent `live_turn`.
        self.turn_live = false;
        self.goal_turn_started = None;
        self.compaction_turn = false;
        self.inflight_prompt = None;
        self.external_turn = false;
        self.effective_mode = None;
        let _ = session::set_inflight(&self.db, &self.session_id, None).await;
        self.emit(
            "turn",
            json!({ "turn": turn, "state": "ended", "stop_reason": stop }),
        );

        // Turn end ⇒ the `idle` lifecycle edge: stamp the quiet `idle` mark (the
        // "resting, no one needed" state). Mirrors the terminal path's `Stop` hook.
        crate::status::record_acp_lifecycle(&self.db, &self.bus, &self.session_id, "idle").await;

        // Stop is a user-owned boundary. In particular, do not immediately
        // turn feedback they have not seen acknowledged into another running
        // turn; leave the durable queue visible until they explicitly send it.
        if stop == "cancelled" {
            return;
        }

        if self
            .inflight_delivery
            .as_ref()
            .is_some_and(is_agent_queued_prompt)
        {
            if let Err(error) = Box::pin(self.activate_queued_prompt()).await {
                tracing::error!(session = %self.session_id, %error, "could not activate agent-queued prompt");
                self.journal_failed = true;
            }
            return;
        }

        self.dispatch_pending_inputs().await;
    }

    async fn claim_pending_review(
        &self,
    ) -> Option<(crate::conversation_inbox::InboxItem, ActiveInboxClaim)> {
        if self.automatic_dispatch_paused {
            return None;
        }
        if self.refuse_if_turn_capped().await.is_err() {
            return None;
        }
        let active_claim = self
            .registry
            .activate_inbox_claim(&self.session_id, self.generation)?;
        let item = match crate::conversation_inbox::claim_review(
            &self.db,
            &self.branch_id,
            &self.session_id,
            Some(active_claim.owner()),
            |session, owner| self.registry.is_claim_owner_live(session, owner),
        )
        .await
        {
            Ok(item) => item,
            Err(error) => {
                tracing::error!(
                    session = %self.session_id,
                    %error,
                    "could not claim protected inbox feedback"
                );
                return None;
            }
        };
        item.map(|item| (item, active_claim))
    }

    async fn dispatch_claimed_inbox(
        &mut self,
        item: crate::conversation_inbox::InboxItem,
        active_claim: ActiveInboxClaim,
    ) -> bool {
        match self.start_inbox_turn(&item, Some(active_claim), None).await {
            Ok(outcome) if outcome.blocks_followup_dispatch() => {
                if let crate::conversation_inbox::InboxTurnStartOutcome::TransportWrittenUnpersisted {
                    error,
                } = outcome
                {
                    tracing::error!(
                        session = %self.session_id,
                        delivery_key = %item.delivery_key,
                        %error,
                        "holding protected inbox turn after post-write persistence failure"
                    );
                }
                true
            }
            Ok(crate::conversation_inbox::InboxTurnStartOutcome::ClaimLostBeforeWrite) => {
                tracing::warn!(
                    session = %self.session_id,
                    delivery_key = %item.delivery_key,
                    "protected inbox claim was lost before relay write"
                );
                false
            }
            Ok(crate::conversation_inbox::InboxTurnStartOutcome::TransportNotWritten { error })
            | Err(error) => {
                let released = crate::conversation_inbox::release_conversation_inbox(
                    &self.db,
                    &item.delivery_key,
                    &item.claim_token,
                )
                .await;
                tracing::error!(
                    session = %self.session_id,
                    delivery_key = %item.delivery_key,
                    %error,
                    "could not start protected inbox feedback turn"
                );
                if let Err(release_error) = released {
                    tracing::error!(
                        session = %self.session_id,
                        delivery_key = %item.delivery_key,
                        error = %release_error,
                        "could not release protected inbox feedback after dispatch failure"
                    );
                }
                // The relay write did not happen, so no live turn exists and
                // releasing the protected claim is safe.
                false
            }
            Ok(crate::conversation_inbox::InboxTurnStartOutcome::Persisted)
            | Ok(crate::conversation_inbox::InboxTurnStartOutcome::TransportWrittenUnpersisted {
                ..
            }) => unreachable!("held inbox outcomes matched the dispatch gate"),
        }
    }

    async fn dispatch_review_inbox(&mut self) -> bool {
        let Some((item, active_claim)) = self.claim_pending_review().await else {
            return false;
        };
        self.dispatch_claimed_inbox(item, active_claim).await
    }

    async fn dispatch_pending_inputs(&mut self) {
        if !self.registry.is_current(&self.session_id, self.generation)
            || self.automatic_dispatch_paused
        {
            return;
        }
        if self.dispatch_review_inbox().await {
            return;
        }
        if let Err(error) = self.dispatch_queued_input(InputDispatch::Automatic).await {
            tracing::error!(session = %self.session_id, %error, "could not deliver queued input");
        }
    }

    async fn force_queued_input(&mut self, key: Option<&str>) -> Result<PromptAck> {
        let pending = crate::conversation_inbox::pending_inputs(&self.db, &self.session_id).await?;
        let selected = pending
            .iter()
            .find(|input| key.is_none_or(|key| input.delivery_key == key))
            .ok_or_else(|| anyhow!("this input is no longer queued"))?;
        if selected.state != "queued" {
            bail!("this input is already being delivered to the agent");
        }
        if self.compaction_turn {
            return Ok(PromptAck {
                queued: true,
                turn: Some(self.current_turn),
            });
        }
        if !self
            .dispatch_queued_input(InputDispatch::Force(&selected.delivery_key))
            .await?
        {
            bail!("this input is no longer queued");
        }
        Ok(PromptAck {
            queued: false,
            turn: Some(self.current_turn),
        })
    }

    async fn dispatch_queued_input(&mut self, delivery: InputDispatch<'_>) -> Result<bool> {
        let forced_key = match delivery {
            InputDispatch::Automatic => None,
            InputDispatch::Force(key) => Some(key),
        };
        if self.inflight_delivery.is_some() && forced_key.is_none() {
            return Ok(false);
        }
        if (forced_key.is_none() && self.automatic_dispatch_paused)
            || self.compaction_turn
            || (forced_key.is_none()
                && self
                    .inflight_inbox
                    .as_ref()
                    .is_some_and(|inflight| inflight.review_id.is_some()))
            || !self.registry.is_current(&self.session_id, self.generation)
        {
            return Ok(false);
        }
        let interrupt = self.turn_live;
        let agent_delivery = interrupt
            && forced_key.is_none()
            && {
                let metadata = self.metadata.lock().unwrap();
                metadata.steering_supported || metadata.prompt_queueing_supported
            }
            && self.input_delivery_unavailable_turn != Some(self.current_turn);
        if !agent_delivery
            && forced_key.is_none()
            && self
                .goal_turn_started
                .is_some_and(|started| started.elapsed() < GOAL_TURN_GRACE)
        {
            return Ok(false);
        }
        if interrupt
            && !agent_delivery
            && forced_key.is_none()
            && !crate::conversation_inbox::has_due_input(
                &self.db,
                &self.session_id,
                self.inflight_inbox
                    .as_ref()
                    .map(|inflight| inflight.delivery_key.as_str()),
            )
            .await?
        {
            return Ok(false);
        }
        self.refuse_if_turn_capped().await?;
        let active_claim = self
            .registry
            .activate_inbox_claim(&self.session_id, self.generation)
            .ok_or_else(|| anyhow!("session task cannot claim queued input"))?;
        let Some(mut item) = crate::conversation_inbox::claim_input(
            &self.db,
            &self.branch_id,
            &self.session_id,
            Some(active_claim.owner()),
            |session, owner| self.registry.is_claim_owner_live(session, owner),
            interrupt && forced_key.is_none() && !agent_delivery,
            forced_key,
        )
        .await?
        else {
            return Ok(false);
        };
        if agent_delivery && !is_compaction_prompt(&item.payload) {
            return self.start_input_delivery(item, active_claim).await;
        }
        if agent_delivery {
            // Slash commands that mutate context need an ordinary prompt boundary.
            self.input_delivery_unavailable_turn = Some(self.current_turn);
            crate::conversation_inbox::release_conversation_inbox(
                &self.db,
                &item.delivery_key,
                &item.claim_token,
            )
            .await?;
            return Ok(false);
        }
        self.emit_queue().await;
        if self.turn_live {
            if let Err(error) =
                Box::pin(self.cancel_live_turn(TurnEndSource::UpdatePolicyCancellation)).await
            {
                crate::conversation_inbox::release_conversation_inbox(
                    &self.db,
                    &item.delivery_key,
                    &item.claim_token,
                )
                .await?;
                return Err(error);
            }
        }
        // A person who chose Stop & send meant to stop the work. Any other
        // interruption, including a queued prompt that outwaited its deadline,
        // should not read to the agent as a request to abandon its task.
        if interrupt && (forced_key.is_none() || item.author.is_none()) {
            item.payload.push_str("\n\nYour previous turn was interrupted to deliver this message. Incorporate it and continue your task.");
        }
        let started = self.dispatch_claimed_inbox(item, active_claim).await;
        self.emit_queue().await;
        if !started {
            bail!("could not start queued input");
        }
        Ok(true)
    }

    async fn activate_queued_prompt(&mut self) -> Result<()> {
        let delivery = self
            .inflight_delivery
            .take()
            .context("no agent-queued input")?;
        let request_id = delivery
            .item
            .input_request_id
            .clone()
            .context("queued request id is missing")?;
        let outcome = self
            .start_inbox_turn(&delivery.item, delivery.active_claim, Some(request_id))
            .await?;
        anyhow::ensure!(
            matches!(
                outcome,
                crate::conversation_inbox::InboxTurnStartOutcome::Persisted
            ),
            "could not journal agent-queued prompt: {outcome:?}"
        );
        self.emit_queue().await;
        if let Some((_, response)) = self.deferred_queued_response.take() {
            let (result, error) = response.split();
            Box::pin(self.on_turn_end(
                self.current_turn,
                result,
                error,
                TurnEndSource::MatchingPromptResponse,
            ))
            .await;
        }
        Ok(())
    }

    async fn start_input_delivery(
        &mut self,
        mut item: crate::conversation_inbox::InboxItem,
        active_claim: ActiveInboxClaim,
    ) -> Result<bool> {
        let resources: Vec<Value> = serde_json::from_str(&item.resources)?;
        let kind = if self.metadata.lock().unwrap().prompt_queueing_supported {
            InputDeliveryKind::QueuedPrompt
        } else if self.steers_via_prompt() {
            InputDeliveryKind::PromptSteering
        } else {
            InputDeliveryKind::SteeringMethod
        };
        let method = kind.method();
        let mut params = wire::prompt_params(&self.acp_session_id, &item.payload, &resources);
        if kind == InputDeliveryKind::SteeringMethod {
            params["_meta"] = json!({ "steering": { "idleBehavior": "promptRequired" } });
        }
        let (prepared, id) = self.prepare_request(method, params)?;
        if !crate::conversation_inbox::prepare_input_delivery(
            &self.db,
            &item,
            &self.session_id,
            &id,
            self.current_turn,
            method,
        )
        .await?
        {
            crate::conversation_inbox::release_conversation_inbox(
                &self.db,
                &item.delivery_key,
                &item.claim_token,
            )
            .await?;
            return Ok(false);
        }
        item.input_request_id = Some(id.clone());
        item.input_turn = Some(self.current_turn);
        item.input_method = Some(method.to_string());
        // Once a write is attempted, a transport failure is ambiguous. Retain
        // the durable request rather than cancelling and replaying its input.
        self.inflight_delivery = Some(InflightDelivery {
            item,
            active_claim: Some(active_claim),
            kind,
        });
        self.emit_queue().await;
        self.publish_request(id, prepared);
        Ok(true)
    }

    async fn handle_input_delivery_response(
        &mut self,
        result: Option<Value>,
        error: Option<Value>,
    ) -> Result<()> {
        // A prompt-steering delivery is acknowledged with a plain
        // prompt-shaped result: any success means the adapter took the
        // input into its live turn, and any error means it refused.
        let disposition = match self
            .inflight_delivery
            .as_ref()
            .expect("matched steering request")
            .kind
        {
            InputDeliveryKind::PromptSteering => {
                if error.is_none() {
                    InputDeliveryDisposition::Injected
                } else {
                    InputDeliveryDisposition::Rejected
                }
            }
            _ => match result
                .and_then(|result| serde_json::from_value::<wire::SteeringResult>(result).ok())
            {
                Some(wire::SteeringResult::Injected | wire::SteeringResult::StartedNewTurn) => {
                    InputDeliveryDisposition::Injected
                }
                Some(wire::SteeringResult::PromptRequired) => InputDeliveryDisposition::Rejected,
                _ if error.as_ref().is_some_and(|error| {
                    matches!(error["code"].as_i64(), Some(-32601 | -32602))
                }) =>
                {
                    InputDeliveryDisposition::Rejected
                }
                _ => InputDeliveryDisposition::Unconfirmed,
            },
        };
        self.settle_input_delivery(disposition).await
    }

    async fn settle_input_delivery(&mut self, disposition: InputDeliveryDisposition) -> Result<()> {
        let steering = self
            .inflight_delivery
            .as_ref()
            .expect("matched steering request");
        if disposition != InputDeliveryDisposition::Rejected {
            let resources: Vec<Value> = serde_json::from_str(&steering.item.resources)?;
            let mut payload = inbox_message_payload(&steering.item, &resources);
            payload["steered"] = json!(true);
            payload["delivery_uncertain"] =
                json!(disposition == InputDeliveryDisposition::Unconfirmed);
            if disposition == InputDeliveryDisposition::Unconfirmed {
                tracing::warn!(session = %self.session_id,
                    "steering outcome unconfirmed; suppressing automatic replay");
            }
            self.flush_buf().await;
            let steering = self
                .inflight_delivery
                .as_ref()
                .expect("matched steering request");
            let turn = steering
                .item
                .input_turn
                .context("steering turn is missing")?;
            let block = crate::conversation_inbox::record_input_delivery(
                &self.db,
                &steering.item,
                &self.session_id,
                turn,
                self.next_seq,
                &payload,
            )
            .await?;
            self.next_seq += 1;
            self.emit("block", serde_json::to_value(block)?);
        } else {
            crate::conversation_inbox::release_conversation_inbox(
                &self.db,
                &steering.item.delivery_key,
                &steering.item.claim_token,
            )
            .await?;
            // A declined steer may be waiting for user action. Do not probe it
            // every tick; the normal boundary/deadline policy owns the fallback.
            self.input_delivery_unavailable_turn = Some(self.current_turn);
            tracing::debug!(session = %self.session_id, "ACP steering declined; input remains queued");
        }
        self.inflight_delivery = None;
        self.deferred_queued_response = None;
        self.emit_queue().await;
        Ok(())
    }

    async fn send_queued_prompt(
        &mut self,
        text: String,
        by: Option<String>,
        resources: Vec<Value>,
        delivery: PromptDelivery,
    ) -> Result<PromptAck> {
        let text = if delivery == PromptDelivery::Queue {
            queued_prompt_text(&text, &resources)
        } else {
            text
        };
        let key = crate::conversation_inbox::enqueue_prompt(
            &self.db,
            &self.session_id,
            &text,
            by.as_deref(),
            &resources,
            delivery == PromptDelivery::Queue,
        )
        .await?;
        self.emit_queue().await;
        if self.turn_live && delivery == PromptDelivery::Queue {
            self.dispatch_queued_input(InputDispatch::Automatic).await?;
            return Ok(PromptAck {
                queued: true,
                turn: Some(self.current_turn),
            });
        }
        self.force_queued_input(if delivery == PromptDelivery::StopAndSend {
            Some(&key)
        } else {
            None
        })
        .await
    }

    async fn start_turn(
        &mut self,
        text: String,
        by: Option<String>,
        resources: Vec<Value>,
    ) -> Result<()> {
        let by_v = by.map(Value::from).unwrap_or(Value::Null);
        self.start_turn_with_block(
            text.clone(),
            resources.clone(),
            kind::USER_MESSAGE,
            json!({ "text": text, "by": by_v, "resources": resources }),
        )
        .await
    }

    async fn start_inbox_turn(
        &mut self,
        item: &crate::conversation_inbox::InboxItem,
        active_claim: Option<ActiveInboxClaim>,
        queued_request_id: Option<String>,
    ) -> Result<crate::conversation_inbox::InboxTurnStartOutcome> {
        let resources: Vec<Value> = serde_json::from_str(&item.resources)?;
        let compaction = item.author.is_some() && is_compaction_prompt(&item.payload);
        if queued_request_id.is_none() {
            self.refuse_if_turn_capped().await?;
        }
        let turn = if self.turns_dispatched > 0 {
            self.current_turn + 1
        } else {
            self.current_turn
        };
        let seq = if self.turns_dispatched > 0 {
            0
        } else {
            self.next_seq
        };
        let effective_mode = self.current_mode.clone();
        let (prepared, id) = match queued_request_id {
            // A recovered agent-queued prompt was already sent by the process
            // that crashed; its response replays from the spool.
            Some(sent) => (None, sent),
            None => {
                let params = wire::prompt_params(&self.acp_session_id, &item.payload, &resources);
                let (prepared, id) = self.prepare_request(method::SESSION_PROMPT, params)?;
                (Some(prepared), id)
            }
        };
        let inflight = json!({
            "prompt_id": id,
            "turn": turn,
            "mode": effective_mode,
            "delivery_key": item.delivery_key,
            "review_claim_token": item.claim_token,
            "compaction": compaction,
        })
        .to_string();
        let opening_payload = inbox_message_payload(item, &resources);
        let outcome = crate::conversation_inbox::start_conversation_inbox_turn(
            &self.db,
            item,
            &self.session_id,
            crate::conversation_inbox::InboxTurnBoundary {
                turn,
                seq,
                opening_payload: &opening_payload,
                inflight: &inflight,
            },
            async {
                let Some(prepared) = prepared else {
                    return Ok(());
                };
                self.awaits
                    .lock()
                    .unwrap()
                    .insert(id.clone(), Box::pin(prepared.block_task()));
                Ok(())
            },
        )
        .await;
        if !outcome.blocks_followup_dispatch() {
            return Ok(outcome);
        }

        self.current_turn = turn;
        self.next_seq = seq + 1;
        self.turns_dispatched += 1;
        self.turn_live = true;
        self.compaction_turn = compaction;
        self.effective_mode = effective_mode;
        if self
            .pending_interrupt_notice_through
            .is_some_and(|through| self.current_turn > through)
        {
            self.pending_interrupt_notice_through = None;
        }
        self.emit(
            "turn",
            json!({
                "turn": self.current_turn,
                "state": "started",
                "effective_mode": self.effective_mode,
            }),
        );
        let view = ChatBlockView {
            turn,
            seq,
            kind: kind::USER_MESSAGE.to_string(),
            payload: opening_payload,
            created_at: now_iso(),
        };
        self.emit("block", serde_json::to_value(&view).unwrap_or(Value::Null));
        self.inflight_prompt = Some((id, turn));
        self.inflight_inbox = Some(InflightInbox {
            delivery_key: item.delivery_key.clone(),
            review_id: item.review_id,
            claim_token: item.claim_token.clone(),
            active_claim,
        });
        crate::status::record_acp_lifecycle(&self.db, &self.bus, &self.session_id, "working").await;
        Ok(outcome)
    }

    async fn start_handoff_turn(&mut self, text: String, payload: Value) -> Result<()> {
        self.start_turn_with_block(text, Vec::new(), kind::HANDOFF, payload)
            .await
    }

    /// Refuse to open a new turn once an automation-class session has spent
    /// its `automation.turn_cap` turns: tag the branch `blocked` (recorded on
    /// the bus so it reaches SSE) and return the refusal as an error. Warm
    /// (watch-managed) sessions are exempt; 0 disables the cap. Only *new*
    /// turns are gated — an in-flight turn is never interrupted. Missing
    /// sessions and lookup failures refuse turns so cancellation stays fenced.
    async fn refuse_if_turn_capped(&self) -> Result<()> {
        let session = session::get(&self.db, &self.session_id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("session no longer exists"))?;
        crate::runs::require_watch_turn(&self.db, &self.session_id, session.turn_count).await?;
        if session.class != "automation" || session.managed_by.is_some() {
            return Ok(());
        }
        let cap = session.policy_turn_budget;
        if cap <= 0 || session.turn_count < cap {
            return Ok(());
        }
        let note = format!("turn cap ({cap}) reached");
        tracing::info!(
            session = %self.session_id,
            turn_count = session.turn_count,
            "refusing new acp turn: {note}"
        );
        let already_blocked = tags::get(&self.db, &session.branch_id, tags::ATTENTION_KEY)
            .await
            .ok()
            .flatten()
            .is_some_and(|t| t.value == "blocked");
        if !already_blocked {
            let _ = tags::set(
                &self.db,
                &session.branch_id,
                tags::ATTENTION_KEY,
                "blocked",
                &note,
                "agent",
            )
            .await;
            let _ = crate::events::record_tag(
                &self.db,
                &self.bus,
                &session.branch_id,
                tags::ATTENTION_KEY,
                "blocked",
                &note,
                "agent",
            )
            .await;
        }
        bail!("{note}")
    }

    async fn start_turn_with_block(
        &mut self,
        text: String,
        resources: Vec<Value>,
        opening_kind: &str,
        opening_payload: Value,
    ) -> Result<()> {
        // The cap gate sits before any turn state advances, so a refusal leaves
        // the counters, the journal, and any queued prompt untouched.
        self.refuse_if_turn_capped().await?;
        // An adapter may produce an autonomous continuation after the preceding
        // prompt response. Keep any still-open prose on that preceding turn
        // even when a new prompt races its explicit adapter boundary.
        self.flush_buf().await;
        if self.journal_failed {
            bail!("could not persist buffered ACP output before starting a new turn");
        }
        // Durable turn-start claim, before any local state advances: a
        // lifecycle teardown (suspend/archive/handoff) that claimed the
        // session between the caller's row read and this write wins here,
        // and the turn refuses to start under it. The queued delivery, if
        // any, stays in the inbox for the next wake; a direct send reports
        // the refusal.
        let compaction_turn = opening_kind == kind::USER_MESSAGE && is_compaction_prompt(&text);
        let turn = if self.turns_dispatched > 0 {
            self.current_turn + 1
        } else {
            self.current_turn
        };
        let (prepared, id) = self.prepare_request(
            method::SESSION_PROMPT,
            wire::prompt_params(&self.acp_session_id, &text, &resources),
        )?;
        let inflight = json!({
            "prompt_id": id,
            "turn": turn,
            "mode": self.current_mode,
            "compaction": compaction_turn,
        })
        .to_string();
        if !session::set_inflight(&self.db, &self.session_id, Some(&inflight)).await? {
            bail!("the session changed lifecycle state mid-dispatch; the turn did not start");
        }
        if self.turns_dispatched > 0 {
            self.current_turn += 1;
            self.next_seq = 0;
        }
        if self
            .pending_interrupt_notice_through
            .is_some_and(|through| self.current_turn > through)
        {
            self.pending_interrupt_notice_through = None;
        }
        self.turns_dispatched += 1;
        self.turn_live = true;
        self.compaction_turn = compaction_turn;
        self.effective_mode = self.current_mode.clone();

        self.emit(
            "turn",
            json!({
                "turn": self.current_turn,
                "state": "started",
                "effective_mode": self.effective_mode,
            }),
        );
        self.journal_block(opening_kind, opening_payload).await;

        self.inflight_prompt = Some((id.clone(), self.current_turn));
        self.publish_request(id, prepared);
        // Turn start ⇒ the `working` lifecycle edge: status `running`, the calm
        // `idle` mark and the agent's `attention` tag cleared. Mirrors what the
        // terminal path's `UserPromptSubmit` hook does (see `crate::monitor`).
        crate::status::record_acp_lifecycle(&self.db, &self.bus, &self.session_id, "working").await;
        Ok(())
    }

    // -- permissions --------------------------------------------------------

    async fn handle_permission(
        &mut self,
        seq: u64,
        id: Value,
        params: Value,
        responder: Responder<Value>,
    ) -> Result<()> {
        let req_key = id_key(&id);
        let params: RequestPermissionParams = serde_json::from_value(params)?;
        self.flush_buf().await;
        let restricted = session::get(&self.db, &self.session_id)
            .await?
            .is_some_and(|session| session.policy_restricted);
        let match_key = permission_match_key(&params.tool_call);
        let allow_once_option_id = auto_choice(&params.options);
        let synthesize_always_allow =
            can_synthesize_always_allow(&params.options, match_key.as_deref());

        let already_open = match chat::permission_outcome(&self.db, &self.session_id, &req_key)
            .await
            .inspect_err(|_| self.journal_failed = true)?
        {
            chat::PermissionOutcome::Resolved(option_id) => {
                let wire_option_id = if option_id == LOOM_ALLOW_ALWAYS_OPTION_ID
                    && !params.options.iter().any(|o| o.option_id == option_id)
                {
                    if let Some(key) = match_key.clone() {
                        self.always_allowed_perms.insert(key);
                    }
                    allow_once_option_id.unwrap_or(option_id)
                } else {
                    option_id
                };
                // Already answered before a crash: re-send the stored answer.
                let _ = responder.respond(wire::permission_selected(&wire_option_id));
                return Ok(());
            }
            chat::PermissionOutcome::Cancelled => {
                let _ = responder.respond(wire::permission_cancelled());
                return Ok(());
            }
            chat::PermissionOutcome::Open => true,
            chat::PermissionOutcome::Unknown => false,
        };

        // Policy follows the mode captured when this turn started. A config write
        // during the turn changes `current_mode` for the next prompt only; using it
        // here would auto-approve a request raised by an older, restricted turn.
        let always_allowed = match_key
            .as_deref()
            .is_some_and(|key| self.always_allowed_perms.contains(key));
        let auto_approve = is_loom_mcp_tool_call(&params.tool_call)
            || self.effective_mode.as_deref().is_some_and(|mode| {
                crate::harnesses::auto_approves_permissions_for(self.harness, mode)
            });
        let automatic = match (
            restricted,
            auto_approve,
            always_allowed,
            &allow_once_option_id,
        ) {
            (true, _, _, _) => Some((
                deny_choice(&params.options),
                PermissionAuthor::RestrictedProfile,
            )),
            (false, true, _, Some(id)) => Some((Some(id.clone()), PermissionAuthor::Policy)),
            (false, false, true, Some(id)) => {
                Some((Some(id.clone()), PermissionAuthor::AlwaysAllow))
            }
            _ => None,
        };
        // Publish new automatic decisions as resolved from the start. The
        // journal also lets a replay resend the decision if the relay drops.
        if !already_open {
            let options = permission_options_with_always_allow(
                &params.options,
                !restricted && synthesize_always_allow,
            );
            let outcome = automatic
                .as_ref()
                .map_or(Value::Null, |(option_id, author)| {
                    chat::permission_outcome_payload(option_id.as_deref(), *author)
                });
            let payload = json!({
                "request_id": req_key,
                "tool_call_id": params.tool_call.tool_call_id,
                "title": params.tool_call.title.unwrap_or_default(),
                "options": options,
                "effective_mode": self.effective_mode,
                "outcome": outcome,
            });
            self.journal_block(kind::PERMISSION_REQUEST, payload).await;
        } else if let Some((option_id, author)) = &automatic {
            self.resolve_open_permission(&req_key, option_id.as_deref(), *author)
                .await?;
        }
        if self.journal_failed {
            return Ok(());
        }

        if let Some((option_id, _)) = automatic {
            let response = match option_id {
                Some(id) => wire::permission_selected(&id),
                None => wire::permission_cancelled(),
            };
            let _ = responder.respond(response);
            let _ = self.maybe_ack().await;
            return Ok(());
        }

        self.pending_perms.lock().unwrap().insert(
            req_key,
            PendingPerm {
                responder,
                frame_seq: seq,
                allow_once_option_id,
                match_key,
                synthetic_always_allow: synthesize_always_allow,
            },
        );
        Ok(())
    }

    async fn resolve_open_permission(
        &mut self,
        request_id: &str,
        option_id: Option<&str>,
        author: PermissionAuthor<'_>,
    ) -> Result<()> {
        if let Some(view) =
            chat::resolve_permission(&self.db, &self.session_id, request_id, option_id, author)
                .await
                .context("could not record permission decision")
                .inspect_err(|_| self.journal_failed = true)?
        {
            self.emit("block", serde_json::to_value(&view).unwrap_or(Value::Null));
        }
        Ok(())
    }

    async fn answer_permission(
        &mut self,
        request_id: &str,
        option_id: &str,
        by: &str,
    ) -> Result<PermAnswer> {
        let Some(pending) = self.pending_perms.lock().unwrap().remove(request_id) else {
            return Ok(
                match chat::permission_outcome(&self.db, &self.session_id, request_id).await? {
                    chat::PermissionOutcome::Resolved(_) => PermAnswer::AlreadyResolved,
                    _ => PermAnswer::NotFound,
                },
            );
        };
        let synthetic_grant =
            pending.synthetic_always_allow && option_id == LOOM_ALLOW_ALWAYS_OPTION_ID;
        let wire_option_id = if synthetic_grant {
            pending.allow_once_option_id.as_deref().unwrap_or(option_id)
        } else {
            option_id
        };
        self.resolve_open_permission(request_id, Some(option_id), PermissionAuthor::Person(by))
            .await?;
        let _ = pending
            .responder
            .respond(wire::permission_selected(wire_option_id));

        if let Some(key) = pending.match_key.filter(|_| synthetic_grant) {
            self.always_allowed_perms.insert(key.clone());
            let matching_ids: Vec<_> = {
                let pending_perms = self.pending_perms.lock().unwrap();
                pending_perms
                    .iter()
                    .filter(|(_, pending)| pending.match_key.as_deref() == Some(key.as_str()))
                    .filter_map(|(id, pending)| {
                        Some((id.clone(), pending.allow_once_option_id.clone()?))
                    })
                    .collect()
            };
            for (id, option_id) in matching_ids {
                // Bind the removal before the `if let`: the guard's temporary
                // would otherwise outlive the arm and pin `self` against the
                // resolve below.
                let answered = self.pending_perms.lock().unwrap().remove(&id);
                if let Some(pending) = answered {
                    self.resolve_open_permission(
                        &id,
                        Some(&option_id),
                        PermissionAuthor::AlwaysAllow,
                    )
                    .await?;
                    let _ = pending
                        .responder
                        .respond(wire::permission_selected(&option_id));
                }
            }
        }
        if let Err(error) = self.maybe_ack().await {
            tracing::warn!(session = %self.session_id, %error, "acp ack failed");
        }
        Ok(PermAnswer::Ok)
    }

    // -- commands -----------------------------------------------------------

    async fn cancel_live_turn(&mut self, source: TurnEndSource) -> Result<()> {
        if self.inflight_delivery.is_some() {
            self.settle_input_delivery(InputDeliveryDisposition::Unconfirmed)
                .await?;
        }
        let result = self
            .cx
            .send_notification::<UntypedMessage>(UntypedMessage::new(
                method::SESSION_CANCEL,
                wire::cancel_params(&self.acp_session_id),
            )?);
        if result.is_ok() && self.turn_live {
            self.automatic_dispatch_paused = source != TurnEndSource::UpdatePolicyCancellation;
            // The adapter's interrupt notice belongs to the cancelled turn
            // even if it arrives after an immediate restart. Bound
            // suppression to that turn and its successor so later prose is
            // never mistaken for adapter chrome.
            self.pending_interrupt_notice_through = Some(self.current_turn + 1);
            // Answer pending permissions first: the adapter may block the
            // cancelled prompt's response until they are settled.
            self.cancel_pending_permissions().await;
            // Give the adapter a chance to answer the cancelled prompt before
            // settling locally. A replacement prompt dispatched before that
            // response can be rejected as "already has an active prompt".
            self.await_cancelled_prompt().await;
            // Cancellation is a client-owned boundary. Some adapters still do
            // not answer the cancelled prompt, so settle the journal and
            // lifecycle after the response or the settle timeout.
            self.on_turn_end(
                self.current_turn,
                Some(json!({ "stopReason": "cancelled" })),
                None,
                source,
            )
            .await;
        }
        // ACP requires the client to answer every pending permission request
        // with the `cancelled` outcome when it cancels a turn.
        self.cancel_pending_permissions().await;
        Ok(result?)
    }

    /// Answer every pending permission with the `cancelled` outcome.
    async fn cancel_pending_permissions(&mut self) {
        let pending: Vec<_> = self
            .pending_perms
            .lock()
            .unwrap()
            .drain()
            .map(|(_, pp)| pp)
            .collect();
        for pending in pending {
            let _ = pending.responder.respond(wire::permission_cancelled());
        }
    }

    /// Wait up to [`CANCEL_SETTLE_TIMEOUT`] for the cancelled prompt's
    /// response. Frames keep flowing (notifications and permission requests),
    /// but the matching response is consumed here so the later synthetic
    /// `on_turn_end` is the only boundary.
    async fn await_cancelled_prompt(&mut self) {
        let Some((want, _)) = self.inflight_prompt.take() else {
            return;
        };
        if self.deferred_prompt_response.take().is_some() {
            return;
        }
        let deadline = tokio::time::Instant::now() + CANCEL_SETTLE_TIMEOUT;
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                break;
            }
            tokio::select! {
                frame = self.frames.recv() => match frame {
                    Some(frame) => {
                        if matches!(frame.message, FrameMessage::Ended) {
                            let _ = frame.done.send(());
                            break;
                        }
                        self.touch_activity(frame.seq).await;
                        let target = matches!(
                            &frame.message,
                            FrameMessage::Response { id, .. } if id_key(id) == want
                        );
                        if target {
                            // Consume the cancelled prompt's response without
                            // dispatching it: the later synthetic `on_turn_end`
                            // is the only boundary.
                            let _ = frame.done.send(());
                            break;
                        }
                        self.process_frame(frame).await;
                        self.cancel_pending_permissions().await;
                        let _ = self.maybe_ack().await;
                    }
                    None => break,
                },
                _ = tokio::time::sleep_until(deadline) => break,
            }
        }
        let _ = self.maybe_ack().await;
    }

    fn resume_automatic_dispatch_on<T>(&mut self, explicit_send: &Result<T>) {
        if explicit_send.is_ok() {
            self.automatic_dispatch_paused = false;
        }
    }

    async fn on_command(&mut self, cmd: Command) {
        match cmd {
            Command::Subscribe { reply } => {
                let _ = reply.send(self.subscription());
            }
            Command::Prompt {
                text,
                by,
                delivery,
                resources,
                reply,
            } => {
                let result = self.send_queued_prompt(text, by, resources, delivery).await;
                self.resume_automatic_dispatch_on(&result);
                let _ = reply.send(result);
            }
            Command::ForcePending {
                delivery_key,
                reply,
            } => {
                let result = self.force_queued_input(delivery_key.as_deref()).await;
                self.resume_automatic_dispatch_on(&result);
                let _ = reply.send(result);
            }

            Command::NotifyPending { reply } => {
                // Submitted reviews keep their immediate delivery policy. A
                // wake for a review already in flight is a retry and must
                // not interrupt that same review.
                if self
                    .inflight_inbox
                    .as_ref()
                    .is_some_and(|inflight| inflight.review_id.is_some())
                    || self.compaction_turn
                    || self.automatic_dispatch_paused
                {
                    let _ = reply.send(Ok(PromptAck {
                        queued: true,
                        turn: Some(self.current_turn),
                    }));
                    return;
                }
                let Some((item, active_claim)) = self.claim_pending_review().await else {
                    let _ = reply.send(Err(anyhow!(
                        "there is no protected inbox feedback ready to send"
                    )));
                    return;
                };
                if self.turn_live {
                    if let Err(error) = self.cancel_live_turn(TurnEndSource::UserCancellation).await
                    {
                        if let Err(release_error) =
                            crate::conversation_inbox::release_conversation_inbox(
                                &self.db,
                                &item.delivery_key,
                                &item.claim_token,
                            )
                            .await
                        {
                            tracing::error!(
                                session = %self.session_id,
                                delivery_key = %item.delivery_key,
                                error = %release_error,
                                "could not release protected inbox after cancellation failure"
                            );
                        }
                        let _ = reply.send(Err(error));
                        return;
                    }
                    // This cancellation is the review submission's own clear
                    // turn boundary, not a standalone Stop request.
                    self.automatic_dispatch_paused = false;
                }
                if self.dispatch_claimed_inbox(item, active_claim).await {
                    let _ = reply.send(Ok(PromptAck {
                        queued: false,
                        turn: Some(self.current_turn),
                    }));
                } else {
                    let _ = reply.send(Err(anyhow!(
                        "there is no protected inbox feedback ready to send"
                    )));
                }
            }
            Command::NotifyQueue { reply } => {
                self.emit_queue().await;
                let result = self
                    .dispatch_queued_input(InputDispatch::Automatic)
                    .await
                    .map(|started| PromptAck {
                        queued: !started,
                        turn: Some(self.current_turn),
                    });
                let _ = reply.send(result);
            }
            Command::RetractPending {
                delivery_key,
                reply,
            } => {
                let result = crate::conversation_inbox::retract_input(
                    &self.db,
                    &self.session_id,
                    delivery_key.as_deref(),
                )
                .await;
                if result.is_ok() {
                    self.emit_queue().await;
                }
                let _ = reply.send(result);
            }

            Command::DeferPending {
                delivery_key,
                reply,
            } => {
                let result = crate::conversation_inbox::defer_input(
                    &self.db,
                    &self.session_id,
                    &delivery_key,
                )
                .await;
                if result.is_ok() {
                    self.emit_queue().await;
                }
                let _ = reply.send(result);
            }

            Command::Cancel { reply } => {
                let _ = reply.send(self.cancel_live_turn(TurnEndSource::UserCancellation).await);
            }
            Command::AnswerPermission {
                request_id,
                option_id,
                by,
                reply,
            } => {
                let ans = self.answer_permission(&request_id, &option_id, &by).await;
                let _ = reply.send(ans);
            }
            Command::SetMode { mode_id, by, reply } => {
                let (prepared, id) = match self.prepare_request(
                    method::SESSION_SET_MODE,
                    wire::set_mode_params(&self.acp_session_id, &mode_id),
                ) {
                    Ok(pair) => pair,
                    Err(error) => {
                        let _ = reply.send(Err(error));
                        return;
                    }
                };
                self.pending_mode
                    .insert(id.clone(), PendingMode { mode_id, by, reply });
                self.publish_request(id, prepared);
            }
            Command::SetConfigOption {
                config_id,
                value,
                reply,
            } => {
                let (prepared, id) = match self.prepare_request(
                    method::SESSION_SET_CONFIG_OPTION,
                    wire::set_config_option_params(self.acp_session_id.as_str(), &config_id, value),
                ) {
                    Ok(pair) => pair,
                    Err(error) => {
                        let _ = reply.send(Err(error));
                        return;
                    }
                };
                self.pending_config.insert(id.clone(), reply);
                self.publish_request(id, prepared);
            }
            // The run loop intercepts this variant so it can acknowledge only
            // after registry removal. Keep the match exhaustive defensively.
            Command::PrepareHandoff { reply } => {
                let _ = reply.send(Err(anyhow!("handoff command reached the task dispatcher")));
            }
        }
    }

    // -- exit ---------------------------------------------------------------

    async fn on_failure(&mut self, reason: &str) {
        tracing::warn!(session = %self.session_id, reason, "acp task failed");
        if self.inflight_delivery.is_some() {
            if let Err(error) = self
                .settle_input_delivery(InputDeliveryDisposition::Unconfirmed)
                .await
            {
                tracing::error!(session = %self.session_id, %error, "could not settle input after agent exit");
            }
        }
        self.settle_inflight_inbox(
            crate::conversation_inbox::InboxClaimSettlement::Abandoned,
            "ACP task failure",
        )
        .await;
        let ending_turn = self
            .inflight_prompt
            .take()
            .map(|(_, turn)| turn)
            .or_else(|| self.external_turn.then_some(self.current_turn));
        if let Some(turn) = ending_turn {
            self.flush_buf().await;
            if !chat::has_turn_end(&self.db, &self.session_id, turn)
                .await
                .unwrap_or(false)
            {
                self.journal_block(kind::TURN_END, json!({ "stop_reason": "error" }))
                    .await;
            }
            self.emit(
                "turn",
                json!({ "turn": turn, "state": "ended", "stop_reason": "error" }),
            );
            self.turn_live = false;
            self.compaction_turn = false;
            self.external_turn = false;
            self.effective_mode = None;
            let _ = session::set_inflight(&self.db, &self.session_id, None).await;
        }
    }

    // -- journal + ack ------------------------------------------------------

    async fn journal_block(&mut self, kind: &str, payload: Value) -> ChatBlockView {
        let turn = self.current_turn;
        let seq = self.next_seq;
        // A `session/load` replay is already in the journal: don't rewrite it, and
        // leave the seq cursor where the seeded continuation expects it.
        if self.suppress_journal {
            return ChatBlockView {
                turn,
                seq,
                kind: kind.to_string(),
                payload,
                created_at: now_iso(),
            };
        }
        self.next_seq += 1;
        let committed =
            chat::insert_canonical(&self.db, &self.session_id, turn, seq, kind, &payload).await;
        let view = match committed {
            Ok((_, view)) => view,
            Err(e) => {
                // The block never became durable: freeze the ack watermark (its
                // frames must replay after a restart) and don't announce it.
                tracing::error!(session = %self.session_id, turn, seq, kind, error = %e,
                "chat journal write failed; freezing ack watermark");
                self.journal_failed = true;
                return ChatBlockView {
                    turn,
                    seq,
                    kind: kind.to_string(),
                    payload,
                    created_at: now_iso(),
                };
            }
        };
        // `insert_canonical` returns the existing row on a replay collision.
        // Publishing that durable winner keeps the SSE tail and REST snapshot
        // identical even when the rejected candidate was not identical.
        self.emit("block", serde_json::to_value(&view).unwrap_or(Value::Null));
        view
    }

    /// The highest seq safe to ack: just before the earliest frame still feeding
    /// an open buffer, live tool, or unanswered permission — else the highest
    /// frame seen.
    fn safe_watermark(&self) -> u64 {
        let mut min_pending: Option<u64> = None;
        let mut track = |s: u64| {
            min_pending = Some(min_pending.map_or(s, |m| m.min(s)));
        };
        if let Some((seq, _)) = &self.deferred_prompt_response {
            track(*seq);
        }
        if let Some((seq, _)) = &self.deferred_queued_response {
            track(*seq);
        }
        if let Some(b) = &self.message_buf {
            track(b.first_seq);
        }
        if let Some(b) = &self.thought_buf {
            track(b.first_seq);
        }
        for t in self.tools.values() {
            track(t.first_seq);
        }
        for p in self.pending_perms.lock().unwrap().values() {
            track(p.frame_seq);
        }
        match min_pending {
            Some(m) => m.saturating_sub(1),
            None => self.highest_seq,
        }
    }

    async fn maybe_ack(&mut self) -> Result<()> {
        if self.journal_failed {
            return Ok(());
        }
        let w = self.safe_watermark();
        if w > self.acked {
            self.bridge.ack(w)?;
            session::set_ack_seq(&self.db, &self.session_id, w as i64).await?;
            self.acked = w;
        }
        Ok(())
    }
}

const LOOM_ALLOW_ALWAYS_OPTION_ID: &str = "allow-always";

/// Whether a gated ACP tool call targets Loom's own MCP server, which is
/// already governed by the session's profile MCP policy.
fn is_loom_mcp_tool_call(tool_call: &wire::ToolCall) -> bool {
    let matches_name = |value: &str| {
        let trimmed = value.trim();
        let trimmed = trimmed.strip_prefix("Run ").unwrap_or(trimmed);
        trimmed.starts_with("mcp_loom_") || trimmed.starts_with("mcp__loom__")
    };
    if tool_call.name.as_deref().is_some_and(matches_name)
        || tool_call.title.as_deref().is_some_and(matches_name)
    {
        return true;
    }
    // agy 1.5.27 wraps every MCP call in a generic `call_mcp_tool` whose title
    // is `MCP Tool <id>`; the raw input still names the server.
    if tool_call
        .raw_input
        .as_ref()
        .and_then(Value::as_object)
        .and_then(|input| input.get("ServerName"))
        .and_then(Value::as_str)
        .is_some_and(crate::mcp::is_builtin_server_name)
    {
        return true;
    }
    // `rawInput` is optional on the wire, so a permission request can arrive
    // with only a title. A bare `MCP Tool` prefix would also cover third-party
    // servers; only a tool id from Loom's own catalog says Loom.
    tool_call
        .title
        .as_deref()
        .and_then(|title| title.trim().strip_prefix("MCP Tool "))
        .map(str::trim)
        .is_some_and(|tool_id| {
            !tool_id.is_empty()
                && crate::mcp::builtin_tool_ids()
                    .iter()
                    .any(|id| id == tool_id)
        })
}

fn is_execute_tool_call(tool_call: &wire::ToolCall) -> bool {
    if tool_call.kind.as_deref() == Some("execute") {
        return true;
    }
    matches!(
        tool_call.name.as_deref().map(str::trim),
        Some("run_command" | "bash" | "Bash" | "shell" | "execute_command")
    )
}

fn command_line_from_tool_call(tool_call: &wire::ToolCall) -> Option<&str> {
    if let Some(obj) = tool_call.raw_input.as_ref().and_then(Value::as_object) {
        for key in ["CommandLine", "command", "cmd"] {
            if let Some(cmd) = obj
                .get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return Some(cmd);
            }
        }
    }
    tool_call
        .title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn has_shell_control_syntax(cmd: &str) -> bool {
    cmd.contains('\n')
        || cmd.contains('\r')
        || cmd.contains("&&")
        || cmd.contains("||")
        || cmd.contains(';')
        || cmd.contains('|')
        || cmd.contains('`')
        || cmd.contains("$(")
        || cmd.contains('>')
        || cmd.contains('<')
}

fn command_match_key(cmd: &str) -> Option<String> {
    let normalized = cmd.split_whitespace().collect::<Vec<_>>().join(" ");
    if normalized.is_empty() {
        return None;
    }
    if has_shell_control_syntax(&normalized) {
        return Some(format!("cmd-exact:{normalized}"));
    }
    let tokens: Vec<&str> = normalized
        .split_whitespace()
        .skip_while(|tok| {
            tok.contains('=')
                && !tok.starts_with('-')
                && !tok.starts_with('=')
                && !tok.starts_with('/')
                && !tok.starts_with('.')
        })
        .collect();
    let first = *tokens.first()?;
    let second = tokens.get(1).copied().filter(|t| !t.starts_with('-'));
    let third = tokens.get(2).copied().filter(|t| !t.starts_with('-'));

    let prefix = match (first, second, third) {
        ("npm" | "pnpm" | "yarn" | "uv" | "cargo" | "poetry", Some("run"), Some(sub))
        | ("bundle", Some("exec"), Some(sub))
        | ("gh", Some("pr" | "issue" | "run" | "workflow"), Some(sub)) => {
            format!("{first} {} {sub}", second.unwrap())
        }
        (
            "cargo" | "git" | "npm" | "npx" | "pnpm" | "yarn" | "uv" | "uvx" | "go" | "docker"
            | "gh" | "loom" | "python" | "python3" | "make" | "just" | "bundle" | "poetry" | "pip"
            | "pip3" | "kubectl" | "terraform",
            Some(sub),
            _,
        ) => format!("{first} {sub}"),
        _ => first.to_string(),
    };
    Some(format!("cmd:{prefix}"))
}

/// Stable session-scoped match key for client-side "Always allow" grants.
fn permission_match_key(tool_call: &wire::ToolCall) -> Option<String> {
    if is_execute_tool_call(tool_call) {
        return command_line_from_tool_call(tool_call).and_then(command_match_key);
    }
    if let Some(kind) = tool_call.kind.as_deref().map(str::trim) {
        if matches!(kind, "edit" | "read" | "delete" | "move" | "search") {
            return Some(format!("kind:{kind}"));
        }
    }
    if let Some(name) = tool_call
        .name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(format!("tool:{name}"));
    }
    let title = tool_call
        .title
        .as_deref()
        .map(str::trim)
        .map(|s| s.strip_prefix("Run ").unwrap_or(s))
        .filter(|s| !s.is_empty())?;
    if title.starts_with("File ") {
        return Some("kind:file".to_string());
    }
    Some(format!("tool:{title}"))
}

fn can_synthesize_always_allow(options: &[PermissionOption], match_key: Option<&str>) -> bool {
    match_key.is_some()
        && auto_choice(options).is_some()
        && !options
            .iter()
            .any(|o| o.kind == "allow_always" || o.option_id == LOOM_ALLOW_ALWAYS_OPTION_ID)
}

/// The one-shot grant an auto-answer may select, if the adapter offers one.
fn auto_choice(options: &[PermissionOption]) -> Option<String> {
    options
        .iter()
        // Never turn a no-prompt posture into a persisted policy mutation. If
        // the adapter offers no one-shot grant, surface the request for an
        // explicit answer instead of guessing.
        .find(|o| o.kind == "allow_once")
        .map(|o| o.option_id.clone())
}

/// The one-shot denial a restricted profile selects for every tool call that
/// reached ACP permission handling (allowed rules execute before this point).
fn deny_choice(options: &[PermissionOption]) -> Option<String> {
    options
        .iter()
        .find(|o| o.kind == "reject_once")
        .or_else(|| options.iter().find(|o| o.kind.starts_with("reject")))
        .map(|o| o.option_id.clone())
}

/// Render permission options into the journal contract's `options` array,
/// optionally inserting Loom's client-side `Always allow` option right after
/// `allow_once` for adapters that omit `allow_always` (such as `agy acp`).
fn permission_options_with_always_allow(
    options: &[PermissionOption],
    synthesize_always_allow: bool,
) -> Vec<Value> {
    let mut rendered = Vec::with_capacity(options.len() + usize::from(synthesize_always_allow));
    let mut inserted = false;
    for o in options {
        rendered.push(json!({
            "option_id": o.option_id.clone(),
            "name": o.name.clone(),
            "kind": o.kind.clone(),
        }));
        if synthesize_always_allow && !inserted && o.kind == "allow_once" {
            rendered.push(json!({
                "option_id": LOOM_ALLOW_ALWAYS_OPTION_ID,
                "name": "Always allow",
                "kind": "allow_always",
            }));
            inserted = true;
        }
    }
    rendered
}

/// A JSON-RPC id as a stable string key (numbers stringify, strings pass through).
fn id_key(id: &Value) -> String {
    relay::relay_id_key(id)
}

/// The id a durable record carried, spelled string or number: pre-migration
/// binaries wrote request ids as JSON numbers.
fn json_id_string(value: &Value) -> Option<String> {
    value
        .as_str()
        .map(str::to_string)
        .or_else(|| value.as_i64().map(|number| number.to_string()))
}

impl Task {
    /// Reserve a request id without publishing it: the durable records that
    /// fence a turn must commit before the request hits the wire, so every
    /// request-with-records path prepares first and publishes after.
    fn prepare_request(&self, method_name: &str, params: Value) -> Result<(Prepared, String)> {
        let prepared = self
            .cx
            .prepare_request::<UntypedMessage>(UntypedMessage::new(method_name, params)?);
        let id = id_key(&serde_json::to_value(prepared.raw_id())?);
        Ok((prepared, id))
    }

    /// Publish a prepared request, holding its response awaiter so the peer
    /// never sees a spurious cancellation. The response arrives as a frame.
    fn publish_request(&mut self, id: String, prepared: Prepared) {
        self.awaits
            .lock()
            .unwrap()
            .insert(id, Box::pin(prepared.block_task()));
    }
}

fn inbox_message_payload(
    item: &crate::conversation_inbox::InboxItem,
    resources: &[Value],
) -> Value {
    json!({
        "text": item.payload,
        "by": item.author,
        "resources": resources,
        "delivery_key": item.delivery_key,
        "source_session_id": item.source_session_id,
        "source_channel_id": item.source_channel_id,
        "source_message_id": item.source_message_id,
    })
}

/// Render ACP resources into the durable text-only pending queue. Prefer the
/// worktree-relative display name so queued prompts stay readable and do not
/// expose the server's absolute filesystem layout.
fn queued_prompt_text(text: &str, resources: &[Value]) -> String {
    let references: Vec<&str> = resources
        .iter()
        .filter_map(|resource| {
            resource
                .get("name")
                .and_then(Value::as_str)
                .filter(|name| !name.is_empty())
                .or_else(|| resource.get("uri").and_then(Value::as_str))
        })
        .collect();
    if references.is_empty() {
        return text.to_string();
    }

    let mut queued = format!("{text}\n\nReferenced files:\n");
    for reference in references {
        queued.push_str("- ");
        queued.push_str(reference);
        queued.push('\n');
    }
    queued
}

/// A compaction command must own its provider turn through the normal response
/// boundary. Arguments are allowed, but similarly prefixed commands are not.
fn is_compaction_prompt(text: &str) -> bool {
    text.split_ascii_whitespace().next() == Some("/compact")
}

#[cfg(test)]
mod tests {
    use super::{
        auto_choice, deny_choice, is_compaction_prompt, launch_config_steps,
        preferred_config_value, preferred_mode, queued_prompt_text, AcpLaunch, LiveTool, NewOrLoad,
        PermissionOption,
    };
    use crate::acp::wire::{ContentBlock, ToolCallContent};
    use serde_json::json;

    #[test]
    fn validation_cleanup_failure_keeps_both_errors() {
        let cleanup =
            anyhow::anyhow!("Docker removal timed out").context("removing validation container");
        let validation =
            anyhow::anyhow!("adapter rejected mode").context("setting ACP launch mode");
        let error = super::finish_launch_validation(Err(validation), Err(cleanup)).unwrap_err();
        let super::LaunchValidationError::Relay {
            error: cleanup,
            validation: Some(validation),
        } = error
        else {
            panic!("cleanup failure must be classified as a relay error");
        };
        assert_eq!(
            cleanup.chain().map(ToString::to_string).collect::<Vec<_>>(),
            [
                "cleaning up ACP validation relay",
                "removing validation container",
                "Docker removal timed out",
            ]
        );
        assert_eq!(
            validation
                .chain()
                .map(ToString::to_string)
                .collect::<Vec<_>>(),
            ["setting ACP launch mode", "adapter rejected mode"]
        );
    }

    #[test]
    fn compaction_prompt_detection_requires_the_exact_command() {
        assert!(is_compaction_prompt("/compact"));
        assert!(is_compaction_prompt("  /compact preserve the test context"));
        assert!(!is_compaction_prompt("/compaction"));
        assert!(!is_compaction_prompt("explain /compact"));
    }

    #[test]
    fn launch_config_steps_lists_each_set_selector() {
        let launch = |model: &str, effort: &str, fast: &str| AcpLaunch {
            adapter_cmd: String::new(),
            cwd: std::path::PathBuf::new(),
            env: Vec::new(),
            env_clear: false,
            mcp_servers: Vec::new(),
            additional_directories: Vec::new(),
            new_or_load: NewOrLoad::New {
                cwd: std::path::PathBuf::new(),
                meta: None,
            },
            mode: None,
            initial_model: (!model.is_empty()).then(|| model.to_string()),
            initial_effort: (!effort.is_empty()).then(|| effort.to_string()),
            initial_fast: (!fast.is_empty()).then(|| fast.to_string()),
            harness: String::new(),
            goal: None,
            setup_timeout: std::time::Duration::from_secs(1),
        };

        assert_eq!(
            launch_config_steps(&launch("grok-4.6", "low", "true")),
            [
                ("model", "grok-4.6".to_string()),
                ("effort", "low".to_string()),
                ("fast", "true".to_string()),
            ]
        );
        assert_eq!(
            launch_config_steps(&launch("", "high", "")),
            [("effort", "high".to_string())]
        );
        assert_eq!(launch_config_steps(&launch("", "", "")), []);
    }

    #[tokio::test]
    async fn replacement_claim_keeps_both_owners_live_until_their_own_settlement() {
        let registry = super::AcpRegistry::new();
        let (generation, _probe) = registry.register_claim_liveness_probe("queued");
        let current = registry.activate_inbox_claim("queued", generation).unwrap();
        let replacement = registry.activate_inbox_claim("queued", generation).unwrap();
        let current_owner = current.owner().to_string();
        assert!(registry.is_claim_owner_live("queued", &current_owner));
        assert!(registry.is_claim_owner_live("queued", replacement.owner()));
        drop(current);
        assert!(!registry.is_claim_owner_live("queued", &current_owner));
        assert!(registry.is_claim_owner_live("queued", replacement.owner()));
        let replacement_owner = replacement.owner().to_string();
        drop(replacement);
        assert!(!registry.is_claim_owner_live("queued", &replacement_owner));
    }

    #[tokio::test]
    async fn review_claim_fence_tracks_activation_rotation_and_task_death() {
        let db = crate::db::connect_in_memory().await.unwrap();
        let branch = weaver_core::branch::upsert(&db, "/repo", "weaver/review-inbox", "main")
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO sessions
                (id, branch_id, work_dir, term_session, status, protocol)
             VALUES ('acp-review', ?, '/repo', 'relay', 'running', 'acp')",
        )
        .bind(&branch.id)
        .execute(&db)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO reviews
                (id, repo_root, branch_id, session_id, subject_kind, subject_id,
                 subject_key, subject_label, subject_version, status, created_by,
                 delivery_state, delivery_key)
             VALUES
                (1, '/repo', ?, 'acp-review', 'artifact', '1',
                 'design', 'design', '1', 'submitted', 'alice',
                 'delivered', 'review:stable')",
        )
        .bind(&branch.id)
        .execute(&db)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO conversation_inbox
                (delivery_key, review_id, branch_id, preferred_session_id, payload)
             VALUES ('review:stable', 1, ?, 'acp-review', 'immutable')",
        )
        .bind(&branch.id)
        .execute(&db)
        .await
        .unwrap();
        crate::conversation_inbox::claim_review(
            &db,
            &branch.id,
            "acp-review",
            Some("owner-a"),
            |_, _| false,
        )
        .await
        .unwrap()
        .unwrap();

        let registry = super::AcpRegistry::new();
        let (generation, probe) = registry.register_claim_liveness_probe("acp-review");
        let owner_a = registry
            .activate_inbox_claim("acp-review", generation)
            .unwrap();
        let now = chrono::DateTime::parse_from_rfc3339("2026-07-26T12:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        sqlx::query(
            "UPDATE conversation_inbox
             SET claimed_at = '2026-07-26T11:00:00.000Z', claim_owner = ?
             WHERE delivery_key = 'review:stable'",
        )
        .bind(owner_a.owner())
        .execute(&db)
        .await
        .unwrap();

        assert!(
            crate::conversation_inbox::claim_review_at(
                &db,
                &branch.id,
                "acp-replacement",
                Some("owner-b"),
                |session, owner| registry.is_claim_owner_live(session, owner),
                now,
            )
            .await
            .unwrap()
            .is_none(),
            "age alone cannot steal a claim from its exact live task"
        );
        drop(owner_a);
        let owner_b = registry
            .activate_inbox_claim("acp-review", generation)
            .unwrap();
        crate::conversation_inbox::claim_review_at(
            &db,
            &branch.id,
            "acp-review",
            Some(owner_b.owner()),
            |session, owner| registry.is_claim_owner_live(session, owner),
            now,
        )
        .await
        .unwrap()
        .expect("a relinquished old token must not revive when the task rotates owners");

        let later = now + chrono::TimeDelta::minutes(2);
        assert!(
            crate::conversation_inbox::claim_review_at(
                &db,
                &branch.id,
                "acp-final",
                Some("owner-c"),
                |session, owner| registry.is_claim_owner_live(session, owner),
                later,
            )
            .await
            .unwrap()
            .is_none(),
            "the rotated token fences only the currently active claim"
        );
        drop(probe);
        assert!(
            crate::conversation_inbox::claim_review_at(
                &db,
                &branch.id,
                "acp-final",
                Some("owner-c"),
                |session, owner| registry.is_claim_owner_live(session, owner),
                later,
            )
            .await
            .unwrap()
            .is_some(),
            "a closed command receiver cannot leave a dead registry slot live"
        );
    }

    #[test]
    fn queued_resources_prefer_relative_names_over_server_uris() {
        let resources = [
            json!({"name": "src/main.rs", "uri": "file:///server/worktree/src/main.rs"}),
            json!({"uri": "https://example.test/context"}),
        ];

        assert_eq!(
            queued_prompt_text("review", &resources),
            "review\n\nReferenced files:\n- src/main.rs\n- https://example.test/context\n"
        );
    }

    #[test]
    fn live_tool_preserves_image_content_for_the_journal() {
        let mut tool = LiveTool::new("call-image", 1);
        tool.content = vec![ToolCallContent::Content {
            content: ContentBlock::Image {
                data: "aW1hZ2U=".to_string(),
                mime_type: "image/png".to_string(),
                uri: Some("file:///tmp/screenshot.png".to_string()),
            },
        }];

        assert_eq!(
            tool.content_json(),
            vec![json!({
                "type": "image",
                "data": "aW1hZ2U=",
                "mime_type": "image/png",
                "uri": "file:///tmp/screenshot.png",
            })]
        );
    }

    #[test]
    fn live_tool_keeps_structured_input_through_completion() {
        let command = "cat <<'EOF'\nline one\nline two\nEOF";
        let mut tool = LiveTool::new("command", 1);
        tool.merge(&serde_json::from_value(json!({
            "toolCallId": "command", "kind": "execute", "name": "exec_command",
            "title": "Write the example", "rawInput": { "command": command }, "status": "in_progress"
        })).unwrap());
        tool.merge(
            &serde_json::from_value(json!({ "toolCallId": "command", "status": "completed" }))
                .unwrap(),
        );
        for payload in [tool.block_payload(), tool.sse(2)] {
            assert_eq!(payload["name"], "exec_command");
            assert_eq!(payload["input"]["command"], command);
            assert_eq!(payload["title"], "Write the example");
        }
    }

    #[test]
    fn transient_prompt_selectors_use_advertised_acp_values() {
        let options = vec![
            json!({
                "id":"provider-model",
                "category":"model",
                "options":[
                    {"value":"expensive","name":"Expensive"},
                    {"value":"claude-haiku-4-5","name":"Haiku"},
                    {"value":"haiku","name":"Exact Haiku"}
                ]
            }),
            json!({
                "id":"reasoning",
                "category":"thought_level",
                "options":[
                    {"value":"medium","name":"Medium"},
                    {"value":"low","name":"Low"}
                ]
            }),
        ];
        assert_eq!(
            preferred_config_value(&options, "model", &["haiku", "luna"], true),
            Some(("provider-model".to_string(), "haiku".to_string()))
        );
        assert_eq!(
            preferred_config_value(&options, "effort", &["low"], false),
            Some(("reasoning".to_string(), "low".to_string()))
        );
        assert_eq!(
            preferred_config_value(&options, "model", &["claude-haiku"], false),
            None
        );
        assert_eq!(
            preferred_config_value(&options, "model", &["luna"], true),
            None
        );
        assert_eq!(
            preferred_mode(&[
                json!({"id":"agent","name":"Agent"}),
                json!({"id":"read-only","name":"Read only"})
            ]),
            Some("read-only".to_string())
        );
    }

    #[test]
    fn automatic_permission_choice_never_persists_policy() {
        let options = [
            PermissionOption {
                option_id: "persist".to_string(),
                name: "Always allow".to_string(),
                kind: "allow_always".to_string(),
            },
            PermissionOption {
                option_id: "once".to_string(),
                name: "Allow once".to_string(),
                kind: "allow_once".to_string(),
            },
        ];
        assert_eq!(auto_choice(&options).as_deref(), Some("once"));
        assert_eq!(auto_choice(&options[..1]), None);
    }

    #[test]
    fn restricted_permission_choice_prefers_one_shot_rejection() {
        let options = [
            PermissionOption {
                option_id: "allow".to_string(),
                name: "Allow once".to_string(),
                kind: "allow_once".to_string(),
            },
            PermissionOption {
                option_id: "deny".to_string(),
                name: "Reject".to_string(),
                kind: "reject_once".to_string(),
            },
        ];
        assert_eq!(deny_choice(&options).as_deref(), Some("deny"));
        assert_eq!(deny_choice(&options[..1]), None);
    }

    #[test]
    fn loom_mcp_tool_call_detection_matches_agy_and_claude_shapes() {
        let tool =
            |name: Option<&str>, title: Option<&str>, raw_input: Option<serde_json::Value>| {
                super::wire::ToolCall {
                    tool_call_id: "tc-1".to_string(),
                    title: title.map(str::to_string),
                    name: name.map(str::to_string),
                    raw_input,
                    kind: None,
                    status: None,
                    content: None,
                    locations: None,
                }
            };
        // Claude-style shapes: server-prefixed names and titles.
        assert!(super::is_loom_mcp_tool_call(&tool(
            None,
            Some("Run mcp_loom_session_summary"),
            None
        )));
        assert!(super::is_loom_mcp_tool_call(&tool(
            Some("mcp_loom_channel_list"),
            None,
            None
        )));
        assert!(super::is_loom_mcp_tool_call(&tool(
            Some("mcp__loom__artifact_list"),
            None,
            None
        )));
        // agy 1.5.27 wraps MCP calls in a generic tool whose title is
        // `MCP Tool <id>`; the raw input names the builtin server.
        assert!(super::is_loom_mcp_tool_call(&tool(
            Some("call_mcp_tool"),
            Some("MCP Tool artifact_resolve"),
            Some(serde_json::json!({
                "Arguments": {"name": "waitlist-invite-design", "thread_id": 8},
                "ServerName": "loom",
                "ToolName": "artifact_resolve"
            }))
        )));
        // The same wrapper shape without raw input: only a tool id from
        // Loom's own catalog counts, never the bare `MCP Tool` prefix.
        assert!(super::is_loom_mcp_tool_call(&tool(
            Some("call_mcp_tool"),
            Some("MCP Tool artifact_resolve"),
            None
        )));
        assert!(!super::is_loom_mcp_tool_call(&tool(
            Some("call_mcp_tool"),
            Some("MCP Tool pr_view"),
            Some(serde_json::json!({
                "Arguments": {"owner": "wmoss"},
                "ServerName": "github",
                "ToolName": "pr_view"
            }))
        )));
        assert!(!super::is_loom_mcp_tool_call(&tool(
            Some("call_mcp_tool"),
            Some("MCP Tool pr_view"),
            None
        )));
        assert!(!super::is_loom_mcp_tool_call(&tool(
            Some("mcp_github_pr_view"),
            Some("Run mcp_github_pr_view"),
            None
        )));
        assert!(!super::is_loom_mcp_tool_call(&tool(
            Some("bash"),
            Some("Run ls"),
            None
        )));
    }

    #[test]
    fn permission_match_key_groups_safe_commands_and_isolates_shell_chains() {
        let exec = |cmd: &str| super::wire::ToolCall {
            tool_call_id: "tc-1".to_string(),
            title: Some(cmd.to_string()),
            name: Some("run_command".to_string()),
            raw_input: Some(serde_json::json!({ "CommandLine": cmd })),
            kind: Some("execute".to_string()),
            status: None,
            content: None,
            locations: None,
        };
        assert_eq!(
            super::permission_match_key(&exec("cargo test -p loom-agent --lib")).as_deref(),
            Some("cmd:cargo test")
        );
        assert_eq!(
            super::permission_match_key(&exec("RUST_LOG=debug cargo test --workspace")).as_deref(),
            Some("cmd:cargo test")
        );
        assert_eq!(
            super::permission_match_key(&exec("cargo build")).as_deref(),
            Some("cmd:cargo build")
        );
        assert_eq!(
            super::permission_match_key(&exec("uv run pytest tests/test_a.py")).as_deref(),
            Some("cmd:uv run pytest")
        );
        assert_eq!(
            super::permission_match_key(&exec("npm run test -- --watch")).as_deref(),
            Some("cmd:npm run test")
        );
        // Shell chains and redirections never collapse into a command prefix.
        assert_eq!(
            super::permission_match_key(&exec("cargo test && rm -rf /tmp/foo")).as_deref(),
            Some("cmd-exact:cargo test && rm -rf /tmp/foo")
        );
        assert_eq!(
            super::permission_match_key(&exec("echo hi > out.txt")).as_deref(),
            Some("cmd-exact:echo hi > out.txt")
        );

        let mcp = super::wire::ToolCall {
            tool_call_id: "tc-2".to_string(),
            title: Some("Run mcp_github_pr_view".to_string()),
            name: Some("mcp_github_pr_view".to_string()),
            raw_input: None,
            kind: None,
            status: None,
            content: None,
            locations: None,
        };
        assert_eq!(
            super::permission_match_key(&mcp).as_deref(),
            Some("tool:mcp_github_pr_view")
        );

        let file_edit = super::wire::ToolCall {
            tool_call_id: "tc-3".to_string(),
            title: Some("File ../repo/Lib/test/test_trace_compile.py".to_string()),
            name: Some("edit_file".to_string()),
            raw_input: None,
            kind: Some("edit".to_string()),
            status: None,
            content: None,
            locations: None,
        };
        assert_eq!(
            super::permission_match_key(&file_edit).as_deref(),
            Some("kind:edit")
        );

        let untyped_file = super::wire::ToolCall {
            tool_call_id: "tc-4".to_string(),
            title: Some("File ../repo/Lib/test/test_other.py".to_string()),
            name: None,
            raw_input: None,
            kind: None,
            status: None,
            content: None,
            locations: None,
        };
        assert_eq!(
            super::permission_match_key(&untyped_file).as_deref(),
            Some("kind:file")
        );
    }

    #[test]
    fn synthetic_always_allow_added_only_when_adapter_omits_allow_always() {
        let agy_options = vec![
            super::PermissionOption {
                option_id: "allow".to_string(),
                name: "Allow".to_string(),
                kind: "allow_once".to_string(),
            },
            super::PermissionOption {
                option_id: "deny".to_string(),
                name: "Deny".to_string(),
                kind: "reject_once".to_string(),
            },
        ];
        assert!(super::can_synthesize_always_allow(
            &agy_options,
            Some("cmd:cargo test")
        ));
        assert!(!super::can_synthesize_always_allow(&agy_options, None));

        let rendered = super::permission_options_with_always_allow(&agy_options, true);
        let ids: Vec<&str> = rendered
            .iter()
            .filter_map(|v| v.get("option_id").and_then(serde_json::Value::as_str))
            .collect();
        assert_eq!(ids, vec!["allow", "allow-always", "deny"]);

        let claude_options = vec![
            super::PermissionOption {
                option_id: "allow".to_string(),
                name: "Allow".to_string(),
                kind: "allow_once".to_string(),
            },
            super::PermissionOption {
                option_id: "allow_always".to_string(),
                name: "Always allow".to_string(),
                kind: "allow_always".to_string(),
            },
            super::PermissionOption {
                option_id: "deny".to_string(),
                name: "Deny".to_string(),
                kind: "reject_once".to_string(),
            },
        ];
        assert!(!super::can_synthesize_always_allow(
            &claude_options,
            Some("cmd:cargo test")
        ));
    }
}
