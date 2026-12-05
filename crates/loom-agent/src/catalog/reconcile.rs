//! Incremental and full catalogue reconciliation.
//!
//! Rows are written as each model's fetch lands, so an interrupted Cursor
//! pass keeps its progress and the next boot's incremental scope finishes it.
//! A failed probe leaves whatever rows already exist (stale-if-present).

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::store::{self, CatalogRow};
use crate::acp::probe::ProbeSession;
use crate::db::Db;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    Incremental,
    Full,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trigger {
    Boot,
    /// A retry of a harness that has never stored a row. Does not start
    /// another retry loop.
    Bootstrap,
    Tick,
    Manual,
    Credential,
}

/// How old a stored option set may get before the next pass refetches it.
const REFRESH_AGE: chrono::Duration = chrono::Duration::days(7);
const BOOTSTRAP_INITIAL: Duration = Duration::from_secs(2);
const BOOTSTRAP_CAP: Duration = Duration::from_secs(15 * 60);

/// How long [`first_boot_gate`] waits for its parallel probes before the
/// HTTP port opens anyway. The probes are not stopped on fall-through —
/// they finish in the background. Callers that wait for the server's port
/// (the CLI's daemonized-start health wait) must budget for this delay,
/// so it is exported as the ceiling a boot can legally take.
pub const GATE_TIMEOUT: Duration = Duration::from_secs(60);

/// Whether [`first_boot_gate`] already ran this process's boot probes, so
/// [`run`] skips its own boot pass.
static FIRST_BOOT_PROBES_DONE: AtomicBool = AtomicBool::new(false);

/// Tests reset the process-global done mark so each gate test observes its
/// own run.
#[cfg(test)]
fn reset_first_boot_gate_for_test() {
    FIRST_BOOT_PROBES_DONE.store(false, Ordering::Release);
}

/// The first-boot catalogue gate, run before the HTTP port opens.
///
/// On a database with no catalogue rows at all (a fresh install), probe every
/// installed harness in parallel so a first visit renders a populated picker
/// instead of an empty one — builtins ship no static model lists. The overall
/// wait is capped at [`GATE_TIMEOUT`]: on fall-through the port opens with a
/// warning and the probes finish in the background, each harness's bootstrap
/// retry loop still fetching whatever is missing.
///
/// Returns whether the probes ran; when they did, [`run`] skips its own boot
/// pass. The Opencode credential payload is imported first so the probes see
/// whatever the operator declared for this boot — and so a normal restart,
/// which does not gate, still gets its import from the caller's perspective.
pub async fn first_boot_gate(db: &Db, opencode_credentials: Option<String>) -> bool {
    if disabled() {
        return false;
    }
    // The switch gates provisioning too: a test server must not touch the
    // host's real credential store.
    super::provision::import_opencode_credentials(db, opencode_credentials.as_deref()).await;
    first_boot_gate_with(db, installed_harnesses().await, GATE_TIMEOUT).await
}

/// [`first_boot_gate`] over an explicit harness set and cap, so tests drive
/// the gating condition, the fall-through, and the done mark without needing
/// an installed harness or a real 60-second wait.
async fn first_boot_gate_with(db: &Db, harnesses: Vec<String>, cap: Duration) -> bool {
    if harnesses.is_empty() {
        return false;
    }
    for harness in &harnesses {
        if !store::list(db, harness)
            .await
            .unwrap_or_default()
            .is_empty()
        {
            // Some harness already has a catalogue: a normal restart, where
            // the background boot pass refreshes as before.
            return false;
        }
    }
    let mut probes = tokio::task::JoinSet::new();
    for harness in harnesses {
        let db = db.clone();
        probes.spawn(async move {
            if let Err(error) =
                reconcile_harness(&db, &harness, Some(Scope::Full), Trigger::Boot).await
            {
                tracing::warn!(harness = %harness, %error, "first-boot catalogue probe failed");
            }
        });
    }
    let drained = async { while probes.join_next().await.is_some() {} };
    if tokio::time::timeout(cap, drained).await.is_err() {
        tracing::warn!(
            timeout = ?cap,
            "first-boot catalogue probes still running; opening the port and letting them finish in the background"
        );
    } else {
        tracing::info!("first-boot catalogue probes finished; opening the port");
    }
    // On fall-through the probes are detached, not stopped.
    probes.detach_all();
    FIRST_BOOT_PROBES_DONE.store(true, Ordering::Release);
    true
}

pub fn scope_for(rows: &[CatalogRow], version: &str, fingerprint: &str, stale: bool) -> Scope {
    let fetched: Vec<_> = rows
        .iter()
        .filter(|row| row.options_json.is_some())
        .collect();
    if rows.is_empty() || stale {
        return Scope::Full;
    }
    if fetched.is_empty() {
        return Scope::Incremental;
    }
    if fetched
        .iter()
        .any(|row| version_forces_full(&row.adapter_version, version))
    {
        return Scope::Full;
    }
    if fetched
        .iter()
        .any(|row| row.credential_fingerprint != fingerprint)
    {
        return Scope::Full;
    }
    Scope::Incremental
}

/// A blank or write-through sentinel is not an adapter upgrade. Only a stored
/// handshake version that differs from the one just observed forces a full refetch.
fn version_forces_full(stored: &str, handshake: &str) -> bool {
    !stored.is_empty() && stored != "live" && stored != handshake
}

pub fn rows_are_stale(rows: &[CatalogRow], now: DateTime<Utc>) -> bool {
    rows.iter()
        .filter_map(|row| row.fetched_at.as_deref())
        .any(|stamp| {
            DateTime::parse_from_rfc3339(stamp)
                .or_else(|_| DateTime::parse_from_str(stamp, "%Y-%m-%dT%H:%M:%S%.fZ"))
                .ok()
                .is_some_and(|then| now.signed_duration_since(then) > REFRESH_AGE)
        })
}

/// Reconcile one harness against an already-open probe session.
pub async fn reconcile_open<S: ProbeSession>(
    db: &Db,
    harness: &str,
    mut scope: Scope,
    fingerprint: &str,
    session: &mut S,
) -> Result<()> {
    let handshake = session.handshake().clone();
    if handshake.version.is_empty() {
        anyhow::bail!("catalogue probe returned no adapter version");
    }
    let existing = store::list(db, harness).await?;
    if scope == Scope::Incremental
        && existing.iter().any(|row| {
            row.options_json.is_some()
                && version_forces_full(&row.adapter_version, &handshake.version)
        })
    {
        scope = Scope::Full;
    }

    let mut keep = Vec::new();
    for model in &handshake.models {
        store::note_listed(db, harness, &model.id, &model.label).await?;
        keep.push(model.id.clone());
    }
    store::prune(db, harness, &keep).await?;

    if let Some(default_model) = handshake.default_model.clone() {
        if !handshake.default_options.is_empty() {
            let label = handshake
                .models
                .iter()
                .find(|model| model.id == default_model)
                .map(|model| model.label.clone())
                .unwrap_or_else(|| default_model.clone());
            store::write_options(
                db,
                harness,
                &default_model,
                &label,
                &handshake.default_options,
                &handshake.version,
                Some(fingerprint),
            )
            .await?;
        }
    }

    let pending = models_to_fetch(&handshake, &existing, scope, fingerprint);
    for model_id in pending {
        match session.fetch_model(&model_id).await {
            Ok(options) if !options.is_empty() => {
                let label = handshake
                    .models
                    .iter()
                    .find(|model| model.id == model_id)
                    .map(|model| model.label.clone())
                    .unwrap_or_else(|| model_id.clone());
                store::write_options(
                    db,
                    harness,
                    &model_id,
                    &label,
                    &options,
                    &handshake.version,
                    Some(fingerprint),
                )
                .await?;
            }
            Ok(_) => {
                tracing::warn!(
                    harness,
                    model = %model_id,
                    "model option fetch returned no configOptions"
                );
            }
            Err(error) => {
                tracing::warn!(harness, model = %model_id, %error, "model option fetch failed");
            }
        }
    }
    Ok(())
}

fn models_to_fetch(
    handshake: &crate::acp::probe::Handshake,
    existing: &[CatalogRow],
    scope: Scope,
    fingerprint: &str,
) -> Vec<String> {
    handshake
        .models
        .iter()
        // The default model's options came with `session/new` — unless they
        // did not, in which case the model still needs a fetch like any other.
        .filter(|model| {
            !(handshake.default_model.as_deref() == Some(model.id.as_str())
                && !handshake.default_options.is_empty())
        })
        .filter(|model| match scope {
            Scope::Full => true,
            Scope::Incremental => !existing.iter().any(|row| {
                row.model_id == model.id
                    && row.options_json.is_some()
                    && row.credential_fingerprint == fingerprint
            }),
        })
        .map(|model| model.id.clone())
        .collect()
}

pub async fn credential_fingerprint(db: &Db, harness: &str) -> String {
    // A credential rotation is applied by the boot import and by the
    // per-pass list/prune; the payload itself is stripped from the
    // environment before this runs, so it cannot be fingerprinted here.
    let keys: &[&str] = crate::harnesses::for_kind_str(harness)
        .map(|harness| harness.credentials())
        .unwrap_or(&[]);
    let stored = crate::agent_env::pairs(db).await.unwrap_or_default();
    let mut material = String::new();
    for key in keys {
        let from_profile = stored
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.clone());
        let value = from_profile
            .or_else(|| std::env::var(key).ok())
            .unwrap_or_default();
        material.push_str(key);
        material.push('=');
        material.push_str(&hex_sha256(value.as_bytes()));
        material.push(';');
    }
    material
}

fn hex_sha256(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    hex::encode(digest)
}

/// Background catalogue maintenance. Never blocks serving or launch: the
/// caller spawns this and returns.
pub async fn run(db: Db) {
    if disabled() {
        return;
    }
    if FIRST_BOOT_PROBES_DONE.load(Ordering::Acquire) {
        // The first-boot gate already ran this process's boot probes.
    } else if let Err(error) = pass(&db, Trigger::Boot).await {
        tracing::warn!(%error, "catalogue boot reconcile failed");
    }
    loop {
        tokio::time::sleep(Duration::from_secs(24 * 60 * 60)).await;
        if let Err(error) = pass(&db, Trigger::Tick).await {
            tracing::warn!(%error, "catalogue refresh tick failed");
        }
    }
}

/// `LOOM_CATALOG_DISABLED` turns off every catalogue probe. The integration
/// suite sets it so a test server never reaches for the host's real harnesses.
pub(crate) fn disabled() -> bool {
    std::env::var_os("LOOM_CATALOG_DISABLED").is_some_and(|value| !value.is_empty())
}

/// Queue a full catalogue refresh. Returns whether a refresh was started; it
/// is skipped when the catalogue is disabled.
pub fn spawn_refresh(db: Db, harness: Option<String>, trigger: Trigger) -> bool {
    if disabled() {
        return false;
    }
    weaver_core::spawn_boxed(Box::pin(async move {
        let targets = match harness {
            Some(kind) => vec![kind],
            None => installed_harnesses().await,
        };
        for kind in targets {
            if let Err(error) = reconcile_harness(&db, &kind, Some(Scope::Full), trigger).await {
                tracing::warn!(harness = %kind, %error, "catalogue refresh failed");
            }
        }
    }));
    true
}

async fn pass(db: &Db, trigger: Trigger) -> Result<()> {
    for harness in installed_harnesses().await {
        if let Err(error) = reconcile_harness(db, &harness, None, trigger).await {
            tracing::warn!(harness = %harness, %error, "catalogue reconcile failed");
        }
    }
    Ok(())
}

async fn installed_harnesses() -> Vec<String> {
    let mut kinds = Vec::new();
    for kind in crate::agent_kind::BuiltinAgentKind::ALL {
        if crate::agent::builtin_available_kind(kind).await {
            kinds.push(kind.as_str().to_string());
        }
    }
    kinds
}

pub async fn reconcile_harness(
    db: &Db,
    harness: &str,
    forced: Option<Scope>,
    trigger: Trigger,
) -> Result<()> {
    let Some(command) = crate::agent::acp_command_for(db, harness).await else {
        return Ok(());
    };
    let fingerprint = credential_fingerprint(db, harness).await;
    let rows = store::list(db, harness).await?;
    let stale = rows_are_stale(&rows, Utc::now());
    let had_options = rows.iter().any(|row| row.options_json.is_some());
    let preliminary = forced.unwrap_or_else(|| {
        // Version is known only after the handshake; a credential or age
        // mismatch is enough to force a full pass before the session opens.
        let credentials_changed = rows
            .iter()
            .any(|row| row.options_json.is_some() && row.credential_fingerprint != fingerprint);
        if !had_options
            || stale
            || credentials_changed
            || trigger == Trigger::Credential
            || trigger == Trigger::Manual
        {
            Scope::Full
        } else {
            Scope::Incremental
        }
    });

    let env = probe_env(db).await;
    let opened = crate::acp::probe::LiveSession::open(&command, harness, &env).await;
    let mut session = match opened {
        Ok(session) => session,
        Err(error) => {
            if !had_options && trigger == Trigger::Boot {
                spawn_bootstrap(db.clone(), harness.to_string());
            }
            return Err(error).context("opening catalogue probe");
        }
    };
    // The handshake version can still upgrade an incremental pass to full.
    let version = session.handshake().version.clone();
    let scope = match preliminary {
        Scope::Incremental => scope_for(&rows, &version, &fingerprint, false),
        Scope::Full => Scope::Full,
    };
    reconcile_open(db, harness, scope, &fingerprint, &mut session).await?;
    // The pass opened and listed, but nothing fetched an option set — keep
    // retrying in the background rather than waiting for the daily tick.
    if trigger == Trigger::Boot
        && !store::has_fetched_options(db, harness)
            .await
            .unwrap_or(false)
    {
        spawn_bootstrap(db.clone(), harness.to_string());
    }
    Ok(())
}

fn spawn_bootstrap(db: Db, harness: String) {
    weaver_core::spawn_boxed(Box::pin(async move {
        let mut delay = BOOTSTRAP_INITIAL;
        loop {
            tokio::time::sleep(delay).await;
            if store::has_fetched_options(&db, &harness)
                .await
                .unwrap_or(false)
            {
                return;
            }
            match reconcile_harness(&db, &harness, Some(Scope::Full), Trigger::Bootstrap).await {
                Ok(()) => {
                    if store::has_fetched_options(&db, &harness)
                        .await
                        .unwrap_or(false)
                    {
                        return;
                    }
                }
                Err(error) => {
                    tracing::warn!(harness = %harness, %error, "catalogue bootstrap retry failed");
                }
            }
            delay = (delay * 2).min(BOOTSTRAP_CAP);
        }
    }));
}

async fn probe_env(db: &Db) -> Vec<(String, String)> {
    crate::agent_env::pairs(db).await.unwrap_or_default()
}

/// Launch write-through: the live session already holds this model's options.
///
/// Only refreshes a catalogue a probe has already established. A launch on a
/// harness nobody has probed would otherwise make one live model look like the
/// whole catalogue, which retires the static picker and stops bootstrap.
pub async fn write_through(
    db: &Db,
    harness: &str,
    model_id: &str,
    profile: &str,
    options: &[Value],
) {
    if harness.is_empty() || model_id.is_empty() || options.is_empty() {
        return;
    }
    let rows = store::list(db, harness).await.unwrap_or_default();
    if rows.is_empty() {
        return;
    }
    let existing = rows.iter().find(|row| row.model_id == model_id);
    let label = existing
        .map(|row| row.label.clone())
        .filter(|label| !label.is_empty())
        .unwrap_or_else(|| model_id.to_string());
    // Keep the handshake version already stored. Stamping a sentinel here
    // makes the next boot treat every row as an adapter upgrade and refetch.
    let version = existing
        .map(|row| row.adapter_version.as_str())
        .filter(|version| !version.is_empty() && *version != "live")
        .or_else(|| {
            rows.iter()
                .map(|row| row.adapter_version.as_str())
                .find(|version| !version.is_empty() && *version != "live")
        })
        .unwrap_or("");
    // A launch is not a credential refresh. Keep the fingerprint the probe
    // stored, including a sibling's when this model is new to the catalogue.
    // The probe runs with the default profile's credentials, so a session on
    // another profile cannot attest that fingerprint — leave it as stored.
    let fingerprint = if profile == crate::agent_kind::DEFAULT_PROFILE {
        existing
            .map(|row| row.credential_fingerprint.clone())
            .filter(|fingerprint| !fingerprint.is_empty())
            .or_else(|| {
                rows.iter()
                    .find(|row| !row.credential_fingerprint.is_empty())
                    .map(|row| row.credential_fingerprint.clone())
            })
    } else {
        None
    };
    if let Err(error) = store::write_options(
        db,
        harness,
        model_id,
        &label,
        options,
        version,
        fingerprint.as_deref(),
    )
    .await
    {
        tracing::warn!(harness, model = %model_id, %error, "catalogue write-through failed");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::acp::probe::{Handshake, ListedModel, ScriptedSession};
    use serde_json::json;
    use std::collections::HashMap;

    /// Save each named variable's previous value, apply the test's override
    /// (`None` removes it), and restore everything on drop — serial tests
    /// mutate process state.
    struct TestEnv {
        previous: Vec<(&'static str, Option<std::ffi::OsString>)>,
    }

    impl TestEnv {
        fn set(overrides: &[(&'static str, Option<&str>)]) -> Self {
            let mut previous = Vec::new();
            for (name, value) in overrides {
                previous.push((*name, std::env::var_os(name)));
                match value {
                    Some(value) => std::env::set_var(name, value),
                    None => std::env::remove_var(name),
                }
            }
            Self { previous }
        }
    }

    impl Drop for TestEnv {
        fn drop(&mut self) {
            for (name, value) in self.previous.drain(..) {
                match value {
                    Some(value) => std::env::set_var(name, value),
                    None => std::env::remove_var(name),
                }
            }
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn the_gate_stays_off_when_the_catalogue_is_disabled() {
        let db = crate::db::connect_in_memory().await.unwrap();
        let previous = std::env::var_os("LOOM_CATALOG_DISABLED");
        std::env::set_var("LOOM_CATALOG_DISABLED", "1");
        assert!(!first_boot_gate(&db, None).await);
        match previous {
            Some(value) => std::env::set_var("LOOM_CATALOG_DISABLED", value),
            None => std::env::remove_var("LOOM_CATALOG_DISABLED"),
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn the_gate_yields_to_an_existing_catalogue() {
        reset_first_boot_gate_for_test();
        let db = crate::db::connect_in_memory().await.unwrap();
        let previous = std::env::var_os("LOOM_CATALOG_DISABLED");
        std::env::remove_var("LOOM_CATALOG_DISABLED");
        // Any stored row means a normal restart, not a first boot: the gate
        // must return without probing anything. The harness set is injected
        // so the row check actually runs, whatever is installed on the host.
        store::note_listed(&db, "claude", "some-model", "Some model")
            .await
            .unwrap();
        assert!(
            !first_boot_gate_with(&db, vec!["claude".to_string()], Duration::from_secs(5)).await
        );
        assert!(
            !FIRST_BOOT_PROBES_DONE.load(Ordering::Acquire),
            "the gate must not mark the boot pass done when it yielded"
        );
        match previous {
            Some(value) => std::env::set_var("LOOM_CATALOG_DISABLED", value),
            None => std::env::remove_var("LOOM_CATALOG_DISABLED"),
        }
    }

    /// The gate's probes are real catalogue probes: they run against whatever
    /// adapter command the harness resolves, so point claude's adapter at a
    /// command that dies instantly and assert the gate still runs, drains,
    /// and marks the boot pass done for an empty catalogue.
    #[tokio::test]
    #[serial_test::serial]
    async fn the_gate_probes_an_empty_catalogue_and_marks_the_boot_pass_done() {
        reset_first_boot_gate_for_test();
        let db = crate::db::connect_in_memory().await.unwrap();
        let _env = TestEnv::set(&[
            ("LOOM_CATALOG_DISABLED", None),
            ("WEAVER_CLAUDE_ACP_CMD", Some("false")),
            ("LOOM_ACP_REQUEST_TIMEOUT_MS", Some("500")),
        ]);
        assert!(
            first_boot_gate_with(&db, vec!["claude".to_string()], Duration::from_secs(5)).await
        );
        assert!(
            FIRST_BOOT_PROBES_DONE.load(Ordering::Acquire),
            "a gate that ran its probes marks the boot pass done"
        );
    }

    /// The 60-second cap is an overall budget, not a probe lifetime: a probe
    /// that outlives it must not stop — the gate falls through, the port
    /// opens, and the probe finishes in the background.
    #[tokio::test]
    #[serial_test::serial]
    async fn the_gate_falls_through_its_cap_and_leaves_the_probe_running() {
        reset_first_boot_gate_for_test();
        let db = crate::db::connect_in_memory().await.unwrap();
        let _env = TestEnv::set(&[
            ("LOOM_CATALOG_DISABLED", None),
            // An adapter that never speaks: the probe outlives any small cap.
            ("WEAVER_CLAUDE_ACP_CMD", Some("sleep 30")),
            ("LOOM_ACP_REQUEST_TIMEOUT_MS", Some("500")),
        ]);
        let start = std::time::Instant::now();
        assert!(
            first_boot_gate_with(&db, vec!["claude".to_string()], Duration::from_millis(150)).await
        );
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "the cap bounds the gate's wait, not the probe's lifetime"
        );
        assert!(
            FIRST_BOOT_PROBES_DONE.load(Ordering::Acquire),
            "a gate that fell through still marks the boot pass done"
        );
    }

    fn fetched(version: &str) -> store::CatalogRow {
        store::CatalogRow {
            model_id: "alpha".into(),
            label: "alpha".into(),
            options_json: Some("[]".into()),
            adapter_version: version.into(),
            credential_fingerprint: "fp".into(),
            fetched_at: Some("2026-01-01T00:00:00Z".into()),
        }
    }

    #[test]
    fn a_write_through_sentinel_stays_on_the_incremental_path() {
        assert_eq!(
            scope_for(&[fetched("live")], "1.2.3", "fp", false),
            Scope::Incremental
        );
        assert_eq!(
            scope_for(&[fetched("1.2.3")], "1.2.3", "fp", false),
            Scope::Incremental
        );
        assert_eq!(
            scope_for(&[fetched("1.0.0")], "1.2.3", "fp", false),
            Scope::Full
        );
    }

    fn model(id: &str) -> ListedModel {
        ListedModel {
            id: id.to_string(),
            label: id.to_string(),
        }
    }

    fn handshake(default_options: Value) -> Handshake {
        Handshake {
            version: "1".into(),
            models: vec![model("alpha"), model("beta"), model("gamma")],
            default_model: Some("alpha".into()),
            default_options: default_options.as_array().cloned().unwrap(),
            model_config_id: "model".into(),
        }
    }

    fn options_for(model_id: &str) -> Vec<Value> {
        vec![json!({
            "id": "model",
            "category": "model",
            "currentValue": model_id,
            "options": [{"value": model_id, "name": model_id}]
        })]
    }

    #[tokio::test]
    async fn full_reconcile_writes_each_model_and_prunes() {
        let db = crate::db::connect_in_memory().await.unwrap();
        store::note_listed(&db, "claude", "gone", "Gone")
            .await
            .unwrap();
        let mut session = ScriptedSession {
            handshake: handshake(json!([{
                "id": "model", "category": "model", "currentValue": "alpha"
            }])),
            fetched: HashMap::from([
                ("beta".into(), Ok(options_for("beta"))),
                ("gamma".into(), Ok(options_for("gamma"))),
            ]),
        };
        reconcile_open(&db, "claude", Scope::Full, "fp", &mut session)
            .await
            .unwrap();
        let rows = store::list(&db, "claude").await.unwrap();
        let ids: Vec<_> = rows.iter().map(|row| row.model_id.as_str()).collect();
        assert_eq!(ids, ["alpha", "beta", "gamma"]);
        assert!(rows.iter().all(|row| row.options_json.is_some()));
        assert!(rows.iter().all(|row| row.credential_fingerprint == "fp"));
    }

    #[tokio::test]
    async fn partial_failure_keeps_progress_and_incremental_resumes() {
        let db = crate::db::connect_in_memory().await.unwrap();
        let mut first = ScriptedSession {
            handshake: handshake(json!([{"id":"model","category":"model","currentValue":"alpha"}])),
            fetched: HashMap::from([
                ("beta".into(), Ok(options_for("beta"))),
                ("gamma".into(), Err("internal error".into())),
            ]),
        };
        reconcile_open(&db, "cursor-agent", Scope::Full, "fp", &mut first)
            .await
            .unwrap();
        let rows = store::list(&db, "cursor-agent").await.unwrap();
        assert!(rows
            .iter()
            .any(|row| row.model_id == "gamma" && row.options_json.is_none()));
        assert!(rows
            .iter()
            .any(|row| row.model_id == "beta" && row.options_json.is_some()));

        let mut second = ScriptedSession {
            handshake: handshake(json!([{"id":"model","category":"model","currentValue":"alpha"}])),
            fetched: HashMap::from([("gamma".into(), Ok(options_for("gamma")))]),
        };
        reconcile_open(&db, "cursor-agent", Scope::Incremental, "fp", &mut second)
            .await
            .unwrap();
        let rows = store::list(&db, "cursor-agent").await.unwrap();
        assert!(rows.iter().all(|row| row.options_json.is_some()));
    }

    #[test]
    fn staleness_is_per_row_age() {
        let fresh = CatalogRow {
            model_id: "a".into(),
            label: "A".into(),
            options_json: Some("[]".into()),
            adapter_version: "1".into(),
            credential_fingerprint: "fp".into(),
            fetched_at: Some(Utc::now().to_rfc3339()),
        };
        let now = Utc::now();
        assert!(!rows_are_stale(std::slice::from_ref(&fresh), now));
        let old = CatalogRow {
            fetched_at: Some("2020-01-01T00:00:00.000Z".into()),
            ..fresh
        };
        assert!(rows_are_stale(&[old], now));
    }

    #[tokio::test]
    async fn a_full_refresh_does_not_rewrite_a_saved_profile_model() {
        let db = crate::db::connect_in_memory().await.unwrap();
        sqlx::query(
            "UPDATE profiles SET agent_kind = 'cursor-agent', model = 'claude-opus-4-8', revision = 3 WHERE name = 'default'",
        )
        .execute(&db)
        .await
        .unwrap();
        let mut session = ScriptedSession {
            handshake: Handshake {
                version: "1".into(),
                models: vec![model("claude-opus-5-5"), model("claude-sonnet-5-5")],
                default_model: Some("claude-opus-5-5".into()),
                default_options: options_for("claude-opus-5-5"),
                model_config_id: "model".into(),
            },
            fetched: HashMap::from([(
                "claude-sonnet-5-5".into(),
                Ok(options_for("claude-sonnet-5-5")),
            )]),
        };
        reconcile_open(&db, "cursor-agent", Scope::Full, "fp", &mut session)
            .await
            .unwrap();
        let (model, revision): (String, i64) =
            sqlx::query_as("SELECT model, revision FROM profiles WHERE name = 'default'")
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(model, "claude-opus-4-8");
        assert_eq!(revision, 3);
    }

    #[tokio::test]
    async fn a_failed_fetch_keeps_the_previous_credential_fingerprint() {
        let db = crate::db::connect_in_memory().await.unwrap();
        let mut first = ScriptedSession {
            handshake: handshake(json!([{
                "id": "model", "category": "model", "currentValue": "alpha"
            }])),
            fetched: HashMap::from([
                ("beta".into(), Ok(options_for("beta"))),
                ("gamma".into(), Ok(options_for("gamma"))),
            ]),
        };
        reconcile_open(&db, "claude", Scope::Full, "old", &mut first)
            .await
            .unwrap();
        let before = store::list(&db, "claude").await.unwrap();
        let gamma_before = before
            .iter()
            .find(|row| row.model_id == "gamma")
            .unwrap()
            .options_json
            .clone();

        let mut rotated = ScriptedSession {
            handshake: handshake(json!([{
                "id": "model", "category": "model", "currentValue": "alpha"
            }])),
            fetched: HashMap::from([
                ("beta".into(), Ok(options_for("beta-new"))),
                (
                    "gamma".into(),
                    Err("provider rejected the new credential".into()),
                ),
            ]),
        };
        reconcile_open(&db, "claude", Scope::Full, "new", &mut rotated)
            .await
            .unwrap();
        let rows = store::list(&db, "claude").await.unwrap();
        let gamma = rows.iter().find(|row| row.model_id == "gamma").unwrap();
        let beta = rows.iter().find(|row| row.model_id == "beta").unwrap();
        assert_eq!(gamma.credential_fingerprint, "old");
        assert_eq!(gamma.options_json, gamma_before);
        assert_eq!(beta.credential_fingerprint, "new");
        assert_eq!(
            scope_for(&rows, "1", "new", false),
            Scope::Full,
            "the stale fingerprint has to force another pass"
        );

        let mut retry = ScriptedSession {
            handshake: handshake(json!([{
                "id": "model", "category": "model", "currentValue": "alpha"
            }])),
            fetched: HashMap::from([("gamma".into(), Ok(options_for("gamma-new")))]),
        };
        reconcile_open(&db, "claude", Scope::Incremental, "new", &mut retry)
            .await
            .unwrap();
        let rows = store::list(&db, "claude").await.unwrap();
        let gamma = rows.iter().find(|row| row.model_id == "gamma").unwrap();
        assert_eq!(gamma.credential_fingerprint, "new");
        assert!(gamma.options_json.as_deref().unwrap().contains("gamma-new"));
        assert!(rows
            .iter()
            .find(|row| row.model_id == "beta")
            .unwrap()
            .options_json
            .as_deref()
            .unwrap()
            .contains("beta-new"));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn opencode_credential_fingerprint_tracks_the_config_variable() {
        let db = crate::db::connect_in_memory().await.unwrap();
        let previous = std::env::var_os("OPENCODE_CONFIG_CONTENT");
        std::env::remove_var("OPENCODE_CONFIG_CONTENT");
        let without = credential_fingerprint(&db, "opencode").await;
        crate::agent_env::set(&db, "OPENCODE_CONFIG_CONTENT", "{\"provider\":{}}")
            .await
            .unwrap();
        let with = credential_fingerprint(&db, "opencode").await;
        assert_ne!(
            without, with,
            "a stored config change must rotate the fingerprint"
        );
        match previous {
            Some(value) => std::env::set_var("OPENCODE_CONFIG_CONTENT", value),
            None => std::env::remove_var("OPENCODE_CONFIG_CONTENT"),
        }
    }

    #[tokio::test]
    async fn an_incremental_pass_does_not_rewrite_a_saved_model() {
        let db = crate::db::connect_in_memory().await.unwrap();
        sqlx::query(
            "UPDATE profiles SET agent_kind = 'cursor-agent', model = 'claude-opus-4-8', revision = 3 WHERE name = 'default'",
        )
        .execute(&db)
        .await
        .unwrap();
        let mut session = ScriptedSession {
            handshake: Handshake {
                version: "1".into(),
                models: vec![model("claude-opus-5-5"), model("claude-sonnet-5-5")],
                default_model: Some("claude-opus-5-5".into()),
                default_options: options_for("claude-opus-5-5"),
                model_config_id: "model".into(),
            },
            fetched: HashMap::new(),
        };
        reconcile_open(&db, "cursor-agent", Scope::Incremental, "fp", &mut session)
            .await
            .unwrap();
        let (model, revision): (String, i64) =
            sqlx::query_as("SELECT model, revision FROM profiles WHERE name = 'default'")
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(model, "claude-opus-4-8");
        assert_eq!(revision, 3);
    }

    #[tokio::test]
    async fn an_empty_option_fetch_keeps_the_stored_options() {
        let db = crate::db::connect_in_memory().await.unwrap();
        let mut first = ScriptedSession {
            handshake: handshake(json!([{
                "id": "model", "category": "model", "currentValue": "alpha"
            }])),
            fetched: HashMap::from([
                ("beta".into(), Ok(options_for("beta"))),
                ("gamma".into(), Ok(options_for("gamma"))),
            ]),
        };
        reconcile_open(&db, "claude", Scope::Full, "fp", &mut first)
            .await
            .unwrap();
        let before = store::list(&db, "claude").await.unwrap();
        let beta_before = before
            .iter()
            .find(|row| row.model_id == "beta")
            .unwrap()
            .options_json
            .clone();

        let mut second = ScriptedSession {
            handshake: handshake(json!([{
                "id": "model", "category": "model", "currentValue": "alpha"
            }])),
            fetched: HashMap::from([("beta".into(), Ok(vec![])), ("gamma".into(), Ok(vec![]))]),
        };
        reconcile_open(&db, "claude", Scope::Full, "fp", &mut second)
            .await
            .unwrap();
        let rows = store::list(&db, "claude").await.unwrap();
        let beta = rows.iter().find(|row| row.model_id == "beta").unwrap();
        assert_eq!(beta.options_json, beta_before);
    }
}
