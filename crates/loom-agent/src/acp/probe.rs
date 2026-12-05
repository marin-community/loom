//! One ACP session that lists a harness's models and reads each model's options.
//!
//! The session is ephemeral: initialize, `session/new`, then
//! `session/set_config_option` for the models this reconcile still needs.
//! Per-model failures are recorded and the loop continues.
//!
//! The transport is the `agent-client-protocol` crate: the probe spawns the
//! adapter through [`AcpAgent`] and speaks JSON-RPC through the crate's
//! connection, with [`ProbeSession`] abstracting the session so tests can
//! script one without a live adapter.

use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use serde_json::Value;
use tokio::sync::oneshot;

use crate::catalog::selectors::{current_model, model_choices, model_option_id};

use agent_client_protocol::v1::{ConnectionTo, Dispatch};
use agent_client_protocol::{AcpAgent, AcpAgentConfig, Client, UntypedMessage};

/// How long one probe request may take. A healthy adapter answers in
/// milliseconds; ten seconds is a generous ceiling that still bounds a boot
/// probe's worst case. `LOOM_ACP_REQUEST_TIMEOUT_MS` tightens it for tests.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

fn request_timeout() -> Duration {
    std::env::var("LOOM_ACP_REQUEST_TIMEOUT_MS")
        .ok()
        .and_then(|ms| ms.parse().ok())
        .map(Duration::from_millis)
        .unwrap_or(REQUEST_TIMEOUT)
}

/// One model the handshake listed.
#[derive(Debug, Clone)]
pub struct ListedModel {
    pub id: String,
    pub label: String,
}

#[derive(Debug, Clone)]
pub struct Handshake {
    pub version: String,
    pub models: Vec<ListedModel>,
    pub default_model: Option<String>,
    pub default_options: Vec<Value>,
    /// Id of the model config option on this session. Adapters do not all
    /// spell it `model`.
    pub model_config_id: String,
}

/// What one reconcile needs from a probe. Tests supply a scripted session;
/// production opens a live adapter.
pub trait ProbeSession {
    fn handshake(&self) -> &Handshake;
    fn fetch_model(
        &mut self,
        model_id: &str,
    ) -> impl std::future::Future<Output = Result<Vec<Value>>> + Send;
}

/// A handle the connection task uses to answer one model fetch.
type FetchReply = oneshot::Sender<Result<Vec<Value>>>;

/// A live probe: one adapter subprocess driven over the `agent-client-protocol`
/// crate's connection. The connection task serves model fetches until this
/// session (and its request channel) is dropped, which ends the connection and
/// kills the child.
pub struct LiveSession {
    handshake: Handshake,
    fetch_tx: tokio::sync::mpsc::Sender<(String, FetchReply)>,
    /// The harness's isolated adapter state ([`Harness::probe_env`]), kept
    /// alive for as long as the adapter may still be writing into it.
    state: Option<tempfile::TempDir>,
}

impl LiveSession {
    /// The throwaway directory this probe's adapter state is isolated to, or
    /// `None` when the harness declares no isolation env.
    pub fn state_dir(&self) -> Option<&std::path::Path> {
        self.state.as_ref().map(|dir| dir.path())
    }

    pub async fn open(command: &str, harness: &str, env: &[(String, String)]) -> Result<Self> {
        // A probe steers the adapter through every model's options; an
        // adapter that persists selections (Cursor writes its account
        // default model) must only ever steer itself, so the harness maps a
        // throwaway directory onto whatever its adapter honors. The
        // directory lives as long as the returned handle, and a harness
        // with no isolation env drops it again immediately.
        let scratch = tempfile::tempdir().context("creating the probe state dir")?;
        let probe_env = crate::harnesses::for_kind_str(harness)
            .map(|harness| harness.probe_env(scratch.path()))
            .unwrap_or_default();
        let state = (!probe_env.is_empty()).then_some(scratch);
        let mut config = AcpAgentConfig::new("sh").arg("-c").arg(command);
        for (name, value) in env {
            config = config.env(name, value);
        }
        for (name, value) in &probe_env {
            config = config.env(name, value);
        }
        let agent = AcpAgent::new(config);
        let command = command.to_string();
        let harness = harness.to_string();

        let (ready_tx, ready_rx) = oneshot::channel::<Result<Handshake>>();
        let (fallback_tx, fallback_rx) = oneshot::channel::<Result<Handshake>>();
        let (fetch_tx, fetch_rx) = tokio::sync::mpsc::channel::<(String, FetchReply)>(8);

        weaver_core::spawn_boxed(Box::pin(async move {
            let probed = Client
                .v1()
                .name("loom-catalogue-probe")
                .on_receive_dispatch(
                    async |dispatch: Dispatch<UntypedMessage, UntypedMessage>, _cx| {
                        match dispatch {
                            // A probe runs no prompts, so a permission request
                            // has no one to ask: cancel it rather than reply
                            // with a shapeless empty result, and name any
                            // other request as unsupported. The payload
                            // rides wire's pinned nested shape: a strict
                            // adapter deserializes the response as
                            // RequestPermissionResponse.
                            Dispatch::Request(request, responder) => {
                                if request.method
                                    == crate::acp::wire::method::SESSION_REQUEST_PERMISSION
                                {
                                    responder.respond(crate::acp::wire::permission_cancelled())
                                } else {
                                    responder.respond_with_error(
                                        agent_client_protocol::Error::method_not_found(),
                                    )
                                }
                            }
                            // The probe journals nothing; updates are noise.
                            Dispatch::Notification(_) => Ok(()),
                            Dispatch::Response(result, router) => router.route_with_result(result),
                        }
                    },
                    agent_client_protocol::on_receive_dispatch!(),
                )
                .connect_with(
                    agent,
                    |cx: ConnectionTo<agent_client_protocol::Agent>| async move {
                        probe_session(&cx, &harness, &command, ready_tx, fetch_rx)
                            .await
                            .map_err(agent_client_protocol::Error::from)
                    },
                )
                .await;
            // The handshake channel is one-shot: a probe that got as far as
            // `session/new` already reported success, and this fallback lands
            // nowhere. Only a failure before the handshake surfaces here.
            let _ = fallback_tx.send(Err(match probed {
                Err(error) => anyhow!("catalogue probe failed: {error}"),
                Ok(()) => anyhow!("catalogue probe closed before the handshake"),
            }));
        }));

        // `ready_rx` resolves either with the handshake or by closing when
        // the probe ends; in the closing case the fallback send — which runs
        // right after the connection resolves — carries why. Awaiting them
        // sequentially cannot mistake the close for a silent death; a select
        // could, racing the two channels.
        let handshake = match ready_rx.await {
            Ok(handshake) => handshake?,
            Err(_) => fallback_rx
                .await
                .map_err(|_| anyhow!("catalogue probe task ended before the handshake"))??,
        };
        Ok(Self {
            handshake,
            fetch_tx,
            state,
        })
    }
}

/// The probe's half of the connection: handshake, then serve model fetches
/// until the session handle (and its channel) is dropped.
async fn probe_session(
    cx: &ConnectionTo<agent_client_protocol::Agent>,
    harness: &str,
    command: &str,
    ready_tx: oneshot::Sender<Result<Handshake>>,
    mut fetch_rx: tokio::sync::mpsc::Receiver<(String, FetchReply)>,
) -> Result<()> {
    let initialized = request(
        cx,
        "initialize",
        crate::acp::wire::initialize_params(harness),
        request_timeout(),
    )
    .await
    .context("initializing the adapter")?;
    let version = initialized
        .get("agentInfo")
        .and_then(|info| info.get("version"))
        .and_then(Value::as_str)
        .filter(|version| !version.is_empty())
        .unwrap_or(command)
        .to_string();

    let created = request(
        cx,
        "session/new",
        serde_json::json!({
            "cwd": std::env::temp_dir().to_string_lossy(),
            "mcpServers": [],
        }),
        request_timeout(),
    )
    .await
    .context("opening the catalogue session")?;
    let session_id = created
        .get("sessionId")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("session/new returned no sessionId"))?
        .to_string();
    let config_options = config_options_of(&created);
    let models = listed_models(&created, &config_options);
    if models.is_empty() {
        anyhow::bail!("session/new advertised no models");
    }
    let handshake = Handshake {
        version,
        models,
        default_model: current_model(&config_options),
        model_config_id: model_option_id(&config_options)
            .unwrap_or("model")
            .to_string(),
        default_options: config_options,
    };

    let model_config_id = handshake.model_config_id.clone();
    let _ = ready_tx.send(Ok(handshake));
    // A harness whose adapter rate-limits rapid option reads declares a probe
    // pace; honour it before each per-model fetch.
    let pace = crate::harnesses::for_kind_str(harness)
        .map(|harness| harness.probe_pace())
        .unwrap_or(Duration::ZERO);
    while let Some((model_id, reply)) = fetch_rx.recv().await {
        if !pace.is_zero() {
            tokio::time::sleep(pace).await;
        }
        let _ = reply.send(set_model_options(cx, &session_id, &model_config_id, &model_id).await);
    }
    Ok(())
}

impl ProbeSession for LiveSession {
    fn handshake(&self) -> &Handshake {
        &self.handshake
    }

    async fn fetch_model(&mut self, model_id: &str) -> Result<Vec<Value>> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.fetch_tx
            .send((model_id.to_string(), reply_tx))
            .await
            .map_err(|_| anyhow!("catalogue probe connection is gone"))?;
        reply_rx
            .await
            .map_err(|_| anyhow!("catalogue probe dropped a fetch reply"))?
    }
}

/// Send one request and await its response within `timeout`.
async fn request(
    cx: &ConnectionTo<agent_client_protocol::Agent>,
    method_name: &str,
    params: Value,
    timeout: Duration,
) -> Result<Value> {
    let sent = cx
        .send_request::<UntypedMessage>(UntypedMessage::new(method_name, params)?)
        .block_task();
    match tokio::time::timeout(timeout, sent).await {
        Ok(result) => result.with_context(|| format!("ACP {method_name} failed")),
        Err(_) => anyhow::bail!("timed out waiting for ACP {method_name} after {timeout:?}"),
    }
}

/// Select one model and return the full refreshed option set.
async fn set_model_options(
    cx: &ConnectionTo<agent_client_protocol::Agent>,
    session_id: &str,
    config_id: &str,
    model_id: &str,
) -> Result<Vec<Value>> {
    let response = request(
        cx,
        "session/set_config_option",
        serde_json::json!({
            "sessionId": session_id,
            "configId": config_id,
            "value": model_id,
        }),
        request_timeout(),
    )
    .await
    .with_context(|| format!("fetching options for model {model_id}"))?;
    let options = config_options_of(&response);
    if options.is_empty() {
        anyhow::bail!("session/set_config_option returned no configOptions");
    }
    Ok(options)
}

pub(crate) fn client_capabilities(harness: &str) -> Value {
    match crate::harnesses::for_kind_str(harness).and_then(|h| h.initialize_meta()) {
        Some(meta) => serde_json::json!({ "_meta": meta }),
        None => serde_json::json!({}),
    }
}

fn config_options_of(result: &Value) -> Vec<Value> {
    result
        .get("configOptions")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

fn listed_models(result: &Value, config_options: &[Value]) -> Vec<ListedModel> {
    let from_options = model_choices(config_options)
        .into_iter()
        .map(|choice| ListedModel {
            id: choice.id,
            label: choice.label,
        })
        .collect::<Vec<_>>();
    if !from_options.is_empty() {
        return from_options;
    }
    result
        .get("models")
        .and_then(|models| models.get("availableModels"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|model| {
            let id = model.get("modelId").and_then(Value::as_str)?.to_string();
            let label = model
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or(&id)
                .to_string();
            Some(ListedModel { id, label })
        })
        .collect()
}

/// A probe whose handshake and per-model results are fixed. `Err` entries are
/// per-model failures; a missing id is also a failure.
#[cfg(test)]
pub struct ScriptedSession {
    pub handshake: Handshake,
    pub fetched: std::collections::HashMap<String, Result<Vec<Value>, String>>,
}

#[cfg(test)]
impl ProbeSession for ScriptedSession {
    fn handshake(&self) -> &Handshake {
        &self.handshake
    }

    async fn fetch_model(&mut self, model_id: &str) -> Result<Vec<Value>> {
        match self.fetched.get(model_id) {
            Some(Ok(options)) => Ok(options.clone()),
            Some(Err(error)) => Err(anyhow!(error.clone())),
            None => Err(anyhow!("no scripted options for {model_id}")),
        }
    }
}
