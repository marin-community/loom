//! Registry and runtime configuration for Loom's MCP tool domains.
//!
//! Profiles select reviewed capability sets such as `loom/github/comment@v1`.
//! Loom expands those names into exact Claude permission rules when it stamps a
//! session, then exposes the selected domains through one built-in MCP server.
//! Repositories can choose sets, but cannot inject executable adapter
//! configuration.

use anyhow::{bail, Context, Result};
use base64::Engine as _;
use serde::Serialize;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use sqlx::FromRow;
use std::{collections::HashSet, future::Future, pin::Pin};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use weaver_api::{
    CustomMcpSnapshot, CustomMcpView, McpCapabilitySetView, McpDomainView, McpRegistryView,
    McpServerView, RemoteMcpAuth, RemoteMcpSnapshot, RemoteMcpView,
};

// All six tools gate through one registered operation via a runtime
// session-policy check, not a compile-time grant, so this domain keeps its
// own schemas and call handler instead of `dispatch::bind`. See the module
// doc on `github` for the full reasoning.
pub mod github;

pub mod connector;

pub(crate) mod channel;
pub(crate) mod context;
pub(crate) mod issue;
pub(crate) mod messaging;
pub(crate) mod permission;
pub(crate) mod watch;

// These stay hand-written rather than bound via `dispatch::bind` — see each
// module's own doc comment for exactly which tool and why (a response
// enrichment the plain operation does not carry, or an operation that has no
// direct generic rendering path).
pub(crate) mod artifact;
pub(crate) mod session;

pub(crate) mod dispatch;

pub(crate) type ToolFuture = Pin<Box<dyn Future<Output = Result<Value>> + Send>>;

pub(crate) struct Adapter {
    name: &'static str,
    description: &'static str,
    capability_sets: fn() -> &'static [CapabilitySet],
    /// The tools this adapter exports and the operation each one is.
    exports: fn() -> &'static [dispatch::Export],
    expand_tool_set: fn(&str) -> Option<Vec<String>>,
    tools: fn() -> Value,
    call: fn(&str, Value) -> ToolFuture,
}

/// A stable, provider-neutral set of MCP operations.  A set's digest is part
/// of the operator-visible contract: adding a tool requires a new versioned
/// identity rather than silently widening an unchanged profile selection.
pub(crate) struct CapabilitySet {
    pub name: &'static str,
    pub group: &'static str,
    pub version: &'static str,
    pub description: &'static str,
    pub tools: &'static [&'static str],
}

fn builtin_tool_name(adapter: &str, tool: &str) -> String {
    format!("{adapter}_{tool}")
}

pub(crate) fn builtin_permission_rule(adapter: &str, tool: &str) -> String {
    format!(
        "mcp__{BUILTIN_SERVER_NAME}__{}",
        builtin_tool_name(adapter, tool)
    )
}

fn rule_allows_builtin_tool(rule: &str, adapter: &Adapter, tool: &str) -> bool {
    rule == builtin_permission_rule(adapter.name, tool)
}

pub(crate) fn string_argument<'a>(arguments: &'a Value, key: &str) -> Result<Option<&'a str>> {
    match arguments.get(key) {
        Some(value) => Ok(Some(
            value
                .as_str()
                .filter(|value| !value.trim().is_empty())
                .with_context(|| format!("{key} must be a non-empty string"))?,
        )),
        None => Ok(None),
    }
}

const ADAPTERS: &[&Adapter] = &[
    &github::ADAPTER,
    &context::ADAPTER,
    &channel::ADAPTER,
    &artifact::ADAPTER,
    &issue::ADAPTER,
    &session::ADAPTER,
    &messaging::ADAPTER,
    &permission::ADAPTER,
    &watch::ADAPTER,
];

fn adapters() -> impl Iterator<Item = &'static Adapter> {
    ADAPTERS.iter().copied()
}

fn validate_adapters() {
    let mut names = std::collections::BTreeSet::new();
    for adapter in adapters() {
        assert!(
            names.insert(adapter.name),
            "duplicate MCP adapter {}",
            adapter.name
        );
    }
}
pub(crate) const ALLOWED_TOOLS_ENV: &str = "LOOM_MCP_ALLOWED_TOOLS";
const BUILTIN_SERVER_NAME: &str = "loom";
// Compute Engine's HTTP metadata endpoint is host-local and available on every
// VM type; its HTTPS alternative is limited to Shielded VMs.
const GCP_IDENTITY_ENDPOINT: &str =
    "http://metadata.google.internal/computeMetadata/v1/instance/service-accounts/default/identity";
const BUILTIN_RUNTIME_ENV: [&str; 4] = [
    "WEAVER_API",
    "WEAVER_BRANCH",
    "LOOM_TOKEN",
    "LOOM_SESSION_ID",
];

#[derive(Debug, FromRow)]
struct CustomMcpRow {
    identity: String,
    group_name: String,
    label: String,
    description: String,
    enabled: bool,
    current_revision: i64,
    source: String,
    test_source: String,
    digest: String,
    tools_json: String,
    validation_state: String,
    validation_message: String,
    created_at: String,
    updated_at: String,
}

#[derive(Debug, FromRow)]
struct RemoteMcpRow {
    identity: String,
    group_name: String,
    label: String,
    description: String,
    enabled: bool,
    current_revision: i64,
    url: String,
    auth_json: String,
    digest: String,
    created_at: String,
    updated_at: String,
}

fn remote_mcp_query() -> &'static str {
    "SELECT s.identity, s.group_name, s.label, s.description, s.enabled,
            s.current_revision, r.url, r.auth_json, r.digest,
            s.created_at, s.updated_at
     FROM remote_mcp_servers s
     JOIN remote_mcp_revisions r
       ON r.identity = s.identity AND r.revision = s.current_revision"
}

fn remote_mcp_view(row: RemoteMcpRow) -> Result<RemoteMcpView> {
    Ok(RemoteMcpView {
        server_name: remote_server_name(&row.identity),
        identity: row.identity,
        group: row.group_name,
        label: row.label,
        description: row.description,
        enabled: row.enabled,
        revision: row.current_revision,
        digest: row.digest,
        url: row.url,
        auth: serde_json::from_str(&row.auth_json).context("invalid remote MCP auth")?,
        created_at: row.created_at,
        updated_at: row.updated_at,
    })
}

pub async fn list_remote(db: &crate::Db) -> Result<Vec<RemoteMcpView>> {
    let rows =
        sqlx::query_as::<_, RemoteMcpRow>(&format!("{} ORDER BY s.identity", remote_mcp_query()))
            .fetch_all(db)
            .await?;
    rows.into_iter().map(remote_mcp_view).collect()
}

pub async fn get_remote(db: &crate::Db, identity: &str) -> Result<Option<RemoteMcpView>> {
    let row =
        sqlx::query_as::<_, RemoteMcpRow>(&format!("{} WHERE s.identity = ?", remote_mcp_query()))
            .bind(identity)
            .fetch_optional(db)
            .await?;
    row.map(remote_mcp_view).transpose()
}

pub fn ready_remote_snapshots(items: &[RemoteMcpView]) -> Vec<RemoteMcpSnapshot> {
    items
        .iter()
        .filter(|item| item.enabled)
        .map(|item| RemoteMcpSnapshot {
            identity: item.identity.clone(),
            group: item.group.clone(),
            revision: item.revision,
            digest: item.digest.clone(),
            server_name: item.server_name.clone(),
            url: item.url.clone(),
            auth: item.auth.clone(),
        })
        .collect()
}

pub fn remote_server_name(identity: &str) -> String {
    let digest = Sha256::digest(identity.as_bytes());
    format!("loom_remote_{}", &hex::encode(digest)[..12])
}

fn custom_mcp_query() -> &'static str {
    "SELECT s.identity, s.group_name, s.label, s.description, s.enabled,
            s.current_revision, r.source, r.test_source, r.digest, r.tools_json,
            r.validation_state, r.validation_message, s.created_at, s.updated_at
     FROM custom_mcp_servers s
     JOIN custom_mcp_revisions r
       ON r.identity = s.identity AND r.revision = s.current_revision"
}

fn custom_mcp_view(row: CustomMcpRow) -> Result<CustomMcpView> {
    Ok(CustomMcpView {
        identity: row.identity,
        group: row.group_name,
        label: row.label,
        description: row.description,
        enabled: row.enabled,
        revision: row.current_revision,
        digest: row.digest,
        source: row.source,
        test_source: row.test_source,
        tools: serde_json::from_str(&row.tools_json).context("invalid custom MCP tools")?,
        validation_state: row.validation_state,
        validation_message: row.validation_message,
        created_at: row.created_at,
        updated_at: row.updated_at,
    })
}

pub async fn list_custom(db: &crate::Db) -> Result<Vec<CustomMcpView>> {
    let rows =
        sqlx::query_as::<_, CustomMcpRow>(&format!("{} ORDER BY s.identity", custom_mcp_query()))
            .fetch_all(db)
            .await?;
    rows.into_iter().map(custom_mcp_view).collect()
}

pub async fn get_custom(db: &crate::Db, identity: &str) -> Result<Option<CustomMcpView>> {
    let row =
        sqlx::query_as::<_, CustomMcpRow>(&format!("{} WHERE s.identity = ?", custom_mcp_query()))
            .bind(identity)
            .fetch_optional(db)
            .await?;
    row.map(custom_mcp_view).transpose()
}

pub fn ready_custom_snapshots(items: &[CustomMcpView]) -> Vec<CustomMcpSnapshot> {
    items
        .iter()
        .filter(|item| item.enabled && item.validation_state == "ready")
        .map(|item| CustomMcpSnapshot {
            server_name: custom_server_name(&item.identity),
            identity: item.identity.clone(),
            group: item.group.clone(),
            revision: item.revision,
            digest: item.digest.clone(),
            tools: item.tools.clone(),
            source: item.source.clone(),
        })
        .collect()
}

pub fn custom_server_name(identity: &str) -> String {
    let digest = Sha256::digest(identity.as_bytes());
    format!("loom_custom_{}", &hex::encode(digest)[..12])
}

pub fn custom_permission_rule(server_name: &str, tool: &str) -> String {
    format!("mcp__{server_name}__{tool}")
}

pub fn is_tool_set(name: &str) -> bool {
    adapters().any(|adapter| (adapter.expand_tool_set)(name).is_some())
}

pub fn is_builtin_group(group: &str) -> bool {
    adapters().any(|adapter| {
        (adapter.capability_sets)()
            .iter()
            .any(|set| set.group == group)
    })
}

pub fn registry() -> McpRegistryView {
    validate_adapters();
    let mut domain_views = Vec::new();
    let mut capability_sets = Vec::new();
    for adapter in adapters() {
        let advertised = (adapter.tools)();
        let advertised_names = advertised
            .as_array()
            .expect("builtin MCP tools must be an array")
            .iter()
            .map(|tool| {
                tool["name"]
                    .as_str()
                    .expect("builtin MCP tool must have a name")
            })
            .collect::<Vec<_>>();
        for set in (adapter.capability_sets)() {
            assert!(
                set.tools.iter().all(|tool| advertised_names.contains(tool)),
                "builtin MCP capability set {} advertises an unknown tool",
                set.name
            );
        }
        domain_views.push(McpDomainView {
            name: adapter.name.to_string(),
            description: adapter.description.to_string(),
            server_name: BUILTIN_SERVER_NAME.to_string(),
        });
        for set in (adapter.capability_sets)() {
            let tools = set.tools.iter().map(|tool| tool.to_string()).collect();
            capability_sets.push(McpCapabilitySetView {
                name: set.name.to_string(),
                group: set.group.to_string(),
                version: set.version.to_string(),
                digest: capability_set_digest(adapter, set, &advertised),
                description: set.description.to_string(),
                domain: adapter.name.to_string(),
                tools,
            });
        }
    }
    McpRegistryView {
        domains: domain_views,
        capability_sets,
        custom_servers: Vec::new(),
        remote_servers: Vec::new(),
    }
}

/// The registry grants a capability set confers.
///
/// A set is a name for some of a domain's exports, so the grants it carries are
/// the grants those operations declare.
fn capability_set_grants(name: &str) -> Vec<&'static str> {
    let mut grants = Vec::new();
    for adapter in adapters() {
        let Some(set) = (adapter.capability_sets)()
            .iter()
            .find(|set| set.name == name)
        else {
            continue;
        };
        let exports = (adapter.exports)();
        for tool in set.tools {
            let Some(export) = exports.iter().find(|export| export.tool == *tool) else {
                // A hand-written tool that is not a registered operation — the
                // restricted GitHub tools, whose boundary is the session's own
                // allow-list rather than a grant.
                continue;
            };
            for grant in export.operation.grants {
                if !grants.contains(grant) {
                    grants.push(grant);
                }
            }
        }
        break;
    }
    grants
}

/// Every registry grant a session holding `sets` may exercise.
///
/// An unrestricted session reaches everything an agent may call; a restricted
/// one reaches the base three plus whatever its selected sets confer.
pub fn session_capabilities<'a>(
    restricted: bool,
    sets: impl IntoIterator<Item = &'a str>,
) -> Vec<String> {
    if !restricted {
        return weaver_api::all_session_capabilities();
    }
    let mut capabilities = std::collections::BTreeSet::from([
        "loom/sessions/read@v1".to_string(),
        "loom/permissions/read@v1".to_string(),
        "loom/permissions/request@v1".to_string(),
    ]);
    for set in sets {
        let grants = capability_set_grants(set);
        if grants.is_empty() && set.starts_with("loom/") {
            // A policy naming a grant directly rather than a set that confers it.
            capabilities.insert(set.to_string());
            continue;
        }
        capabilities.extend(grants.into_iter().map(str::to_string));
    }
    capabilities.into_iter().collect()
}

fn selected_for_groups(set: &McpCapabilitySetView, groups: &[String]) -> bool {
    groups.iter().any(|group| group == &set.group)
}

pub async fn resolve_access(
    db: &crate::Db,
    access: &weaver_api::McpAccess,
) -> Result<weaver_api::McpPolicySnapshot> {
    let registry = registry();
    let custom = list_custom(db).await?;
    let remote = list_remote(db).await?;
    let ready_custom = ready_custom_snapshots(&custom);
    let ready_remote = ready_remote_snapshots(&remote);
    let capability_sets = match access.mode.as_str() {
        "none" => Vec::new(),
        "all" => registry.capability_sets.into_iter().collect(),
        "groups" => {
            for group in &access.groups {
                if !registry
                    .capability_sets
                    .iter()
                    .any(|set| &set.group == group)
                    && !custom.iter().any(|server| &server.group == group)
                    && !remote.iter().any(|server| &server.group == group)
                {
                    bail!("unknown MCP group '{group}'");
                }
            }
            registry
                .capability_sets
                .into_iter()
                .filter(|set| selected_for_groups(set, &access.groups))
                .collect()
        }
        other => bail!("MCP access mode must be 'none', 'all', or 'groups', got '{other}'"),
    };
    let custom_servers = match access.mode.as_str() {
        "none" => Vec::new(),
        "all" => ready_custom,
        "groups" => ready_custom
            .into_iter()
            .filter(|server| access.groups.contains(&server.group))
            .collect(),
        _ => unreachable!(),
    };
    let remote_servers = match access.mode.as_str() {
        "none" => Vec::new(),
        "all" => ready_remote,
        "groups" => ready_remote
            .into_iter()
            .filter(|server| access.groups.contains(&server.group))
            .collect(),
        _ => unreachable!(),
    };
    Ok(weaver_api::McpPolicySnapshot {
        selection: access.clone(),
        capability_sets,
        custom_servers,
        remote_servers,
    })
}

pub fn rules_for_snapshot(snapshot: &weaver_api::McpPolicySnapshot) -> Result<Vec<String>> {
    let names = snapshot
        .capability_sets
        .iter()
        .filter(|set| is_tool_set(&set.name))
        .map(|set| set.name.clone())
        .collect::<Vec<_>>();
    let mut rules = expand_tool_sets(&names)?;
    for server in &snapshot.custom_servers {
        for tool in &server.tools {
            push_unique(
                &mut rules,
                custom_permission_rule(&server.server_name, tool),
            );
        }
    }
    for server in &snapshot.remote_servers {
        push_unique(&mut rules, custom_permission_rule(&server.server_name, "*"));
    }
    Ok(rules)
}

/// Resolve the exact profile and MCP snapshot rules stamped onto a session.
pub fn effective_allowed_tool_rules_for(
    profile: &crate::profile_data::Profile,
    snapshot: &weaver_api::McpPolicySnapshot,
) -> Result<Vec<String>> {
    let mut rules = expand_tool_sets(&profile.allowed_tool_rules()?)?;
    for rule in rules_for_snapshot(snapshot)? {
        push_unique(&mut rules, rule);
    }
    Ok(rules)
}

fn capability_set_digest(adapter: &Adapter, set: &CapabilitySet, advertised: &Value) -> String {
    let mut hasher = Sha256::new();
    hasher.update(adapter.name);
    hasher.update([0]);
    hasher.update(BUILTIN_SERVER_NAME);
    hasher.update([0]);
    hasher.update(adapter.description);
    hasher.update([0]);
    hasher.update(set.name);
    hasher.update([0]);
    hasher.update(set.group);
    hasher.update([0]);
    hasher.update(set.version);
    hasher.update([0]);
    hasher.update(set.description);
    for tool in set.tools {
        hasher.update([0]);
        hasher.update(builtin_tool_name(adapter.name, tool));
        if let Some(definition) = advertised
            .as_array()
            .and_then(|tools| tools.iter().find(|value| value["name"] == **tool))
        {
            hasher.update([0]);
            hasher.update(
                serde_json::to_vec(definition)
                    .expect("builtin MCP tool definitions must serialize"),
            );
        }
    }
    format!("sha256:{}", hex::encode(hasher.finalize()))
}

/// Expand profile-facing capability sets into the exact rules persisted on a
/// session. Ordinary Claude rules are retained and duplicates are removed
/// without changing their order.
pub fn expand_tool_sets(rules: &[String]) -> Result<Vec<String>> {
    let mut expanded = Vec::new();
    for rule in rules {
        let tool_rules = adapters().find_map(|adapter| (adapter.expand_tool_set)(rule));
        if let Some(tool_rules) = tool_rules {
            for tool_rule in tool_rules {
                push_unique(&mut expanded, tool_rule);
            }
        } else if rule.starts_with("mcp/") || rule.starts_with("loom/") {
            continue;
        } else {
            push_unique(&mut expanded, rule.clone());
        }
    }
    Ok(expanded)
}

/// Build the one builtin MCP server definition when the session may use any
/// builtin tool. Domain modules remain the registry and dispatch boundary;
/// they share one stdio transport so an agent session pays one startup
/// handshake rather than one per domain.
pub(crate) fn server_configs(allowed_rules: &[String]) -> Map<String, Value> {
    let mut servers = Map::new();
    let mut allowed_tools = Vec::new();
    for adapter in adapters() {
        let surface = (adapter.tools)();
        for tool in surface
            .as_array()
            .expect("builtin MCP tools must be an array")
            .iter()
            .filter_map(|tool| tool["name"].as_str())
        {
            if allowed_rules
                .iter()
                .any(|rule| rule_allows_builtin_tool(rule, adapter, tool))
            {
                allowed_tools.push(builtin_tool_name(adapter.name, tool));
            }
        }
    }
    if !allowed_tools.is_empty() {
        servers.insert(
            BUILTIN_SERVER_NAME.to_string(),
            json!({
                "type": "stdio",
                "command": "loom",
                "args": ["mcp", "serve"],
                "env": {
                    "LOOM_MCP_ALLOWED_TOOLS": serde_json::to_string(&allowed_tools)
                        .expect("builtin MCP allowed tool names must serialize")
                }
            }),
        );
    }
    servers
}

fn runtime_allowed_tools() -> Option<HashSet<String>> {
    let value = std::env::var(ALLOWED_TOOLS_ENV).ok()?;
    Some(
        serde_json::from_str::<Vec<String>>(&value)
            .unwrap_or_default()
            .into_iter()
            .collect(),
    )
}

pub fn runtime_tool_allowed(name: &str) -> bool {
    runtime_allowed_tools().is_none_or(|allowed| allowed.contains(name))
}

pub fn runtime_adapter_tool_allowed(adapter: &str, tool: &str) -> bool {
    runtime_allowed_tools()
        .is_none_or(|allowed| allowed.contains(&builtin_tool_name(adapter, tool)))
}

pub fn runtime_tools(tools: Value) -> Value {
    let Some(allowed) = runtime_allowed_tools() else {
        return tools;
    };
    Value::Array(
        tools
            .as_array()
            .into_iter()
            .flatten()
            .filter(|tool| {
                tool["name"]
                    .as_str()
                    .is_some_and(|name| allowed.contains(name))
            })
            .cloned()
            .collect(),
    )
}

fn builtin_tools() -> Value {
    let mut tools = Vec::new();
    for adapter in adapters() {
        for mut tool in (adapter.tools)()
            .as_array()
            .expect("builtin MCP tools must be an array")
            .iter()
            .cloned()
        {
            let local_name = tool["name"]
                .as_str()
                .expect("builtin MCP tool must have a name");
            tool["name"] = Value::String(builtin_tool_name(adapter.name, local_name));
            tools.push(tool);
        }
    }
    Value::Array(tools)
}

/// Whether `name` is the builtin Loom MCP server, as adapter wire shapes
/// record it (agy's `call_mcp_tool` raw input names the server this way).
pub(crate) fn is_builtin_server_name(name: &str) -> bool {
    name == BUILTIN_SERVER_NAME
}

/// Every tool id the builtin Loom MCP server can expose, across adapters.
/// Some client permission shapes name a bare tool id without the server
/// (agy 1.5.27 titles gated calls `MCP Tool <id>`), so catalog membership is
/// the Loom discriminator for those.
pub(crate) fn builtin_tool_ids() -> Vec<String> {
    builtin_tools()
        .as_array()
        .expect("builtin MCP tools must be an array")
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .map(str::to_string)
        .collect()
}

fn call_builtin_boxed(name: &str, arguments: Value) -> ToolFuture {
    let name = name.to_string();
    Box::pin(async move { call_builtin_tool(&name, arguments).await })
}

async fn call_builtin_tool(name: &str, arguments: Value) -> Result<Value> {
    if !runtime_tool_allowed(name) {
        bail!("builtin Loom tool '{name}' is not allowed by this session");
    }
    for adapter in adapters() {
        let Some(local_name) = name
            .strip_prefix(adapter.name)
            .and_then(|suffix| suffix.strip_prefix('_'))
        else {
            continue;
        };
        let known = (adapter.tools)()
            .as_array()
            .expect("builtin MCP tools must be an array")
            .iter()
            .any(|tool| tool["name"].as_str() == Some(local_name));
        if known {
            return (adapter.call)(local_name, arguments).await;
        }
    }
    bail!("unknown builtin Loom tool '{name}'")
}

/// Build the scoped REST client shared by Loom's resource domains.
pub(crate) fn runtime_client(adapter: &str) -> Result<weaver_api::Client> {
    let token = weaver_api::endpoint::token_from_env()
        .with_context(|| format!("{adapter} MCP is missing its session-scoped LOOM_TOKEN"))?;
    Ok(weaver_api::Client::new(weaver_api::endpoint::base_url()).with_token(Some(token)))
}

/// MCP results expose the typed value directly while retaining a compact text
/// summary for clients that do not consume `structuredContent` yet.
pub(crate) fn structured_result<T: Serialize>(summary: &str, value: &T) -> Result<Value> {
    let value = serde_json::to_value(value)?;
    let structured = if value.is_object() {
        value
    } else {
        json!({ "items": value })
    };
    Ok(json!({
        "content": [{ "type": "text", "text": summary }],
        "structuredContent": structured,
        "isError": false
    }))
}

/// MCP protocol revisions this server speaks, newest first.
pub const PROTOCOL_VERSIONS: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];

/// The revision to answer `initialize` with: the client's when this server
/// speaks it, otherwise the newest this server speaks, leaving the client to
/// decide whether to continue.
pub fn negotiate_protocol_version(requested: Option<&str>) -> &'static str {
    PROTOCOL_VERSIONS
        .iter()
        .copied()
        .find(|version| Some(*version) == requested)
        .unwrap_or(PROTOCOL_VERSIONS[0])
}

/// What a server says about itself in its `initialize` result.
pub struct ServerInfo<'a> {
    pub name: &'a str,
    /// Guidance for the model on how the tools fit together.
    pub instructions: Option<&'a str>,
}

/// Answer one JSON-RPC message for a tools-only server. Returns `None` for a
/// notification, which gets no reply.
///
/// Shared by the in-session stdio server and Loom's HTTP endpoint, so both
/// frame requests, results, and tool errors the same way. A failed tool call
/// is an `isError` result the model can read, not a protocol error.
pub async fn handle_message<F, Fut>(
    request: &Value,
    server: &ServerInfo<'_>,
    tools: impl FnOnce() -> Value,
    call_tool: F,
) -> Option<Value>
where
    F: FnOnce(String, Value) -> Fut,
    Fut: Future<Output = Result<Value>>,
{
    let id = request.get("id").cloned()?;
    let method = request.get("method").and_then(Value::as_str).unwrap_or("");
    let response = match method {
        "initialize" => {
            let requested = request
                .pointer("/params/protocolVersion")
                .and_then(Value::as_str);
            let mut result = json!({
                "protocolVersion": negotiate_protocol_version(requested),
                "capabilities": { "tools": {} },
                "serverInfo": { "name": server.name, "version": env!("CARGO_PKG_VERSION") }
            });
            if let Some(instructions) = server.instructions {
                result["instructions"] = json!(instructions);
            }
            json!({ "jsonrpc": "2.0", "id": id, "result": result })
        }
        "ping" => json!({ "jsonrpc": "2.0", "id": id, "result": {} }),
        "tools/list" => json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": { "tools": tools() }
        }),
        "tools/call" => {
            let name = request.pointer("/params/name").and_then(Value::as_str);
            let arguments = request
                .pointer("/params/arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            match name {
                Some(name) => match call_tool(name.to_string(), arguments).await {
                    Ok(value) => json!({ "jsonrpc": "2.0", "id": id, "result": value }),
                    Err(error) => json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "content": [{ "type": "text", "text": format!("{error:#}") }],
                            "isError": true
                        }
                    }),
                },
                None => json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": { "code": -32602, "message": "tools/call requires params.name" }
                }),
            }
        }
        _ => json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": -32601, "message": format!("method not found: {method}") }
        }),
    };
    Some(response)
}

/// Shared JSON-RPC stdio loop for the aggregate server. Domain modules own
/// only their schemas and REST calls; framing stays consistent.
pub(crate) async fn serve_stdio(
    server_name: &'static str,
    tools: fn() -> Value,
    call_tool: fn(&str, Value) -> ToolFuture,
) -> Result<()> {
    let server = ServerInfo {
        name: server_name,
        instructions: None,
    };
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    let mut stdout = tokio::io::stdout();
    while let Some(line) = lines.next_line().await? {
        if line.trim().is_empty() {
            continue;
        }
        let request: Value = serde_json::from_str(&line)
            .map_err(|error| anyhow::anyhow!("invalid MCP request: {error}"))?;
        let Some(response) = handle_message(
            &request,
            &server,
            || runtime_tools(tools()),
            |name, arguments| call_tool(&name, arguments),
        )
        .await
        else {
            continue;
        };
        stdout
            .write_all(serde_json::to_string(&response)?.as_bytes())
            .await?;
        stdout.write_all(b"\n").await?;
        stdout.flush().await?;
    }
    Ok(())
}

pub fn server_configs_for_snapshot(
    allowed_rules: &[String],
    snapshot: Option<&weaver_api::McpPolicySnapshot>,
) -> Map<String, Value> {
    let mut servers = server_configs(allowed_rules);
    if let Some(snapshot) = snapshot {
        for custom in &snapshot.custom_servers {
            let prefix = format!("mcp__{}__", custom.server_name);
            if allowed_rules.iter().any(|rule| rule.starts_with(&prefix)) {
                servers.insert(
                    custom.server_name.clone(),
                    serde_json::json!({
                        "type": "stdio",
                        "command": "loom",
                        "args": ["mcp", "serve-custom", custom.identity],
                        "env": {
                            "LOOM_CUSTOM_MCP_SOURCE_B64":
                                base64::engine::general_purpose::STANDARD.encode(&custom.source),
                            "LOOM_MCP_ALLOWED_TOOLS":
                                serde_json::to_string(&custom.tools)
                                    .expect("custom MCP allowed tool names must serialize")
                        }
                    }),
                );
            }
        }
        for remote in &snapshot.remote_servers {
            let prefix = format!("mcp__{}__", remote.server_name);
            if allowed_rules.iter().any(|rule| rule.starts_with(&prefix)) {
                servers.insert(
                    remote.server_name.clone(),
                    serde_json::json!({
                        "type": "http",
                        "url": remote.url,
                        "auth": remote.auth,
                    }),
                );
            }
        }
    }
    servers
}

async fn iap_token(audience: &str) -> Result<String> {
    iap_token_from(GCP_IDENTITY_ENDPOINT, audience).await
}

async fn iap_token_from(endpoint: &str, audience: &str) -> Result<String> {
    let response = reqwest::Client::new()
        .get(endpoint)
        .query(&[("audience", audience), ("format", "full")])
        .header("Metadata-Flavor", "Google")
        .send()
        .await
        .context("requesting an IAP token for remote MCP")?
        .error_for_status()
        .context("the IAP token request was rejected")?;
    let token = response.text().await.context("reading the IAP token")?;
    if token.trim().is_empty() {
        bail!("the IAP token endpoint returned an empty token");
    }
    Ok(token)
}

const CF_ACCESS_CLIENT_ID_HEADER: &str = "CF-Access-Client-Id";
const CF_ACCESS_CLIENT_SECRET_HEADER: &str = "CF-Access-Client-Secret";
const RESERVED_REMOTE_MCP_ENV_NAMES: &[&str] =
    &["RUST_BACKTRACE", "DOCKER_HOST", "RIGGING_SECRETS_DIR"];

/// Validate an environment variable name referenced by remote MCP Cloudflare Access
/// service-token auth. Rejects non-identifiers, overlong names, and Loom-reserved or
/// boot-only control-plane variables.
pub fn validate_cf_access_env_name(name: &str, field: &str) -> Result<()> {
    if name.len() > 128 {
        bail!("remote MCP auth {field} must be at most 128 bytes");
    }
    loom_store::agent_env::validate_name(name)
        .map_err(|reason| anyhow::anyhow!("remote MCP auth {field}: {reason}"))?;
    if RESERVED_REMOTE_MCP_ENV_NAMES.contains(&name) {
        bail!("remote MCP auth {field} '{name}' is reserved by Loom");
    }
    Ok(())
}

fn environment_header(
    runtime_env: &[(String, String)],
    header: &str,
    environment: &str,
    prefix: &str,
) -> Result<Value> {
    let value = runtime_env
        .iter()
        .rev()
        .find(|(name, _)| name == environment)
        .map(|(_, value)| value)
        .with_context(|| {
            format!("remote MCP header '{header}' requires environment variable {environment}")
        })?;
    Ok(serde_json::json!({ "name": header, "value": format!("{prefix}{value}") }))
}

fn resolve_cf_access_env<F>(
    runtime_env: &[(String, String)],
    header: &str,
    env_name: &str,
    field: &str,
    process_env: &F,
) -> Result<String>
where
    F: Fn(&str) -> Option<String>,
{
    validate_cf_access_env_name(env_name, field)?;
    let value = match runtime_env
        .iter()
        .rev()
        .find(|(name, _)| name == env_name)
        .map(|(_, value)| value.clone())
    {
        Some(value) => value,
        None => process_env(env_name).with_context(|| {
            format!("remote MCP header '{header}' requires environment variable {env_name}")
        })?,
    };
    if value.trim().is_empty() {
        bail!("remote MCP header '{header}' requires a non-empty environment variable {env_name}");
    }
    if value.contains(['\r', '\n', '\0']) {
        bail!(
            "remote MCP header '{header}' from environment variable {env_name} contains invalid control characters"
        );
    }
    Ok(value)
}

fn cf_access_service_token_headers<F>(
    runtime_env: &[(String, String)],
    client_id_env: &str,
    client_secret_env: &str,
    process_env: F,
) -> Result<Vec<Value>>
where
    F: Fn(&str) -> Option<String>,
{
    validate_cf_access_env_name(client_id_env, "client_id_env")?;
    validate_cf_access_env_name(client_secret_env, "client_secret_env")?;
    if client_id_env == client_secret_env {
        bail!(
            "remote MCP Cloudflare Access client_id_env and client_secret_env must name distinct environment variables"
        );
    }
    let client_id = resolve_cf_access_env(
        runtime_env,
        CF_ACCESS_CLIENT_ID_HEADER,
        client_id_env,
        "client_id_env",
        &process_env,
    )?;
    let client_secret = resolve_cf_access_env(
        runtime_env,
        CF_ACCESS_CLIENT_SECRET_HEADER,
        client_secret_env,
        "client_secret_env",
        &process_env,
    )?;
    Ok(vec![
        serde_json::json!({
            "name": CF_ACCESS_CLIENT_ID_HEADER,
            "value": client_id,
        }),
        serde_json::json!({
            "name": CF_ACCESS_CLIENT_SECRET_HEADER,
            "value": client_secret,
        }),
    ])
}

fn loom_command() -> String {
    std::env::current_exe()
        .ok()
        .and_then(|path| path.to_str().map(str::to_string))
        .unwrap_or_else(|| "loom".to_string())
}

/// Describe resolved MCP transports without materializing credential values.
pub fn server_views(
    allowed_rules: &[String],
    snapshot: Option<&weaver_api::McpPolicySnapshot>,
) -> Result<Vec<McpServerView>> {
    let loom_command = loom_command();
    server_configs_for_snapshot(allowed_rules, snapshot)
        .into_iter()
        .map(|(name, config)| -> Result<McpServerView> {
            let command = match config["command"].as_str().unwrap_or_default() {
                "loom" => loom_command.clone(),
                command => command.to_string(),
            };
            let headers = if config["type"] == "http" {
                match serde_json::from_value::<RemoteMcpAuth>(config["auth"].clone())
                    .context("invalid stamped remote MCP auth")?
                {
                    RemoteMcpAuth::None => Vec::new(),
                    RemoteMcpAuth::Environment { header, .. } => vec![header],
                    RemoteMcpAuth::Iap { .. } => {
                        vec!["Authorization".to_string()]
                    }
                    RemoteMcpAuth::CfAccessServiceToken { .. } => vec![
                        CF_ACCESS_CLIENT_ID_HEADER.to_string(),
                        CF_ACCESS_CLIENT_SECRET_HEADER.to_string(),
                    ],
                }
            } else {
                Vec::new()
            };
            Ok(McpServerView {
                name,
                transport: config["type"].as_str().unwrap_or("stdio").to_string(),
                command,
                args: config["args"]
                    .as_array()
                    .map(|args| {
                        args.iter()
                            .filter_map(|arg| arg.as_str().map(str::to_string))
                            .collect()
                    })
                    .unwrap_or_default(),
                url: config["url"].as_str().unwrap_or_default().to_string(),
                headers,
            })
        })
        .collect()
}

/// Convert Loom's trusted server map to ACP v1's provider-neutral descriptors.
pub async fn acp_server_configs(
    allowed_rules: &[String],
    snapshot: Option<&weaver_api::McpPolicySnapshot>,
    runtime_env: &[(String, String)],
) -> Result<Vec<Value>> {
    let loom_command = loom_command();
    let mut servers = Vec::new();
    for (name, config) in server_configs_for_snapshot(allowed_rules, snapshot) {
        if config["type"] == "http" {
            let auth: RemoteMcpAuth = serde_json::from_value(config["auth"].clone())
                .context("invalid stamped remote MCP auth")?;
            let headers = match auth {
                RemoteMcpAuth::None => Vec::new(),
                RemoteMcpAuth::Environment {
                    header,
                    environment,
                    prefix,
                } => vec![environment_header(
                    runtime_env,
                    &header,
                    &environment,
                    &prefix,
                )?],
                RemoteMcpAuth::Iap { audience } => vec![serde_json::json!({
                    "name": "Authorization",
                    "value": format!("Bearer {}", iap_token(&audience).await?),
                })],
                RemoteMcpAuth::CfAccessServiceToken {
                    client_id_env,
                    client_secret_env,
                } => cf_access_service_token_headers(
                    runtime_env,
                    &client_id_env,
                    &client_secret_env,
                    |name| std::env::var(name).ok(),
                )?,
            };
            servers.push(serde_json::json!({
                "type": "http",
                "name": name,
                "url": config["url"],
                "headers": headers,
            }));
            continue;
        }
        let command = match config["command"].as_str().unwrap_or_default() {
            "loom" => loom_command.clone(),
            command => command.to_string(),
        };
        let mut env = config["env"]
            .as_object()
            .map(|env| {
                env.iter()
                    .filter_map(|(name, value)| {
                        value
                            .as_str()
                            .map(|value| serde_json::json!({ "name": name, "value": value }))
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        if name == BUILTIN_SERVER_NAME {
            for required in BUILTIN_RUNTIME_ENV {
                if let Some((_, value)) = runtime_env.iter().rev().find(|(key, _)| key == required)
                {
                    env.push(serde_json::json!({ "name": required, "value": value }));
                }
            }
        }
        servers.push(serde_json::json!({
            "name": name,
            "command": command,
            "args": config["args"].as_array().cloned().unwrap_or_default(),
            "env": env,
        }));
    }
    Ok(servers)
}

pub async fn serve() -> Result<()> {
    serve_stdio(BUILTIN_SERVER_NAME, builtin_tools, call_builtin_boxed).await
}

fn push_unique(values: &mut Vec<String>, value: String) {
    if !values.contains(&value) {
        values.push(value);
    }
}

#[cfg(test)]
mod tests {
    use super::{builtin_tool_ids, builtin_tools, expand_tool_sets, server_configs};

    #[test]
    fn builtin_tool_ids_are_adapter_qualified() {
        let ids = builtin_tool_ids();
        assert!(ids.contains(&"channel_list".to_string()));
        assert!(ids.contains(&"artifact_resolve".to_string()));
        assert!(!ids.iter().any(|id| id == "list"));
    }

    #[test]
    fn expands_sets_and_preserves_ordinary_rules() {
        let rules = vec![
            "Read(./**)".to_string(),
            "loom/github/comment@v1".to_string(),
            "Read(./**)".to_string(),
        ];
        let expanded = expand_tool_sets(&rules).unwrap();
        assert_eq!(expanded[0], "Read(./**)");
        assert_eq!(expanded.len(), 7);
        assert!(expanded.contains(&"mcp__loom__github_issue_edit".to_string()));
    }

    #[test]
    fn watch_state_and_slack_post_are_independent_capabilities() {
        let cases: &[(&[&str], &[&str], &[&str])] = &[
            (
                &["loom/watches/state@v1"],
                &["watch_state"],
                &["loom/watches/state@v1"],
            ),
            (
                &["loom/messaging/post@v1"],
                &["messaging_slack_post"],
                &["loom/branches/slack-post@v1"],
            ),
            (
                &["loom/watches/state@v1", "loom/messaging/post@v1"],
                &["watch_state", "messaging_slack_post"],
                &["loom/watches/state@v1", "loom/branches/slack-post@v1"],
            ),
        ];
        for (sets, tools, grants) in cases {
            let rules = expand_tool_sets(
                &sets
                    .iter()
                    .map(|set| (*set).to_string())
                    .collect::<Vec<_>>(),
            )
            .unwrap();
            let servers = server_configs(&rules);
            let mut exposed: Vec<String> = serde_json::from_str(
                servers["loom"]["env"]["LOOM_MCP_ALLOWED_TOOLS"]
                    .as_str()
                    .unwrap(),
            )
            .unwrap();
            exposed.sort();
            let mut expected_tools = tools.to_vec();
            expected_tools.sort();
            assert_eq!(exposed, expected_tools);

            let mut expected_grants = vec![
                "loom/sessions/read@v1",
                "loom/permissions/read@v1",
                "loom/permissions/request@v1",
            ];
            expected_grants.extend_from_slice(grants);
            expected_grants.sort();
            assert_eq!(
                super::session_capabilities(true, sets.iter().copied()),
                expected_grants
            );
        }
    }

    #[test]
    fn ignores_unknown_namespaced_sets() {
        let expanded = expand_tool_sets(&[
            "mcp/github/admin".to_string(),
            "loom/retired/read@v1".to_string(),
            "Read(./**)".to_string(),
        ])
        .unwrap();
        assert_eq!(expanded, ["Read(./**)".to_string()]);
    }

    #[test]
    fn ignores_removed_capabilities_in_stored_policy() {
        let mut removed = super::registry().capability_sets[0].clone();
        removed.name = "loom/retired/read@v1".to_string();
        let snapshot = weaver_api::McpPolicySnapshot {
            capability_sets: vec![removed],
            ..Default::default()
        };
        assert!(super::rules_for_snapshot(&snapshot).unwrap().is_empty());
    }

    #[test]
    fn selects_one_server_from_current_session_permissions() {
        assert!(server_configs(&["Read(./**)".to_string()]).is_empty());
        assert!(server_configs(&["mcp__loom_channel__list".to_string()]).is_empty());
        let servers = server_configs(&[
            "mcp__loom__channel_list".to_string(),
            "mcp__loom__github_issue_view".to_string(),
        ]);
        assert_eq!(servers.len(), 1);
        assert!(servers.contains_key("loom"));
        assert_eq!(
            servers["loom"]["env"]["LOOM_MCP_ALLOWED_TOOLS"],
            "[\"github_issue_view\",\"channel_list\"]"
        );
        assert_eq!(servers["loom"]["args"], serde_json::json!(["mcp", "serve"]));
    }

    #[tokio::test]
    async fn remote_servers_use_native_acp_http_descriptors() {
        let snapshot = weaver_api::McpPolicySnapshot {
            remote_servers: vec![weaver_api::RemoteMcpSnapshot {
                identity: "/marina/api".to_string(),
                group: "marina".to_string(),
                revision: 1,
                digest: "sha256:test".to_string(),
                server_name: "loom_remote_test".to_string(),
                url: "https://marina.example.com/api/marina/mcp/".to_string(),
                auth: weaver_api::RemoteMcpAuth::Environment {
                    header: "Authorization".to_string(),
                    environment: "MARINA_TOKEN".to_string(),
                    prefix: "Bearer ".to_string(),
                },
            }],
            ..Default::default()
        };
        let servers = super::acp_server_configs(
            &["mcp__loom_remote_test__*".to_string()],
            Some(&snapshot),
            &[("MARINA_TOKEN".to_string(), "secret".to_string())],
        )
        .await
        .unwrap();

        assert_eq!(
            servers,
            [serde_json::json!({
                "type": "http",
                "name": "loom_remote_test",
                "url": "https://marina.example.com/api/marina/mcp/",
                "headers": [{"name": "Authorization", "value": "Bearer secret"}],
            })]
        );

        let error = super::acp_server_configs(
            &["mcp__loom_remote_test__*".to_string()],
            Some(&snapshot),
            &[],
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("MARINA_TOKEN"));
    }

    #[tokio::test]
    async fn iap_auth_uses_the_metadata_endpoint() {
        use axum::extract::Query;
        use axum::http::HeaderMap;
        use axum::routing::get;
        use std::collections::HashMap;

        async fn identity(
            headers: HeaderMap,
            Query(query): Query<HashMap<String, String>>,
        ) -> &'static str {
            assert_eq!(headers["Metadata-Flavor"], "Google");
            assert_eq!(query["audience"], "iap-client-id");
            assert_eq!(query["format"], "full");
            "signed-token"
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(
                listener,
                axum::Router::new().route("/identity", get(identity)),
            )
            .await
            .unwrap();
        });

        let token = super::iap_token_from(&format!("http://{address}/identity"), "iap-client-id")
            .await
            .unwrap();
        assert_eq!(token, "signed-token");
    }

    #[tokio::test]
    async fn cf_access_service_token_injects_headers_and_redacts_views() {
        let snapshot = weaver_api::McpPolicySnapshot {
            remote_servers: vec![weaver_api::RemoteMcpSnapshot {
                identity: "/marina-read/api".to_string(),
                group: "marina-read".to_string(),
                revision: 1,
                digest: "sha256:test".to_string(),
                server_name: "loom_remote_marina_read".to_string(),
                url: "https://marina.oa.dev/api/marina/mcp/read/".to_string(),
                auth: weaver_api::RemoteMcpAuth::CfAccessServiceToken {
                    client_id_env: "TEST_MARINA_CF_CLIENT_ID_VIEW".to_string(),
                    client_secret_env: "TEST_MARINA_CF_CLIENT_SECRET_VIEW".to_string(),
                },
            }],
            ..Default::default()
        };
        let rules = ["mcp__loom_remote_marina_read__*".to_string()];

        // server_views exposes only header names, never reading env vars or secret values.
        let views = super::server_views(&rules, Some(&snapshot)).unwrap();
        assert_eq!(views.len(), 1);
        assert_eq!(views[0].transport, "http");
        assert_eq!(
            views[0].headers,
            vec![
                "CF-Access-Client-Id".to_string(),
                "CF-Access-Client-Secret".to_string(),
            ]
        );
        let auth_debug = format!("{:?}", snapshot.remote_servers[0].auth);
        assert!(auth_debug.contains("TEST_MARINA_CF_CLIENT_ID_VIEW"));
        assert!(auth_debug.contains("TEST_MARINA_CF_CLIENT_SECRET_VIEW"));

        // acp_server_configs resolves headers from runtime_env when present.
        let client_id = "id-value-12345.access";
        let client_secret = "super-secret-cf-token-xyz";
        let servers = super::acp_server_configs(
            &rules,
            Some(&snapshot),
            &[
                (
                    "TEST_MARINA_CF_CLIENT_ID_VIEW".to_string(),
                    client_id.to_string(),
                ),
                (
                    "TEST_MARINA_CF_CLIENT_SECRET_VIEW".to_string(),
                    client_secret.to_string(),
                ),
            ],
        )
        .await
        .unwrap();

        assert_eq!(
            servers,
            [serde_json::json!({
                "type": "http",
                "name": "loom_remote_marina_read",
                "url": "https://marina.oa.dev/api/marina/mcp/read/",
                "headers": [
                    {"name": "CF-Access-Client-Id", "value": client_id},
                    {"name": "CF-Access-Client-Secret", "value": client_secret},
                ],
            })]
        );
    }

    #[test]
    fn cf_access_service_token_falls_back_to_process_env_and_fails_closed() {
        let client_id = "proc-client-id.access";
        let client_secret = "proc-super-secret-value";

        // CoreWeave loom-cw injects MARINA_CF_ACCESS_* only onto the loom server
        // container (process env), never into profile/session runtime_env.
        let headers = super::cf_access_service_token_headers(
            &[],
            "MARINA_CF_ACCESS_CLIENT_ID",
            "MARINA_CF_ACCESS_CLIENT_SECRET",
            |name| match name {
                "MARINA_CF_ACCESS_CLIENT_ID" => Some(client_id.to_string()),
                "MARINA_CF_ACCESS_CLIENT_SECRET" => Some(client_secret.to_string()),
                _ => None,
            },
        )
        .unwrap();
        assert_eq!(
            headers,
            vec![
                serde_json::json!({"name": "CF-Access-Client-Id", "value": client_id}),
                serde_json::json!({"name": "CF-Access-Client-Secret", "value": client_secret}),
            ]
        );

        // Missing client_id_env fails closed and never leaks client_secret.
        let missing_id = super::cf_access_service_token_headers(
            &[],
            "MARINA_CF_ACCESS_CLIENT_ID",
            "MARINA_CF_ACCESS_CLIENT_SECRET",
            |name| match name {
                "MARINA_CF_ACCESS_CLIENT_SECRET" => Some(client_secret.to_string()),
                _ => None,
            },
        )
        .unwrap_err()
        .to_string();
        assert!(missing_id.contains("CF-Access-Client-Id"));
        assert!(missing_id.contains("MARINA_CF_ACCESS_CLIENT_ID"));
        assert!(!missing_id.contains(client_secret));

        // Missing client_secret_env fails closed and never leaks client_id.
        let missing_secret = super::cf_access_service_token_headers(
            &[],
            "MARINA_CF_ACCESS_CLIENT_ID",
            "MARINA_CF_ACCESS_CLIENT_SECRET",
            |name| match name {
                "MARINA_CF_ACCESS_CLIENT_ID" => Some(client_id.to_string()),
                _ => None,
            },
        )
        .unwrap_err()
        .to_string();
        assert!(missing_secret.contains("CF-Access-Client-Secret"));
        assert!(missing_secret.contains("MARINA_CF_ACCESS_CLIENT_SECRET"));
        assert!(!missing_secret.contains(client_id));

        // Explicit empty/whitespace runtime_env fails closed instead of falling back to process env.
        for blank in ["", "   \t "] {
            let err = super::cf_access_service_token_headers(
                &[(
                    "MARINA_CF_ACCESS_CLIENT_SECRET".to_string(),
                    blank.to_string(),
                )],
                "MARINA_CF_ACCESS_CLIENT_ID",
                "MARINA_CF_ACCESS_CLIENT_SECRET",
                |name| match name {
                    "MARINA_CF_ACCESS_CLIENT_ID" => Some(client_id.to_string()),
                    "MARINA_CF_ACCESS_CLIENT_SECRET" => Some(client_secret.to_string()),
                    _ => None,
                },
            )
            .unwrap_err()
            .to_string();
            assert!(err.contains("non-empty"));
            assert!(err.contains("MARINA_CF_ACCESS_CLIENT_SECRET"));
            assert!(!err.contains(client_id));
            assert!(!err.contains(client_secret));
        }

        // Empty process env also fails closed without leaking the other credential.
        let empty_proc_id = super::cf_access_service_token_headers(
            &[],
            "MARINA_CF_ACCESS_CLIENT_ID",
            "MARINA_CF_ACCESS_CLIENT_SECRET",
            |name| match name {
                "MARINA_CF_ACCESS_CLIENT_ID" => Some(String::new()),
                "MARINA_CF_ACCESS_CLIENT_SECRET" => Some(client_secret.to_string()),
                _ => None,
            },
        )
        .unwrap_err()
        .to_string();
        assert!(empty_proc_id.contains("MARINA_CF_ACCESS_CLIENT_ID"));
        assert!(!empty_proc_id.contains(client_secret));

        // Control characters in header values are rejected without leaking the secret.
        let crlf_secret = "leak-me\r\nX-Injected: bad";
        let crlf_err = super::cf_access_service_token_headers(
            &[],
            "MARINA_CF_ACCESS_CLIENT_ID",
            "MARINA_CF_ACCESS_CLIENT_SECRET",
            |name| match name {
                "MARINA_CF_ACCESS_CLIENT_ID" => Some(client_id.to_string()),
                "MARINA_CF_ACCESS_CLIENT_SECRET" => Some(crlf_secret.to_string()),
                _ => None,
            },
        )
        .unwrap_err()
        .to_string();
        assert!(crlf_err.contains("invalid control characters"));
        assert!(crlf_err.contains("MARINA_CF_ACCESS_CLIENT_SECRET"));
        assert!(!crlf_err.contains("leak-me"));
        assert!(!crlf_err.contains("X-Injected"));
        assert!(!crlf_err.contains(client_id));

        // Reserved Loom env names are rejected at resolution time too (defense-in-depth).
        let reserved_err = super::cf_access_service_token_headers(
            &[],
            "LOOM_GITHUB_CLIENT_ID",
            "MARINA_CF_ACCESS_CLIENT_SECRET",
            |_| Some("must-never-leak".to_string()),
        )
        .unwrap_err()
        .to_string();
        assert!(reserved_err.contains("reserved"));
        assert!(!reserved_err.contains("must-never-leak"));
    }

    #[serial_test::serial]
    #[tokio::test]
    async fn acp_server_configs_reads_cf_access_service_token_from_process_env() {
        const VALID_ID_VAR: &str = "TEST_MARINA_PROC_CF_ACCESS_CLIENT_ID";
        const VALID_SECRET_VAR: &str = "TEST_MARINA_PROC_CF_ACCESS_CLIENT_SECRET";

        struct EnvGuard(&'static str);
        impl Drop for EnvGuard {
            fn drop(&mut self) {
                std::env::remove_var(self.0);
            }
        }
        std::env::set_var(VALID_ID_VAR, "env-client-id.access");
        std::env::set_var(VALID_SECRET_VAR, "env-client-secret-value");
        let _g1 = EnvGuard(VALID_ID_VAR);
        let _g2 = EnvGuard(VALID_SECRET_VAR);

        let snapshot = weaver_api::McpPolicySnapshot {
            remote_servers: vec![weaver_api::RemoteMcpSnapshot {
                identity: "/marina/api".to_string(),
                group: "marina".to_string(),
                revision: 1,
                digest: "sha256:test".to_string(),
                server_name: "loom_remote_marina".to_string(),
                url: "https://marina.oa.dev/api/marina/mcp/".to_string(),
                auth: weaver_api::RemoteMcpAuth::CfAccessServiceToken {
                    client_id_env: VALID_ID_VAR.to_string(),
                    client_secret_env: VALID_SECRET_VAR.to_string(),
                },
            }],
            ..Default::default()
        };

        let servers = super::acp_server_configs(
            &["mcp__loom_remote_marina__*".to_string()],
            Some(&snapshot),
            &[],
        )
        .await
        .unwrap();
        assert_eq!(
            servers,
            [serde_json::json!({
                "type": "http",
                "name": "loom_remote_marina",
                "url": "https://marina.oa.dev/api/marina/mcp/",
                "headers": [
                    {"name": "CF-Access-Client-Id", "value": "env-client-id.access"},
                    {"name": "CF-Access-Client-Secret", "value": "env-client-secret-value"},
                ],
            })]
        );
    }

    #[test]
    fn aggregate_surface_names_every_tool_by_domain() {
        let tools = builtin_tools();
        let names = tools
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["name"].as_str().unwrap())
            .collect::<std::collections::BTreeSet<_>>();
        assert_eq!(names.len(), tools.as_array().unwrap().len());
        assert!(names.contains("github_issue_view"));
        assert!(names.contains("channel_send"));
        assert!(names.contains("artifact_get"));
    }

    #[test]
    fn registry_exposes_versioned_provider_neutral_sets() {
        let registry = super::registry();
        let set = &registry.capability_sets[0];
        assert_eq!(set.name, "loom/github/comment@v1");
        assert!(set.digest.starts_with("sha256:"));
        assert_eq!(set.tools.len(), 6);
        assert!(registry
            .capability_sets
            .iter()
            .all(|set| set.name.starts_with("loom/")));
        assert!(registry
            .capability_sets
            .iter()
            .any(|set| set.name == "loom/messaging/slack@v1"));
        assert!(registry
            .domains
            .iter()
            .all(|adapter| adapter.server_name == "loom"));
    }

    #[test]
    /// The digests pin what each capability advertises to an agent: they move
    /// when a tool's schema changes, so a session holding e.g.
    /// `loom/artifacts/write@v1` can tell that `write`'s tool definition
    /// changed under it. Re-pin only with a reason, and check whether tool
    /// *membership* moved too.
    fn builtin_capability_digests_are_stable() {
        let expected = [
            (
                "loom/github/comment@v1",
                "sha256:b05d602bb199e3ca1a0b8c807ecb3b84a0a1f7b673a080455b1822368a4b907e",
            ),
            (
                "loom/context/read@v1",
                "sha256:323c94d22bc51696bdedb4a84e4c04f174a46501beb2eb1ea8e19ca6ce349316",
            ),
            (
                "loom/channels/read@v1",
                "sha256:f4d4f6a80605a8784b068dc286bfcccef63f55c0b451c00f9ac301d111f43cc0",
            ),
            (
                "loom/channels/write@v1",
                "sha256:1b4861c1299557e09ae666883f0fe58a9f26f50503c4ab6ed7c5ff87c9889aa5",
            ),
            (
                "loom/artifacts/read@v1",
                "sha256:0d30a77b6ce8298c95eb36217e6c0217c0e8b15756fad577659a3d8eab94795b",
            ),
            (
                "loom/artifacts/write@v1",
                "sha256:997581be29ecee9edb3f3254b31717a4d5d9343423add8f1c5b132555fb2b8e7",
            ),
            (
                "loom/issues/read@v1",
                "sha256:37e9afd58241a3dc68edde6a4521b02afdd0f445d4eae6910da54fea05763803",
            ),
            (
                "loom/issues/write@v1",
                "sha256:1d3b61b7ef1f3e4f49ff403c1228cc2cab45c18d9108bb7cf1a76073701816fa",
            ),
            (
                "loom/sessions/read@v1",
                "sha256:a40d58bf4a0a8f0e22205a8379938c00b00d73941290a106df18411d0b78850f",
            ),
            (
                "loom/sessions/write@v1",
                "sha256:021c51cdef86f5a7a718295d78417769756dc22f1a826636afa56e654a7d679d",
            ),
            (
                "loom/messaging/post@v1",
                "sha256:b1a99d38ccdeb0f3e8bd2c05836f93354d56dba594096fa875672c22aa042f8e",
            ),
            (
                "loom/messaging/slack@v1",
                "sha256:89d1f86e4c28cf1c73287493609abbf347ff99a257e611107e62067840b854f4",
            ),
            (
                "loom/permissions/read@v1",
                "sha256:2e789d878d398cc3711aa398c64bb312d449237ff3bd2c15a414239fd68058c7",
            ),
            (
                "loom/permissions/request@v1",
                "sha256:e2d2e7c103d995b9d8a9374f77ba4e5f03d6ad34c26fd8478ff8c4ae3df1479d",
            ),
            (
                "loom/watches/state@v1",
                "sha256:582d00d9cb42f724a9559e2ad080ac221a264fabd94dbed5e985f129655c1bb1",
            ),
        ]
        .into_iter()
        .collect::<std::collections::BTreeMap<_, _>>();
        let mut actual = std::collections::BTreeMap::new();
        for adapter in super::adapters() {
            let advertised = (adapter.tools)();
            for set in (adapter.capability_sets)() {
                actual.insert(
                    set.name,
                    super::capability_set_digest(adapter, set, &advertised),
                );
            }
        }
        assert_eq!(actual.len(), expected.len(), "actual digests: {actual:#?}");
        // Report every drift at once, not just the first failure, so a re-pin
        // is a deliberate decision informed by everything that changed.
        let drift: Vec<String> = expected
            .iter()
            .filter(|(name, digest)| actual.get(**name).map(String::as_str) != Some(**digest))
            .map(|(name, digest)| {
                format!(
                    "  {name}\n    was {digest}\n    now {}",
                    actual.get(*name).map(String::as_str).unwrap_or("(absent)")
                )
            })
            .collect();
        assert!(
            drift.is_empty(),
            "{} capability set(s) changed what they advertise to agents:\n{}",
            drift.len(),
            drift.join("\n")
        );
    }

    #[tokio::test]
    async fn access_resolves_none_all_and_groups() {
        let db = crate::db::connect_in_memory().await.unwrap();
        let none = super::resolve_access(
            &db,
            &weaver_api::McpAccess {
                mode: "none".into(),
                groups: vec![],
            },
        )
        .await
        .unwrap();
        assert!(none.capability_sets.is_empty());
        let github = super::resolve_access(
            &db,
            &weaver_api::McpAccess {
                mode: "groups".into(),
                groups: vec!["github".into()],
            },
        )
        .await
        .unwrap();
        assert_eq!(github.capability_sets.len(), 1);
        assert_eq!(github.capability_sets[0].name, "loom/github/comment@v1");
        assert!(super::resolve_access(
            &db,
            &weaver_api::McpAccess {
                mode: "groups".into(),
                groups: vec!["missing".into()],
            }
        )
        .await
        .is_err());
    }

    #[test]
    fn every_adapter_satisfies_the_registry_contract() {
        super::validate_adapters();
        for adapter in super::adapters() {
            let listed = (adapter.tools)();
            let names = listed
                .as_array()
                .unwrap()
                .iter()
                .map(|tool| tool["name"].as_str().unwrap())
                .collect::<Vec<_>>();
            assert!(!names.is_empty(), "{} has no tools", adapter.name);
            for tool in names {
                assert!(
                    (adapter.capability_sets)()
                        .iter()
                        .any(|set| set.tools.contains(&tool)),
                    "{} tool {tool} belongs to no capability set",
                    adapter.name
                );
            }
        }
    }
}
