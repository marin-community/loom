//! One ACP session that lists a harness's models and reads each model's options.
//!
//! The session is ephemeral: initialize, `session/new`, then
//! `session/set_config_option` for the models this reconcile still needs.
//! Per-model failures are recorded and the loop continues.

use std::time::Duration;

use agent_client_protocol::v1::schema::{
    RequestPermissionOutcome, RequestPermissionRequest, RequestPermissionResponse,
};
use agent_client_protocol::v1::Responder;
use agent_client_protocol::{AcpAgent, AcpAgentConfig, Agent, Client, ConnectTo, JsonRpcRequest};
use anyhow::{anyhow, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::{mpsc, oneshot};
use tokio::time::timeout;

use super::wire;
use crate::catalog::selectors::{self, current_model, model_choices, model_option_id};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);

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

pub struct LiveSession {
    handshake: Handshake,
    requests: mpsc::Sender<(String, oneshot::Sender<Result<Vec<Value>>>)>,
    connection: tokio::task::JoinHandle<()>,
    pace: Duration,
}

impl LiveSession {
    pub async fn open(command: &str, harness: &str, env: &[(String, String)]) -> Result<Self> {
        let agent = AcpAgent::new(
            AcpAgentConfig::new("sh")
                .args(["-c", command])
                .envs(env.iter().cloned()),
        );
        Self::open_with(agent, command, harness).await
    }

    async fn open_with(
        agent: impl ConnectTo<Client>,
        command: &str,
        harness: &str,
    ) -> Result<Self> {
        let (ready_tx, ready_rx) = oneshot::channel();
        let (requests, mut requested) =
            mpsc::channel::<(String, oneshot::Sender<Result<Vec<Value>>>)>(1);
        let command_owned = command.to_string();
        let harness_owned = harness.to_string();
        let harness_log = harness_owned.clone();
        let connection = tokio::spawn(async move {
            let result = agent_client_protocol::Client
                .v1()
                .on_receive_request(
                    |_request: RequestPermissionRequest,
                     responder: Responder<RequestPermissionResponse>,
                     _cx| async move {
                        responder.respond(RequestPermissionResponse::new(
                            RequestPermissionOutcome::Cancelled,
                        ))
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .connect_with(
                    agent,
                    move |cx: agent_client_protocol::v1::ConnectionTo<Agent>| async move {
                        let opened = open_probe(&cx, &command_owned, &harness_owned).await;
                        let (handshake, session_id) = match opened {
                            Ok(opened) => opened,
                            Err(error) => {
                                let _ = ready_tx.send(Err(error));
                                return Ok(());
                            }
                        };
                        let model_config_id = handshake.model_config_id.clone();
                        let _ = ready_tx.send(Ok(handshake));
                        while let Some((model_id, reply)) = requested.recv().await {
                            let request = SetConfigOptionRequest(wire::set_config_option_params(
                                &session_id,
                                &model_config_id,
                                Value::String(model_id),
                            ));
                            let result =
                                timeout(REQUEST_TIMEOUT, cx.send_request(request).block_task())
                                    .await
                                    .map_err(|_| anyhow!("timed out fetching ACP model options"))
                                    .and_then(|result| result.map_err(Into::into))
                                    .and_then(|value| {
                                        let options = config_options_of(&value);
                                        if options.is_empty() {
                                            Err(anyhow!(
                                        "session/set_config_option returned no configOptions"
                                    ))
                                        } else {
                                            Ok(options)
                                        }
                                    });
                            let _ = reply.send(result);
                        }
                        Ok(())
                    },
                )
                .await;
            if let Err(error) = result {
                tracing::warn!(harness = %harness_log, %error, "catalogue ACP connection ended");
            }
        });
        let opened = async {
            timeout(REQUEST_TIMEOUT * 2, ready_rx)
                .await
                .context("timed out opening catalogue ACP connection")??
                .with_context(|| format!("opening {harness} catalogue probe"))
        }
        .await;
        let handshake = match opened {
            Ok(handshake) => handshake,
            Err(error) => {
                connection.abort();
                return Err(error);
            }
        };
        Ok(Self {
            handshake,
            requests,
            connection,
            pace: pace_for(harness),
        })
    }
}

impl ProbeSession for LiveSession {
    fn handshake(&self) -> &Handshake {
        &self.handshake
    }

    async fn fetch_model(&mut self, model_id: &str) -> Result<Vec<Value>> {
        if !self.pace.is_zero() {
            tokio::time::sleep(self.pace).await;
        }
        let (reply, received) = oneshot::channel();
        self.requests
            .send((model_id.to_string(), reply))
            .await
            .context("catalogue ACP connection closed")?;
        received.await.context("catalogue ACP connection closed")?
    }
}

impl Drop for LiveSession {
    fn drop(&mut self) {
        self.connection.abort();
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonRpcRequest)]
#[request(method = "initialize", response = serde_json::Value)]
#[serde(transparent)]
struct InitializeRequest(Value);

#[derive(Debug, Clone, Serialize, Deserialize, JsonRpcRequest)]
#[request(method = "session/new", response = serde_json::Value)]
#[serde(transparent)]
struct NewSessionRequest(Value);

#[derive(Debug, Clone, Serialize, Deserialize, JsonRpcRequest)]
#[request(method = "session/set_config_option", response = serde_json::Value)]
#[serde(transparent)]
struct SetConfigOptionRequest(Value);

async fn open_probe(
    cx: &agent_client_protocol::v1::ConnectionTo<Agent>,
    command: &str,
    harness: &str,
) -> Result<(Handshake, String)> {
    let initialized = timeout(
        REQUEST_TIMEOUT,
        cx.send_request(InitializeRequest(wire::initialize_params(harness)))
            .block_task(),
    )
    .await
    .context("timed out initializing ACP catalogue probe")??;
    let version = initialized
        .get("agentInfo")
        .and_then(|info| info.get("version"))
        .and_then(Value::as_str)
        .filter(|version| !version.is_empty())
        .unwrap_or(command)
        .to_string();
    let cwd = std::env::temp_dir();
    let created = timeout(
        REQUEST_TIMEOUT,
        cx.send_request(NewSessionRequest(wire::new_session_params(
            &cwd.to_string_lossy(),
            &[],
            &[],
            None,
        )))
        .block_task(),
    )
    .await
    .context("timed out creating ACP catalogue session")??;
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
    Ok((
        Handshake {
            version,
            models,
            default_model: current_model(&config_options),
            model_config_id: model_option_id(&config_options)
                .unwrap_or("model")
                .to_string(),
            default_options: config_options,
        },
        session_id,
    ))
}

pub fn pace_for(harness: &str) -> Duration {
    crate::agent_kind::BuiltinAgentKind::parse(harness)
        .map(crate::agent::probe_pace)
        .unwrap_or(Duration::ZERO)
}

pub(crate) fn client_capabilities(harness: &str) -> Value {
    match selectors::initialize_meta(harness) {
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

#[cfg(test)]
mod tests {
    use super::*;
    use agent_client_protocol_test::testy::v1::Testy;

    #[tokio::test]
    async fn testy_handshake_reports_the_missing_model_catalogue() {
        let error = LiveSession::open_with(Testy::new(), "testy", "claude")
            .await
            .err()
            .expect("Testy does not advertise a model picker");
        assert!(format!("{error:#}").contains("advertised no models"));
    }

    #[tokio::test]
    async fn fake_adapter_fetches_model_options_through_the_sdk() {
        let fixture = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../loom/tests/fixtures/fake-acp-agent.mjs"
        );
        let command = format!("node {fixture}");
        let mut session = LiveSession::open(&command, "claude", &[]).await.unwrap();
        assert_eq!(session.handshake().models.len(), 2);
        let options = session.fetch_model("fake-deep").await.unwrap();
        assert_eq!(current_model(&options).as_deref(), Some("fake-deep"));
    }
}
