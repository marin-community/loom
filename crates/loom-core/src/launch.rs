//! Canonical profile-template resolution for previews, creates, clones, and
//! handoffs.
//!
//! Profiles remain mutable templates. A [`ResolvedLaunch`] is the concrete,
//! non-secret snapshot approved by a caller and stamped on a session. Keeping
//! this logic outside the web handlers prevents the SPA, CLI, and background
//! producers from growing subtly different launch rules.

use anyhow::{anyhow, bail, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use weaver_api::{
    LaunchCapacityView, LaunchOverrides, LaunchProvenanceView, LaunchSelection, ProfileEnvView,
    ResolvedLaunchPolicyView, ResolvedLaunchView, SessionMcpPolicyView,
};

use crate::db::Db;
use crate::profile::Profile;

const RESOLVER_SCHEMA_VERSION: &str = "launch-resolver-v2";
pub const DEFAULT_CLAUDE_MODEL: &str = "claude-opus-5-5";

/// Context-derived class for producers such as watches. `None` lets the
/// profile supply its class, the default for interactive launches.
#[derive(Debug, Clone, Default)]
pub struct ResolveOptions {
    pub default_class: Option<String>,
    /// A handoff keeps one live session rather than consuming another slot.
    /// Credit that session when it already belongs to the selected profile.
    pub capacity_credit_profile: Option<String>,
    /// Template composition (for example profile cloning) validates immutable
    /// selectors and policy without treating current launch occupancy as an
    /// error. Ordinary previews and admissions leave this false.
    pub ignore_capacity: bool,
}

/// Exact server-side result. `view` is safe to return; the remaining fields
/// retain the private data provisioning and persistence need.
pub struct ResolvedLaunch {
    pub profile: Profile,
    pub mcp_policy: weaver_api::McpPolicySnapshot,
    pub runtime_permissions: Vec<String>,
    /// Exact custom runtime definition used to derive `view` and its resolver
    /// revision.
    pub custom_agent: Option<crate::custom_agents::CustomAgent>,
    pub view: ResolvedLaunchView,
}

/// Private extension of the public launch view stored in `sessions.launch_snapshot`.
/// Flattened to match rows written before custom-agent commands were redacted
/// from [`ResolvedLaunchView`]; keeps those rows readable.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedLaunchSnapshot {
    #[serde(flatten)]
    view: ResolvedLaunchView,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    custom_agent: Option<PersistedCustomAgent>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedCustomAgent {
    name: String,
    label: String,
    setup: String,
    launch: String,
    resume: String,
    reports_status: bool,
    protocol: String,
}

impl From<&crate::custom_agents::CustomAgent> for PersistedCustomAgent {
    fn from(custom: &crate::custom_agents::CustomAgent) -> Self {
        Self {
            name: custom.name.clone(),
            label: custom.label.clone(),
            setup: custom.setup.clone(),
            launch: custom.launch.clone(),
            resume: custom.resume.clone(),
            reports_status: custom.reports_status,
            protocol: custom.protocol.clone(),
        }
    }
}

impl From<PersistedCustomAgent> for crate::custom_agents::CustomAgent {
    fn from(custom: PersistedCustomAgent) -> Self {
        Self {
            name: custom.name,
            label: custom.label,
            setup: custom.setup,
            launch: custom.launch,
            resume: custom.resume,
            reports_status: custom.reports_status,
            protocol: custom.protocol,
            created_at: String::new(),
            updated_at: String::new(),
        }
    }
}

pub struct LaunchSnapshot {
    pub view: ResolvedLaunchView,
    pub custom_agent: Option<crate::custom_agents::CustomAgent>,
}

pub fn serialize_snapshot(
    view: &ResolvedLaunchView,
    custom_agent: Option<&crate::custom_agents::CustomAgent>,
) -> serde_json::Result<String> {
    serde_json::to_string(&PersistedLaunchSnapshot {
        view: view.clone(),
        custom_agent: custom_agent.map(PersistedCustomAgent::from),
    })
}

pub fn deserialize_snapshot(snapshot: &str) -> serde_json::Result<LaunchSnapshot> {
    let persisted: PersistedLaunchSnapshot = serde_json::from_str(snapshot)?;
    Ok(LaunchSnapshot {
        view: persisted.view,
        custom_agent: persisted.custom_agent.map(Into::into),
    })
}

fn selected(value: &Option<String>) -> Option<&str> {
    value.as_deref().map(str::trim)
}

fn nonempty(value: &Option<String>) -> Option<&str> {
    selected(value).filter(|value| !value.is_empty())
}

fn has_override(overrides: &LaunchOverrides) -> bool {
    [
        &overrides.agent,
        &overrides.model,
        &overrides.effort,
        &overrides.fast,
        &overrides.protocol,
        &overrides.mode,
        &overrides.class,
    ]
    .into_iter()
    .any(Option::is_some)
}

fn normalized_selection(selection: &LaunchSelection) -> LaunchSelection {
    let trim = |value: &Option<String>| value.as_ref().map(|value| value.trim().to_string());
    let nonempty = |value: &Option<String>| trim(value).filter(|value| !value.is_empty());
    LaunchSelection {
        profile: selection.profile.trim().to_string(),
        overrides: LaunchOverrides {
            // An empty agent has no useful explicit meaning (unlike model and
            // effort, where empty selects the runtime default). Normalize it to
            // omission so resolution and provenance agree for raw API callers.
            agent: nonempty(&selection.overrides.agent),
            model: trim(&selection.overrides.model),
            effort: trim(&selection.overrides.effort),
            fast: trim(&selection.overrides.fast),
            protocol: trim(&selection.overrides.protocol),
            mode: trim(&selection.overrides.mode),
            class: trim(&selection.overrides.class),
        },
    }
}

async fn policy_defaults(db: &Db, class: &str) -> (i64, i64) {
    if class != "automation" {
        return (
            weaver_core::config::DEFAULT_INTERACTIVE_IDLE_ARCHIVE_SECS,
            0,
        );
    }
    let idle = weaver_core::config::get(db, "automation.idle_archive_secs")
        .await
        .and_then(|value| value.parse().ok())
        .unwrap_or(weaver_core::config::DEFAULT_AUTOMATION_IDLE_ARCHIVE_SECS);
    let turns = weaver_core::config::get(db, "automation.turn_cap")
        .await
        .and_then(|value| value.parse().ok())
        .unwrap_or(weaver_core::config::DEFAULT_AUTOMATION_TURN_CAP);
    (idle, turns)
}

async fn resolver_revision(
    db: &Db,
    metadata: &crate::agent::AgentMetadata,
    custom_agents: &[crate::custom_agents::CustomAgent],
    policy_defaults: (i64, i64),
) -> Result<String> {
    // A global registry fingerprint: a custom runtime or MCP definition
    // changing forces every open launch form to re-preview, even when its
    // selected profile did not change. The hash never exposes custom MCP
    // source; only the server computes it.
    let mut mcp_registry = crate::mcp::registry();
    mcp_registry.custom_servers = crate::custom_mcp::list(db).await?;
    mcp_registry.remote_servers = crate::remote_mcp::list(db).await?;
    let payload = serde_json::to_vec(&(
        RESOLVER_SCHEMA_VERSION,
        metadata,
        custom_agents,
        mcp_registry,
        policy_defaults,
    ))?;
    Ok(format!("sha256:{:x}", Sha256::digest(payload)))
}

/// Recompute the resolver fingerprint for one agent/class pair against the
/// registry as it stands now. A provisioning task verifies this against the
/// revision its request accepted before reading the registry to construct the
/// agent's launch command, so a registry edit mid-provisioning fails the launch
/// onto the session row instead of running a generation nobody previewed.
pub async fn current_resolver_revision(db: &Db, agent: &str, class: &str) -> Result<String> {
    let custom_agents = crate::custom_agents::list(db).await?;
    let metadata = crate::agent::metadata_for(db, agent)
        .await?
        .ok_or_else(|| anyhow!("unknown agent '{agent}'"))?;
    let defaults = policy_defaults(db, class).await;
    resolver_revision(db, &metadata, &custom_agents, defaults).await
}

/// Resolve one named profile plus permitted one-launch overrides.
pub async fn resolve(
    db: &Db,
    selection: &LaunchSelection,
    options: &ResolveOptions,
) -> Result<ResolvedLaunch> {
    let selection = normalized_selection(selection);
    let profile_name = if selection.profile.is_empty() {
        crate::profile::DEFAULT_PROFILE
    } else {
        &selection.profile
    };
    let profile = crate::profile::get(db, profile_name)
        .await?
        .ok_or_else(|| anyhow!("unknown profile '{profile_name}'"))?;
    let overrides = &selection.overrides;
    if profile.strict && has_override(overrides) {
        bail!("strict profile '{profile_name}' does not allow launch overrides");
    }

    let agent_overridden = overrides.agent.is_some();
    let agent = nonempty(&overrides.agent)
        .map(str::to_string)
        .unwrap_or_else(|| profile.agent_kind.clone());
    if overrides.agent.is_some() && agent.is_empty() {
        bail!("launch override agent must not be empty");
    }
    // Read the custom registry once: metadata and the resolver fingerprint
    // derive from this same row, and it is retained through launch. An edit
    // after this point either conflicts with the caller's preview or can't
    // change the command run.
    let custom_agents = crate::custom_agents::list(db).await?;
    let custom_agent = if crate::agent::builtin_agent_type(&agent).is_some() {
        None
    } else {
        Some(
            custom_agents
                .iter()
                .find(|candidate| candidate.name == agent)
                .cloned()
                .ok_or_else(|| anyhow!("unknown agent '{agent}'"))?,
        )
    };
    let metadata = match custom_agent.as_ref() {
        Some(custom) => crate::agent::custom_metadata(custom),
        None => crate::agent::metadata_for(db, &agent)
            .await?
            .ok_or_else(|| anyhow!("unknown agent '{agent}'"))?,
    };

    let (model, model_source) = match selected(&overrides.model) {
        Some(value) => (value.to_string(), "launch_override"),
        None if agent_overridden || profile.model.is_empty() => {
            if agent == "claude" {
                (DEFAULT_CLAUDE_MODEL.to_string(), "agent_default")
            } else {
                (String::new(), "agent_default")
            }
        }
        None => (profile.model.clone(), "profile"),
    };
    let model = if model_source == "profile" && crate::agent::builtin_agent_type(&agent).is_some() {
        crate::agent::model_successor(db, &agent, &model).await
    } else {
        model
    };
    let (effort, effort_source) = match selected(&overrides.effort) {
        Some(value) => (value.to_string(), "launch_override"),
        None if agent_overridden => (String::new(), "agent_default"),
        None if profile.effort.is_empty() => (String::new(), "agent_default"),
        None => (profile.effort.clone(), "profile"),
    };
    let (fast, fast_source) = match selected(&overrides.fast) {
        Some(value) => (value.to_string(), "launch_override"),
        None if agent_overridden => (String::new(), "agent_default"),
        None if profile.fast.is_empty() => (String::new(), "agent_default"),
        None => (profile.fast.clone(), "profile"),
    };
    crate::agent::validate_model_of(db, &metadata, &model)
        .await
        .map_err(|error| anyhow!(error))?;
    crate::agent::validate_effort(&metadata, &model, &effort).map_err(|error| anyhow!(error))?;
    crate::agent::validate_fast(&fast).map_err(|error| anyhow!(error))?;

    let protocol_requested = selected(&overrides.protocol).or_else(|| {
        (!agent_overridden && !profile.protocol.trim().is_empty())
            .then_some(profile.protocol.as_str())
    });
    let protocol = crate::agent::resolve_protocol(&metadata, protocol_requested)
        .map_err(|error| anyhow!(error))?;
    let protocol_source = if overrides.protocol.is_some() {
        "launch_override"
    } else if agent_overridden || profile.protocol.trim().is_empty() {
        "agent_default"
    } else {
        "profile"
    };

    let (mode, mode_source) = match nonempty(&overrides.mode) {
        Some(value) => (value.to_string(), "launch_override"),
        None => (profile.mode.clone(), "profile"),
    };
    if !matches!(
        mode.as_str(),
        "auto" | "default" | "acceptEdits" | "plan" | "bypassPermissions"
    ) {
        bail!("invalid launch mode '{mode}'");
    }
    if protocol == "acp" && custom_agent.is_none() {
        if let Some(kind) = crate::agent::BuiltinAgentKind::parse(&agent) {
            if crate::agent::acp_mode_for(kind, &mode).is_none() {
                bail!(
                    "{} has no '{mode}' mode (accepted: {})",
                    kind.as_str(),
                    kind.acp_modes().join(", ")
                );
            }
        }
    }

    let (class, class_source) = match nonempty(&overrides.class) {
        Some(value) => (value.to_string(), "launch_override"),
        None => match &options.default_class {
            Some(value) => (value.clone(), "origin_default"),
            None => (profile.class.clone(), "profile"),
        },
    };
    if !matches!(class.as_str(), "interactive" | "automation") {
        bail!("invalid class '{class}' (expected 'interactive' or 'automation')");
    }

    let mcp_policy = profile.mcp_policy_snapshot()?;
    let mut errors = Vec::new();
    let runtime_permissions =
        crate::profile::effective_allowed_tool_rules_for(&profile, &mcp_policy)?;
    if protocol != "acp"
        && (mcp_policy.selection.mode != "none"
            || !mcp_policy.capability_sets.is_empty()
            || !mcp_policy.custom_servers.is_empty())
    {
        errors.push(
            "MCP policy requires the ACP protocol; terminal launches cannot apply the displayed MCP permissions"
                .to_string(),
        );
    }
    let active = crate::profile::active_count(db, profile_name).await?;
    let maximum = (profile.max_concurrent > 0).then_some(profile.max_concurrent);
    let available = maximum.map(|maximum| (maximum - active).max(0));
    let keeps_existing_slot = options
        .capacity_credit_profile
        .as_deref()
        .is_some_and(|current| current == profile_name);
    let allowed = keeps_existing_slot || available.is_none_or(|available| available > 0);
    if !allowed && !options.ignore_capacity {
        errors.push(format!(
            "profile '{profile_name}' has reached its max_concurrent limit ({})",
            profile.max_concurrent
        ));
    }

    let environment = crate::profile::env_meta(db, profile_name)
        .await?
        .into_iter()
        .map(|entry| ProfileEnvView {
            name: entry.name,
            source: entry.source,
            secret_ref: entry.secret_ref,
            updated_at: entry.updated_at,
        })
        .collect();
    let defaults = policy_defaults(db, &class).await;
    let idle_archive_secs = profile.idle_archive_secs.unwrap_or(defaults.0);
    let turn_budget = profile.turn_budget.unwrap_or(defaults.1);
    let resolver_revision = resolver_revision(db, &metadata, &custom_agents, defaults).await?;
    let locked_fields = if profile.strict {
        [
            "agent", "model", "effort", "fast", "protocol", "mode", "class",
        ]
        .into_iter()
        .map(str::to_string)
        .collect()
    } else {
        Vec::new()
    };
    let view = ResolvedLaunchView {
        selection: LaunchSelection {
            profile: profile_name.to_string(),
            overrides: selection.overrides.clone(),
        },
        profile_lifetime: profile.lifetime,
        profile_revision: profile.revision,
        resolver_revision,
        agent,
        model,
        effort,
        fast,
        protocol,
        mode,
        class,
        locked_fields,
        provenance: LaunchProvenanceView {
            agent: if overrides.agent.is_some() {
                "launch_override".to_string()
            } else {
                "profile".to_string()
            },
            model: model_source.to_string(),
            effort: effort_source.to_string(),
            fast: fast_source.to_string(),
            protocol: protocol_source.to_string(),
            mode: mode_source.to_string(),
            class: class_source.to_string(),
            idle_archive_secs: if profile.idle_archive_secs.is_some() {
                "profile"
            } else {
                "policy_default"
            }
            .to_string(),
            turn_budget: if profile.turn_budget.is_some() {
                "profile"
            } else {
                "policy_default"
            }
            .to_string(),
        },
        capacity: LaunchCapacityView {
            active,
            maximum,
            available,
            allowed,
        },
        policy: ResolvedLaunchPolicyView {
            strict: profile.strict,
            restricted: profile.restricted,
            env_clear: profile.env_clear,
            environment,
            ambient_allowlist: profile.ambient_names()?,
            idle_archive_secs: Some(idle_archive_secs),
            turn_budget: Some(turn_budget),
            prelude: profile.prelude.clone(),
            instructions: profile.instructions.clone(),
            github_repositories: profile.github_repositories()?,
            runtime_permissions: runtime_permissions.clone(),
            mcp_policy: SessionMcpPolicyView::from(&mcp_policy),
        },
        valid: errors.is_empty(),
        errors,
    };
    Ok(ResolvedLaunch {
        profile,
        mcp_policy,
        runtime_permissions,
        custom_agent,
        view,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn claude_launch_resolves_explicit_opus_default_and_preserves_model_choices() {
        let db = crate::db::connect_in_memory().await.unwrap();
        sqlx::query("UPDATE profiles SET agent_kind = 'claude', model = '' WHERE name = 'default'")
            .execute(&db)
            .await
            .unwrap();

        let selection = LaunchSelection::default();
        let default = resolve(&db, &selection, &ResolveOptions::default())
            .await
            .unwrap();
        assert_eq!(default.view.model, "claude-opus-5-5");
        assert_eq!(default.view.provenance.model, "agent_default");

        let explicit = resolve(
            &db,
            &LaunchSelection {
                overrides: LaunchOverrides {
                    model: Some("claude-sonnet-4-5".to_string()),
                    ..Default::default()
                },
                ..selection.clone()
            },
            &ResolveOptions::default(),
        )
        .await
        .unwrap();
        assert_eq!(explicit.view.model, "claude-sonnet-4-5");
        assert_eq!(explicit.view.provenance.model, "launch_override");

        sqlx::query("UPDATE profiles SET model = 'claude-opus-4-8' WHERE name = 'default'")
            .execute(&db)
            .await
            .unwrap();
        let profile = resolve(&db, &selection, &ResolveOptions::default())
            .await
            .unwrap();
        assert_eq!(profile.view.model, "claude-opus-4-8");
        assert_eq!(profile.view.provenance.model, "profile");

        sqlx::query("UPDATE profiles SET agent_kind = 'codex', model = 'gpt-5.6-sol' WHERE name = 'default'")
            .execute(&db)
            .await
            .unwrap();
        let agent_override = resolve(
            &db,
            &LaunchSelection {
                overrides: LaunchOverrides {
                    agent: Some("claude".to_string()),
                    ..Default::default()
                },
                ..selection
            },
            &ResolveOptions::default(),
        )
        .await
        .unwrap();
        assert_eq!(agent_override.view.model, "claude-opus-5-5");
        assert_eq!(agent_override.view.provenance.model, "agent_default");
    }

    #[tokio::test]
    async fn a_launch_follows_a_dropped_model_without_rewriting_the_profile() {
        let db = crate::db::connect_in_memory().await.unwrap();
        sqlx::query(
            "UPDATE profiles SET agent_kind = 'cursor-agent', model = 'claude-opus-4-8' WHERE name = 'default'",
        )
        .execute(&db)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO harness_model_catalog (harness, model_id, label) VALUES
             ('cursor-agent', 'claude-opus-5-5', 'Opus 5.5'),
             ('cursor-agent', 'claude-sonnet-5-5', 'Sonnet 5.5')",
        )
        .execute(&db)
        .await
        .unwrap();
        let resolved = resolve(&db, &LaunchSelection::default(), &ResolveOptions::default())
            .await
            .unwrap();
        assert_eq!(resolved.view.model, "claude-opus-5-5");
        assert_eq!(resolved.view.provenance.model, "profile");
        let stored: String =
            sqlx::query_scalar("SELECT model FROM profiles WHERE name = 'default'")
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(stored, "claude-opus-4-8");

        let explicit = resolve(
            &db,
            &LaunchSelection {
                overrides: LaunchOverrides {
                    model: Some("claude-opus-4-8".to_string()),
                    ..Default::default()
                },
                ..LaunchSelection::default()
            },
            &ResolveOptions::default(),
        )
        .await
        .unwrap();
        assert_eq!(explicit.view.model, "claude-opus-4-8");
        assert_eq!(explicit.view.provenance.model, "launch_override");
    }

    #[tokio::test]
    async fn override_resolution_tracks_provenance_without_mutating_profile() {
        let db = crate::db::connect_in_memory().await.unwrap();
        let before = crate::profile::get(&db, "default").await.unwrap().unwrap();
        let resolved = resolve(
            &db,
            &LaunchSelection {
                profile: "default".to_string(),
                overrides: LaunchOverrides {
                    agent: Some("codex".to_string()),
                    model: Some("gpt-5.6-sol".to_string()),
                    effort: Some("high".to_string()),
                    ..Default::default()
                },
            },
            &ResolveOptions::default(),
        )
        .await
        .unwrap();

        assert_eq!(resolved.view.agent, "codex");
        assert_eq!(resolved.view.provenance.agent, "launch_override");
        assert_eq!(resolved.view.provenance.model, "launch_override");
        assert_eq!(resolved.view.provenance.effort, "launch_override");
        assert_eq!(
            crate::profile::get(&db, "default")
                .await
                .unwrap()
                .unwrap()
                .revision,
            before.revision
        );
    }

    #[tokio::test]
    async fn strict_profile_rejects_every_override() {
        let db = crate::db::connect_in_memory().await.unwrap();
        let error = resolve(
            &db,
            &LaunchSelection {
                profile: "watch".to_string(),
                overrides: LaunchOverrides {
                    effort: Some("high".to_string()),
                    ..Default::default()
                },
            },
            &ResolveOptions::default(),
        )
        .await
        .err()
        .expect("strict override rejected");
        assert!(error
            .to_string()
            .contains("does not allow launch overrides"));
    }

    #[tokio::test]
    async fn profile_capacity_resolution_counts_only_active_sessions() {
        let db = crate::db::connect_in_memory().await.unwrap();
        let source = crate::profile::get(&db, "default").await.unwrap().unwrap();
        let mut input = source.as_input().unwrap();
        input.name = "one-at-a-time".to_string();
        input.max_concurrent = 1;
        crate::profile::upsert(&db, &input).await.unwrap();
        let branch = weaver_core::branch::upsert(&db, "/repo/one", "weaver/active", "main")
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO sessions
             (id, branch_id, work_dir, term_session, status, profile)
             VALUES ('active', ?, '/repo/one', 'term-active', 'running', 'one-at-a-time')",
        )
        .bind(&branch.id)
        .execute(&db)
        .await
        .unwrap();
        let selection = LaunchSelection {
            profile: "one-at-a-time".to_string(),
            ..Default::default()
        };

        let full = resolve(&db, &selection, &ResolveOptions::default())
            .await
            .unwrap();
        assert_eq!(full.view.capacity.active, 1);
        assert_eq!(full.view.capacity.maximum, Some(1));
        assert_eq!(full.view.capacity.available, Some(0));
        assert!(!full.view.capacity.allowed);
        assert!(!full.view.valid);

        sqlx::query("UPDATE sessions SET status = 'archived' WHERE id = 'active'")
            .execute(&db)
            .await
            .unwrap();
        let available = resolve(&db, &selection, &ResolveOptions::default())
            .await
            .unwrap();
        assert_eq!(available.view.capacity.active, 0);
        assert!(available.view.capacity.allowed);
        assert!(available.view.valid);
    }

    #[tokio::test]
    async fn empty_profile_selectors_report_agent_default_provenance() {
        let db = crate::db::connect_in_memory().await.unwrap();
        sqlx::query(
            "UPDATE profiles SET model = '', effort = '', protocol = '' WHERE name = 'default'",
        )
        .execute(&db)
        .await
        .unwrap();
        let resolved = resolve(&db, &LaunchSelection::default(), &ResolveOptions::default())
            .await
            .unwrap();

        assert_eq!(resolved.view.provenance.model, "agent_default");
        assert_eq!(resolved.view.provenance.effort, "agent_default");
        assert_eq!(resolved.view.provenance.protocol, "agent_default");
        assert_eq!(
            resolved.view.policy.idle_archive_secs,
            Some(weaver_core::config::DEFAULT_INTERACTIVE_IDLE_ARCHIVE_SECS)
        );
        assert_eq!(resolved.view.provenance.idle_archive_secs, "policy_default");
    }

    #[tokio::test]
    async fn blank_agent_override_is_normalized_to_inheritance() {
        let db = crate::db::connect_in_memory().await.unwrap();
        let resolved = resolve(
            &db,
            &LaunchSelection {
                profile: "default".to_string(),
                overrides: LaunchOverrides {
                    agent: Some("   ".to_string()),
                    ..Default::default()
                },
            },
            &ResolveOptions::default(),
        )
        .await
        .unwrap();

        assert_eq!(resolved.view.selection.overrides.agent, None);
        assert_eq!(resolved.view.provenance.agent, "profile");
        assert_eq!(resolved.view.provenance.model, "agent_default");
    }

    #[tokio::test]
    async fn protocol_override_cannot_strand_mcp_policy_on_terminal() {
        let db = crate::db::connect_in_memory().await.unwrap();
        sqlx::query(
            "UPDATE profiles
             SET mcp_access = (SELECT mcp_access FROM profiles WHERE name = 'github_comment'),
                 mcp_policy = (SELECT mcp_policy FROM profiles WHERE name = 'github_comment')
             WHERE name = 'default'",
        )
        .execute(&db)
        .await
        .unwrap();
        let resolved = resolve(
            &db,
            &LaunchSelection {
                profile: "default".to_string(),
                overrides: LaunchOverrides {
                    protocol: Some("terminal".to_string()),
                    ..Default::default()
                },
            },
            &ResolveOptions::default(),
        )
        .await
        .unwrap();

        assert!(!resolved.view.valid);
        assert!(resolved
            .view
            .errors
            .iter()
            .any(|error| error.contains("MCP policy requires the ACP protocol")));
    }

    #[tokio::test]
    async fn policy_default_changes_advance_the_resolver_revision() {
        let db = crate::db::connect_in_memory().await.unwrap();
        let options = ResolveOptions {
            default_class: Some("automation".to_string()),
            ..Default::default()
        };
        let before = resolve(&db, &LaunchSelection::default(), &options)
            .await
            .unwrap();
        assert_eq!(before.view.provenance.idle_archive_secs, "policy_default");

        weaver_core::config::apply(
            &db,
            &[(
                "automation.idle_archive_secs".to_string(),
                Some("1234".to_string()),
            )],
        )
        .await
        .unwrap();
        let after = resolve(&db, &LaunchSelection::default(), &options)
            .await
            .unwrap();
        assert_eq!(after.view.policy.idle_archive_secs, Some(1234));
        assert_ne!(before.view.resolver_revision, after.view.resolver_revision);
    }

    #[tokio::test]
    async fn custom_agent_snapshot_and_resolver_revision_stay_coupled() {
        let db = crate::db::connect_in_memory().await.unwrap();
        let mut custom = crate::custom_agents::CustomAgent {
            name: "reviewed-runtime".to_string(),
            label: "Reviewed runtime".to_string(),
            setup: "printf reviewed-setup".to_string(),
            launch: "printf old > reviewed-runtime.txt".to_string(),
            resume: "printf reviewed-resume".to_string(),
            reports_status: false,
            protocol: "terminal".to_string(),
            created_at: String::new(),
            updated_at: String::new(),
        };
        crate::custom_agents::set(&db, &custom).await.unwrap();
        let selection = LaunchSelection {
            profile: "default".to_string(),
            overrides: LaunchOverrides {
                agent: Some(custom.name.clone()),
                ..Default::default()
            },
        };

        let reviewed = resolve(&db, &selection, &ResolveOptions::default())
            .await
            .unwrap();
        let public = serde_json::to_string(&reviewed.view).unwrap();
        assert!(
            !public.contains("custom_agent")
                && [&custom.setup, &custom.launch, &custom.resume]
                    .into_iter()
                    .all(|command| !public.contains(command)),
            "the public launch view must redact the private custom-agent envelope"
        );
        let persisted = serialize_snapshot(&reviewed.view, reviewed.custom_agent.as_ref()).unwrap();
        let recovered = deserialize_snapshot(&persisted)
            .unwrap()
            .custom_agent
            .unwrap();
        let accepted = reviewed.custom_agent.as_ref().unwrap();
        assert_eq!(
            (
                &recovered.name,
                &recovered.label,
                &recovered.setup,
                &recovered.launch,
                &recovered.resume,
                recovered.reports_status,
                &recovered.protocol,
            ),
            (
                &accepted.name,
                &accepted.label,
                &accepted.setup,
                &accepted.launch,
                &accepted.resume,
                accepted.reports_status,
                &accepted.protocol,
            ),
            "the legacy flattened row shape must recover the exact accepted runtime"
        );

        custom.launch = "printf new > reviewed-runtime.txt".to_string();
        crate::custom_agents::set(&db, &custom).await.unwrap();
        let fresh = resolve(&db, &selection, &ResolveOptions::default())
            .await
            .unwrap();

        assert_ne!(
            reviewed.view.resolver_revision,
            fresh.view.resolver_revision
        );
    }

    #[tokio::test]
    async fn current_resolver_revision_tracks_registry_edits() {
        let db = crate::db::connect_in_memory().await.unwrap();
        let before = current_resolver_revision(&db, "claude", "interactive")
            .await
            .unwrap();
        // The generation is stable when nothing changed…
        assert_eq!(
            current_resolver_revision(&db, "claude", "interactive")
                .await
                .unwrap(),
            before
        );
        // …and moves with a registry edit: a provisioning task that accepted
        // the old revision fails its drift check instead of constructing the
        // agent's launch command against a generation nobody previewed.
        crate::custom_agents::set(
            &db,
            &crate::custom_agents::CustomAgent {
                name: "probe-agent".to_string(),
                label: "Probe".to_string(),
                setup: String::new(),
                launch: "echo hi".to_string(),
                resume: String::new(),
                reports_status: false,
                protocol: "terminal".to_string(),
                created_at: String::new(),
                updated_at: String::new(),
            },
        )
        .await
        .unwrap();
        let after = current_resolver_revision(&db, "claude", "interactive")
            .await
            .unwrap();
        assert_ne!(after, before);
    }

    /// The drift check a provisioning task runs must be stable: the request
    /// resolves once and the task recomputes the same hash later, so any
    /// hash instability would fail healthy launches with a spurious conflict.
    #[tokio::test]
    async fn current_resolver_revision_is_stable_across_repeated_computation() {
        let db = crate::db::connect_in_memory().await.unwrap();
        sqlx::query("UPDATE profiles SET agent_kind = 'claude', class = 'automation' WHERE name = 'default'")
            .execute(&db)
            .await
            .unwrap();
        let selection = LaunchSelection::default();
        for _ in 0..2000 {
            let resolved = resolve(&db, &selection, &ResolveOptions::default())
                .await
                .unwrap();
            let current =
                current_resolver_revision(&db, &resolved.view.agent, &resolved.view.class)
                    .await
                    .unwrap();
            assert_eq!(
                current, resolved.view.resolver_revision,
                "the resolver revision must hash identically on recomputation"
            );
        }
    }
}
