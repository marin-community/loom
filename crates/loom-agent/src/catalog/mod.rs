//! The uniform ACP model catalogue: one store, one probe, one reconcile.

mod provision;
mod reconcile;
pub mod selectors;
mod store;
mod succession;

pub use provision::CREDENTIALS_ENV;
pub use reconcile::{spawn_refresh, write_through, Trigger};
pub use selectors::{normalize, NormalizedSelectors};
pub(crate) use succession::successor;

use crate::agent::AgentChoice;
use crate::db::Db;
use anyhow::Result;
use std::collections::HashSet;
use std::sync::{Arc, Mutex};

/// Tracks finished boot probes because options may be stored before the pass returns.
#[derive(Default)]
pub struct InitialProbeReadiness {
    completed: Mutex<HashSet<String>>,
}

impl InitialProbeReadiness {
    fn mark_complete(&self, harness: &str) {
        self.completed.lock().unwrap().insert(harness.to_string());
    }

    fn is_complete(&self, harness: &str) -> bool {
        self.completed.lock().unwrap().contains(harness)
    }

    pub fn remaining(&self, pending: &[String]) -> Vec<String> {
        let completed = self.completed.lock().unwrap();
        pending
            .iter()
            .filter(|harness| !completed.contains(*harness))
            .cloned()
            .collect()
    }
}

/// The model ids a probe has stored for `harness`. Empty when the harness has
/// no catalogue yet.
pub async fn stored_models(db: &Db, harness: &str) -> Result<Vec<String>> {
    Ok(store::list(db, harness)
        .await?
        .into_iter()
        .map(|row| row.model_id)
        .collect())
}

/// The model a profile-saved id should launch as. When the catalogue lists
/// this harness and that id is gone, this is the newest listed id in the same
/// family. An empty catalogue leaves the id as given. Call this only for a
/// model saved on the profile.
pub async fn model_successor(db: &Db, harness: &str, model: &str) -> String {
    if model.is_empty() {
        return String::new();
    }
    let Ok(rows) = store::list(db, harness).await else {
        return model.to_string();
    };
    if rows.is_empty() {
        return model.to_string();
    }
    let listed: Vec<&str> = rows.iter().map(|row| row.model_id.as_str()).collect();
    successor(model, &listed).unwrap_or_else(|| model.to_string())
}

/// Materialize a builtin's stored catalogue into picker choices.
pub async fn apply_stored(
    db: &Db,
    kind: &str,
    models: &mut Vec<AgentChoice>,
    efforts: &mut Vec<AgentChoice>,
) {
    let Ok(rows) = store::list(db, kind).await else {
        return;
    };
    efforts.clear();
    *models = rows
        .into_iter()
        .map(|row| {
            let normalized = row
                .options()
                .map(|options| normalize(&options))
                .unwrap_or_default();
            let label = if row.label.is_empty() {
                row.model_id.clone()
            } else {
                row.label.clone()
            };
            AgentChoice {
                id: row.model_id,
                label,
                efforts: normalized
                    .effort
                    .into_iter()
                    .map(|choice| AgentChoice::leaf(choice.id, choice.label))
                    .collect(),
                fast: normalized
                    .fast
                    .into_iter()
                    .map(|choice| AgentChoice::leaf(choice.id, choice.label))
                    .collect(),
            }
        })
        .collect();
}

pub async fn run(
    db: Db,
    opencode_credentials: Option<String>,
    readiness: Option<Arc<InitialProbeReadiness>>,
) {
    reconcile::run(db, opencode_credentials, readiness).await;
}

/// Installed harnesses without options for every listed model need an initial
/// probe before the HTTP server starts serving model pickers.
pub async fn first_boot_pending(db: &Db) -> Vec<String> {
    if reconcile::disabled() {
        return Vec::new();
    }
    let mut pending = Vec::new();
    for harness in reconcile::installed_harnesses().await {
        match store::has_complete_options(db, &harness).await {
            Ok(true) => {}
            Ok(false) => pending.push(harness),
            Err(error) => {
                tracing::warn!(%harness, %error, "catalogue readiness check failed");
                pending.push(harness);
            }
        }
    }
    pending
}

/// Wait for all initial harnesses to finish a probe with every model option set.
/// A caller may stop waiting while the independently spawned task keeps probing.
pub async fn wait_for_initial_catalogue(readiness: &InitialProbeReadiness, pending: &[String]) {
    let mut tick = tokio::time::interval(std::time::Duration::from_millis(200));
    while !readiness.remaining(pending).is_empty() {
        tick.tick().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn initial_gate_waits_for_the_probe_pass_after_options_are_stored() {
        let db = crate::db::connect_in_memory().await.unwrap();
        store::note_listed(&db, "codex", "fast", "Fast")
            .await
            .unwrap();
        store::write_options(
            &db,
            "codex",
            "fast",
            "Fast",
            &[serde_json::json!({ "id": "model" })],
            "1",
            None,
        )
        .await
        .unwrap();
        assert!(store::has_complete_options(&db, "codex").await.unwrap());

        let readiness = InitialProbeReadiness::default();
        let pending = vec!["codex".to_string()];
        assert!(tokio::time::timeout(
            std::time::Duration::from_millis(250),
            wait_for_initial_catalogue(&readiness, &pending),
        )
        .await
        .is_err());
        readiness.mark_complete("codex");
        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            wait_for_initial_catalogue(&readiness, &pending),
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn a_saved_model_follows_a_listed_sibling() {
        let db = crate::db::connect_in_memory().await.unwrap();
        sqlx::query(
            "INSERT INTO harness_model_catalog (harness, model_id, label) VALUES
             ('claude', 'claude-opus-5-5', 'Opus 5.5'),
             ('claude', 'claude-sonnet-5-5', 'Sonnet 5.5')",
        )
        .execute(&db)
        .await
        .unwrap();
        // The saved id is gone; the newest listed id in its family takes over.
        assert_eq!(
            model_successor(&db, "claude", "claude-opus-4-8").await,
            "claude-opus-5-5"
        );
        // Still listed, so nothing to follow.
        assert_eq!(
            model_successor(&db, "claude", "claude-opus-5-5").await,
            "claude-opus-5-5"
        );
        // No rows at all, so the saved id is left alone.
        assert_eq!(model_successor(&db, "codex", "gpt-5.4").await, "gpt-5.4");
    }

    #[tokio::test]
    async fn an_empty_store_has_no_picker_choices() {
        let db = crate::db::connect_in_memory().await.unwrap();
        let mut models = Vec::new();
        let mut efforts = Vec::new();
        apply_stored(&db, "codex", &mut models, &mut efforts).await;
        assert!(models.is_empty());
        assert!(efforts.is_empty());
    }

    #[tokio::test]
    async fn a_launch_does_not_invent_a_catalogue() {
        let db = crate::db::connect_in_memory().await.unwrap();
        let options = serde_json::json!([
            { "id": "model", "category": "model", "currentValue": "gpt-5.5" }
        ]);
        write_through(
            &db,
            "codex",
            "gpt-5.5",
            crate::agent_kind::DEFAULT_PROFILE,
            options.as_array().unwrap(),
        )
        .await;
        assert!(store::list(&db, "codex").await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_probed_catalogue_supplies_picker_choices() {
        let db = crate::db::connect_in_memory().await.unwrap();
        sqlx::query(
            "INSERT INTO harness_model_catalog
                (harness, model_id, label, options_json, adapter_version, fetched_at)
             VALUES ('codex', 'gpt-5.6', 'GPT-5.6', ?, '1', '2026-01-01T00:00:00Z')",
        )
        .bind(
            serde_json::json!([
                { "id": "model", "category": "model", "options": [
                    { "value": "gpt-5.6", "name": "GPT-5.6" }
                ] },
                { "id": "reasoning", "category": "thought_level", "options": [
                    { "value": "high", "name": "High" }
                ] }
            ])
            .to_string(),
        )
        .execute(&db)
        .await
        .unwrap();

        let mut models = Vec::new();
        let mut efforts = Vec::new();
        apply_stored(&db, "codex", &mut models, &mut efforts).await;
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].id, "gpt-5.6");
        assert_eq!(models[0].efforts[0].id, "high");
        // The stored per-model efforts do not create a global effort list.
        assert!(efforts.is_empty());

        write_through(
            &db,
            "codex",
            "gpt-5.6",
            crate::agent_kind::DEFAULT_PROFILE,
            serde_json::json!([
                { "id": "model", "category": "model", "currentValue": "gpt-5.6" }
            ])
            .as_array()
            .unwrap(),
        )
        .await;
        let rows = store::list(&db, "codex").await.unwrap();
        assert_eq!(rows.len(), 1);
        assert!(rows[0].options_json.is_some());
    }
}
