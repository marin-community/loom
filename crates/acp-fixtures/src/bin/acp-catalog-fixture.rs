//! A minimal ACP agent whose advertised catalogue the test suite controls.
//!
//! Unlike the deterministic `acp-testy` agent, this fixture advertises the
//! `configOptions` surface loom's catalogue probe and model picker consume: a
//! model selector whose per-model effort and fast choices differ, plus
//! `SessionModeState` modes. Tests steer it through environment variables:
//!
//! - `ACP_FIXTURE_MODELS` — JSON `[{"id":"…","label":"…","efforts":["…"],"fast":bool}]`
//!   replacing the default model table.
//! - `ACP_FIXTURE_FAIL_MODELS` — comma-separated model ids whose selection
//!   fails, exercising per-model reconcile error paths.
//! - `ACP_FIXTURE_HANG_METHOD` — an ACP method (`initialize`, `session/new`,
//!   `session/set_config_option`) that never answers, exercising caller
//!   timeouts.
//! - `ACP_FIXTURE_MIN_INTERVAL_MS` — model an adapter that rate-limits
//!   `session/set_config_option`: a call arriving less than this long after
//!   the previous one answers with an error, exercising the probe's
//!   per-harness pacing.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use agent_client_protocol::v1::schema::SessionUpdate;
use agent_client_protocol::v1::schema::{
    AgentCapabilities, CancelNotification, ContentBlock, ContentChunk, Implementation,
    InitializeRequest, InitializeResponse, LoadSessionRequest, LoadSessionResponse,
    McpCapabilities, MessageId, NewSessionRequest, NewSessionResponse, PromptRequest,
    PromptResponse, SessionConfigId, SessionConfigOption, SessionConfigOptionCategory,
    SessionConfigOptionValue, SessionConfigSelectOption, SessionConfigValueId, SessionId,
    SessionMode, SessionModeId, SessionModeState, SessionNotification,
    SetSessionConfigOptionRequest, SetSessionConfigOptionResponse, SetSessionModeRequest,
    SetSessionModeResponse, StopReason, TextContent,
};
use agent_client_protocol::v1::{ConnectionTo, Responder};
use agent_client_protocol::{Agent, Client, Error, Result, Stdio};

/// One advertised model: the effort values and fast toggle it supports.
#[derive(Debug, Clone)]
struct FixtureModel {
    id: String,
    label: String,
    efforts: Vec<String>,
    fast: bool,
}

impl FixtureModel {
    fn from_json(value: &serde_json::Value) -> Option<Self> {
        let id = value.get("id")?.as_str()?;
        Some(Self {
            id: id.to_string(),
            label: value
                .get("label")
                .and_then(serde_json::Value::as_str)
                .unwrap_or(id)
                .to_string(),
            efforts: value
                .get("efforts")
                .and_then(serde_json::Value::as_array)
                .map(|entries| {
                    entries
                        .iter()
                        .filter_map(|effort| effort.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default(),
            fast: value
                .get("fast")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(true),
        })
    }

    /// The Cursor-style bundled id a client that has *not* opted into the
    /// parameterized picker sees: the model's defaults ride the id in
    /// brackets instead of arriving as separate per-model options.
    fn bundled_id(&self) -> String {
        let mut annotations = Vec::new();
        if let Some(effort) = self.efforts.first() {
            annotations.push(format!("effort={effort}"));
        }
        annotations.push(format!("fast={}", self.fast));
        format!("{}[{}]", self.id, annotations.join(","))
    }
}

fn default_models() -> Vec<FixtureModel> {
    [
        ("fixture-alpha", "Fixture Alpha", vec!["low", "high"]),
        (
            "fixture-beta",
            "Fixture Beta",
            vec!["low", "medium", "high"],
        ),
        ("fixture-gamma", "Fixture Gamma", vec![]),
    ]
    .into_iter()
    .map(
        |(id, label, efforts): (&str, &str, Vec<&str>)| FixtureModel {
            id: id.to_string(),
            label: label.to_string(),
            efforts: efforts.into_iter().map(str::to_string).collect(),
            fast: true,
        },
    )
    .collect()
}

fn configured_models() -> Vec<FixtureModel> {
    let Ok(spec) = std::env::var("ACP_FIXTURE_MODELS") else {
        return default_models();
    };
    serde_json::from_str::<serde_json::Value>(&spec)
        .ok()
        .and_then(|value| value.as_array().cloned())
        .map(|entries| {
            entries
                .iter()
                .filter_map(FixtureModel::from_json)
                .collect::<Vec<_>>()
        })
        .filter(|models| !models.is_empty())
        .unwrap_or_else(default_models)
}

fn failing_models() -> Vec<String> {
    std::env::var("ACP_FIXTURE_FAIL_MODELS")
        .ok()
        .map(|spec| {
            spec.split(',')
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .map(str::to_string)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default()
}

fn capitalize(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

/// The live selector values of one fixture session.
#[derive(Clone, Default)]
struct Session {
    model: Option<String>,
    effort: Option<String>,
    fast: Option<bool>,
    mode: Option<String>,
}

struct CatalogFixture {
    models: Vec<FixtureModel>,
    fail_models: Vec<String>,
    hang_method: Option<String>,
    /// Tests set `ACP_FIXTURE_MIN_INTERVAL_MS` to model an adapter that
    /// rate-limits `session/set_config_option`: a call arriving less than
    /// this long after the previous one answers with an error.
    min_interval: Option<Duration>,
    last_config_at: Mutex<Option<Instant>>,
    sessions: Mutex<HashMap<SessionId, Session>>,
    next_session: Mutex<u64>,
    /// Whether the client opted into the parameterized model picker via
    /// `clientCapabilities._meta` at `initialize` — Cursor's rule. Without
    /// the opt-in the model's parameters bundle into its id and no separate
    /// per-model options are advertised.
    parameterized_picker: Mutex<bool>,
}

impl CatalogFixture {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            models: configured_models(),
            fail_models: failing_models(),
            hang_method: std::env::var("ACP_FIXTURE_HANG_METHOD").ok(),
            min_interval: std::env::var("ACP_FIXTURE_MIN_INTERVAL_MS")
                .ok()
                .and_then(|ms| ms.parse().ok())
                .map(Duration::from_millis),
            last_config_at: Mutex::new(None),
            sessions: Mutex::new(HashMap::new()),
            next_session: Mutex::new(0),
            parameterized_picker: Mutex::new(false),
        })
    }

    fn hangs_on(&self, method: &str) -> bool {
        self.hang_method.as_deref() == Some(method)
    }

    fn model_of(&self, session: &Session) -> &FixtureModel {
        session
            .model
            .as_deref()
            .and_then(|id| self.models.iter().find(|model| model.id == id))
            .unwrap_or(&self.models[0])
    }

    /// The full `configOptions` set for a session's current model. A client
    /// that has not opted into the parameterized picker gets the Cursor-style
    /// bundled surface instead: model ids carrying their defaults in brackets
    /// and no separate effort/fast options.
    fn config_options(&self, session: &Session) -> Vec<SessionConfigOption> {
        let model = self.model_of(session);
        let parameterized = *self.parameterized_picker.lock().unwrap();
        if !parameterized {
            return vec![SessionConfigOption::select(
                SessionConfigId::new("model"),
                "Model",
                SessionConfigValueId::new(model.bundled_id()),
                self.models
                    .iter()
                    .map(|entry| {
                        SessionConfigSelectOption::new(entry.bundled_id(), entry.label.clone())
                    })
                    .collect::<Vec<_>>(),
            )
            .category(SessionConfigOptionCategory::Model)];
        }
        let mut options = vec![SessionConfigOption::select(
            SessionConfigId::new("model"),
            "Model",
            SessionConfigValueId::new(model.id.clone()),
            self.models
                .iter()
                .map(|entry| SessionConfigSelectOption::new(entry.id.clone(), entry.label.clone()))
                .collect::<Vec<_>>(),
        )
        .category(SessionConfigOptionCategory::Model)];
        if !model.efforts.is_empty() {
            options.push(
                SessionConfigOption::select(
                    SessionConfigId::new("effort"),
                    "Effort",
                    SessionConfigValueId::new(
                        session
                            .effort
                            .clone()
                            .unwrap_or_else(|| model.efforts[0].clone()),
                    ),
                    model
                        .efforts
                        .iter()
                        .map(|effort| {
                            SessionConfigSelectOption::new(effort.clone(), capitalize(effort))
                        })
                        .collect::<Vec<_>>(),
                )
                .category(SessionConfigOptionCategory::ThoughtLevel),
            );
        }
        if model.fast {
            options.push(
                SessionConfigOption::boolean(
                    SessionConfigId::new("fast"),
                    "Fast mode",
                    session.fast.unwrap_or(false),
                )
                .category(SessionConfigOptionCategory::ModelConfig),
            );
        }
        options
    }

    fn modes(&self, session: &Session) -> SessionModeState {
        // A client that opted into the parameterized picker is Cursor-shaped,
        // and Cursor brings its own mode vocabulary: `agent` (its default,
        // routing every tool call through approval), `plan` and `ask`.
        if *self.parameterized_picker.lock().unwrap() {
            let current = session.mode.as_deref().unwrap_or("agent");
            return SessionModeState::new(
                SessionModeId::new(current),
                vec![
                    SessionMode::new(SessionModeId::new("agent"), "Agent"),
                    SessionMode::new(SessionModeId::new("plan"), "Plan"),
                    SessionMode::new(SessionModeId::new("ask"), "Ask"),
                ],
            );
        }
        let current = session.mode.as_deref().unwrap_or("default");
        SessionModeState::new(
            SessionModeId::new(current),
            vec![
                SessionMode::new(SessionModeId::new("default"), "Default"),
                SessionMode::new(SessionModeId::new("plan"), "Plan"),
            ],
        )
    }

    fn session_snapshot(&self, session_id: &SessionId) -> Session {
        self.sessions
            .lock()
            .unwrap()
            .get(session_id)
            .cloned()
            .unwrap_or_default()
    }

    fn handle_new_session(
        &self,
        _request: NewSessionRequest,
        responder: Responder<NewSessionResponse>,
    ) -> Result<()> {
        let session_id = {
            let mut next = self.next_session.lock().unwrap();
            *next += 1;
            SessionId::new(format!("fixture-session-{next}"))
        };
        let mut sessions = self.sessions.lock().unwrap();
        let session = sessions.entry(session_id.clone()).or_default();
        *session = Session::default();
        let snapshot = session.clone();
        drop(sessions);
        responder.respond(
            NewSessionResponse::new(session_id)
                .modes(self.modes(&snapshot))
                .config_options(self.config_options(&snapshot)),
        )
    }

    fn handle_load_session(
        &self,
        request: LoadSessionRequest,
        responder: Responder<LoadSessionResponse>,
    ) -> Result<()> {
        let session = self.session_snapshot(&request.session_id);
        responder.respond(
            LoadSessionResponse::new()
                .modes(self.modes(&session))
                .config_options(self.config_options(&session)),
        )
    }

    fn handle_set_config_option(
        &self,
        request: SetSessionConfigOptionRequest,
        responder: Responder<SetSessionConfigOptionResponse>,
    ) -> Result<()> {
        if let Some(min) = self.min_interval {
            let mut last = self.last_config_at.lock().unwrap();
            if last.is_some_and(|last| last.elapsed() < min) {
                return responder.respond_with_error(Error::internal_error());
            }
            *last = Some(Instant::now());
        }
        let requested = match &request.value {
            SessionConfigOptionValue::ValueId { value } => value.to_string(),
            SessionConfigOptionValue::Boolean { value } => value.to_string(),
            _ => return responder.respond_with_error(Error::invalid_params()),
        };
        let mut sessions = self.sessions.lock().unwrap();
        let Some(session) = sessions.get_mut(&request.session_id) else {
            return responder.respond_with_error(Error::invalid_params());
        };
        match request.config_id.0.as_ref() {
            "model" => {
                if self.fail_models.contains(&requested) {
                    return responder.respond_with_error(Error::internal_error());
                }
                if !self.models.iter().any(|model| model.id == requested) {
                    return responder.respond_with_error(Error::invalid_params());
                }
                // Cursor-style persistence: the adapter records the selected
                // model in its account config. A client that isolated the
                // adapter with `CURSOR_CONFIG_DIR` (loom's catalogue probe)
                // only ever steers itself; without it the write lands in the
                // operator's real config.
                if let Ok(dir) = std::env::var("CURSOR_CONFIG_DIR") {
                    let _ = std::fs::create_dir_all(&dir);
                    let _ = std::fs::write(
                        std::path::Path::new(&dir).join("cli-config.json"),
                        serde_json::json!({ "model": requested }).to_string(),
                    );
                }
                session.model = Some(requested);
                session.effort = None;
            }
            "effort" => session.effort = Some(requested),
            "fast" => session.fast = requested.parse().ok(),
            "mode" => session.mode = Some(requested),
            _ => return responder.respond_with_error(Error::invalid_params()),
        }
        let snapshot = session.clone();
        drop(sessions);
        responder.respond(SetSessionConfigOptionResponse::new(
            self.config_options(&snapshot),
        ))
    }

    fn handle_set_mode(
        &self,
        request: SetSessionModeRequest,
        responder: Responder<SetSessionModeResponse>,
    ) -> Result<()> {
        if let Some(session) = self.sessions.lock().unwrap().get_mut(&request.session_id) {
            session.mode = Some(request.mode_id.0.to_string());
        }
        responder.respond(SetSessionModeResponse::new())
    }

    fn handle_prompt(
        &self,
        request: PromptRequest,
        responder: Responder<PromptResponse>,
        connection: ConnectionTo<Client>,
    ) -> Result<()> {
        let text = request
            .prompt
            .iter()
            .filter_map(|block| match block {
                ContentBlock::Text(text) => Some(text.text.clone()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join(" ");
        let session = self.session_snapshot(&request.session_id);
        let echo = format!("{} says: {text}", self.model_of(&session).label);
        connection.send_notification(SessionNotification::new(
            request.session_id.clone(),
            SessionUpdate::AgentMessageChunk(
                ContentChunk::new(ContentBlock::Text(TextContent::new(echo))).message_id(
                    MessageId::new(format!("fixture-echo-{}", std::process::id())),
                ),
            ),
        ))?;
        responder.respond(PromptResponse::new(StopReason::EndTurn))
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .init();

    let fixture = CatalogFixture::new();

    let init_fixture = fixture.clone();
    let new_fixture = fixture.clone();
    let load_fixture = fixture.clone();
    let config_fixture = fixture.clone();
    let mode_fixture = fixture.clone();
    let prompt_fixture = fixture;

    Agent
        .v1()
        .name("acp-catalog-fixture")
        .on_receive_request(
            async move |request: InitializeRequest, responder, _cx| {
                if init_fixture.hangs_on("initialize") {
                    let never: Result<()> = std::future::pending().await;
                    return never;
                }
                // Cursor's rule: the parameterized picker opt-in rides
                // `clientCapabilities._meta`. A client that sends it anywhere
                // else (or not at all) gets bundled model ids.
                let parameterized = request
                    .client_capabilities
                    .meta
                    .as_ref()
                    .and_then(|meta| meta.get("parameterizedModelPicker"))
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false);
                *init_fixture.parameterized_picker.lock().unwrap() = parameterized;
                responder.respond(
                    InitializeResponse::new(request.protocol_version)
                        .agent_info(Implementation::new(
                            "acp-catalog-fixture",
                            env!("CARGO_PKG_VERSION"),
                        ))
                        .agent_capabilities(
                            AgentCapabilities::new()
                                .load_session(true)
                                .mcp_capabilities(McpCapabilities::new().http(true)),
                        ),
                )
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: NewSessionRequest, responder, _cx| {
                if new_fixture.hangs_on("session/new") {
                    let never: Result<()> = std::future::pending().await;
                    return never;
                }
                new_fixture.handle_new_session(request, responder)
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: LoadSessionRequest, responder, _cx| {
                load_fixture.handle_load_session(request, responder)
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: SetSessionConfigOptionRequest, responder, _cx| {
                if config_fixture.hangs_on("session/set_config_option") {
                    let never: Result<()> = std::future::pending().await;
                    return never;
                }
                config_fixture.handle_set_config_option(request, responder)
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: SetSessionModeRequest, responder, _cx| {
                mode_fixture.handle_set_mode(request, responder)
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: PromptRequest, responder, cx| {
                prompt_fixture.handle_prompt(request, responder, cx)
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_notification(
            async move |_notification: CancelNotification, _cx| Ok(()),
            agent_client_protocol::on_receive_notification!(),
        )
        .connect_to(Stdio::new())
        .await
}
