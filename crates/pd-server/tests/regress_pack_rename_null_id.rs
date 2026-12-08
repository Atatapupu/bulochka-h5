//! Config pack import with the `rename` policy must reuse identical expression custom stats.

use axum::extract::State;
use axum::Json;
use pd_server::handlers_db::{import_config_pack, ImportConfigRequest};
use pd_server::handlers_stats::{list_custom_stats, upsert_custom_stat, UpsertCustomStatRequest};
use pd_server::state::{AppState, ServerConfig};
use std::path::PathBuf;
use std::sync::Arc;

struct TempDir(PathBuf);
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn new_state(tag: &str) -> (Arc<AppState>, TempDir) {
    let dir = std::env::temp_dir().join(format!(
        "pd_regress_pack_rename_null_id_{tag}_{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let cfg = ServerConfig {
        host: "127.0.0.1".into(),
        port: 0,
        initial_db: None,
        ui_dist_dir: None,
        ..Default::default()
    };
    let state = AppState::new_with_config_path(cfg, dir.join("config.sqlite")).unwrap();
    (state, TempDir(dir))
}

async fn add_expr(state: &Arc<AppState>, id: &str, formula: &str) {
    let req: UpsertCustomStatRequest = serde_json::from_value(serde_json::json!({
        "stat_id": id,
        "name": id,
        "kind": "expression",
        "group": "Custom",
        "expression": { "formula": formula }
    }))
    .unwrap();
    let _ = upsert_custom_stat(State(state.clone()), Json(req)).await.unwrap();
}

// Stat Builder stores expression.id as null; the pack carries the spec as stored.
fn pack_entry(id: &str, formula: &str) -> serde_json::Value {
    let spec = serde_json::json!({
        "kind": "expression",
        "plain": null,
        "expression": { "id": null, "formula": formula }
    });
    serde_json::json!({
        "stat_id": id,
        "name": id,
        "category": "Custom",
        "spec_json": spec.to_string()
    })
}

fn import_req(entries: Vec<serde_json::Value>, dry_run: bool) -> ImportConfigRequest {
    serde_json::from_value(serde_json::json!({
        "pack": {
            "format": "hand2note5-pack-v1",
            "exported_at": 0,
            "popups": [],
            "custom_stats": entries,
            "research_presets": [],
            "aliases": []
        },
        "import_popups": false,
        "import_custom_stats": true,
        "import_sizing_buckets": false,
        "import_research_presets": false,
        "import_aliases": false,
        "popup_conflict_policy": "rename",
        "dry_run": dry_run
    }))
    .unwrap()
}

async fn stat_ids(state: &Arc<AppState>) -> Vec<String> {
    let mut ids: Vec<String> = list_custom_stats(State(state.clone()))
        .await
        .unwrap()
        .0
        .stats
        .into_iter()
        .map(|s| s.stat_id)
        .collect();
    ids.sort();
    ids
}

// UIP-101: an identical expression stat is reused by rename, not cloned as X_2.
#[tokio::test(flavor = "multi_thread")]
async fn rename_import_reuses_identical_expression_stat() {
    let (state, _tmp) = new_state("same");
    add_expr(&state, "NEG05", "0 - 0.5").await;
    let entries = vec![pack_entry("NEG05", "0 - 0.5")];

    let dry = import_config_pack(State(state.clone()), Json(import_req(entries.clone(), true)))
        .await
        .unwrap()
        .0;
    assert_eq!(dry.total_conflicts, 0);

    let resp = import_config_pack(State(state.clone()), Json(import_req(entries, false)))
        .await
        .unwrap()
        .0;
    assert!(resp.custom_stats_remapped.is_empty(), "{:?}", resp.custom_stats_remapped);
    assert_eq!(stat_ids(&state).await, vec!["NEG05".to_string()]);
}

// UIP-101: a genuinely different stat with the same id is still renamed.
#[tokio::test(flavor = "multi_thread")]
async fn rename_import_still_renames_different_expression_stat() {
    let (state, _tmp) = new_state("diff");
    add_expr(&state, "NEG05", "0 - 0.5").await;
    let entries = vec![pack_entry("NEG05", "0 - 0.7")];
    let resp = import_config_pack(State(state.clone()), Json(import_req(entries, false)))
        .await
        .unwrap()
        .0;
    assert_eq!(resp.custom_stats_remapped.get("NEG05").map(String::as_str), Some("NEG05_2"));
    assert_eq!(stat_ids(&state).await, vec!["NEG05".to_string(), "NEG05_2".to_string()]);
}

// UIP-101: importing the same pack twice with rename does not grow the stat list.
#[tokio::test(flavor = "multi_thread")]
async fn rename_import_twice_is_idempotent() {
    let (state, _tmp) = new_state("twice");
    let entries = vec![pack_entry("POS25", "2.5"), pack_entry("NEG25", "0 - 2.5")];
    for _ in 0..2 {
        let _ = import_config_pack(State(state.clone()), Json(import_req(entries.clone(), false)))
            .await
            .unwrap();
    }
    assert_eq!(stat_ids(&state).await, vec!["NEG25".to_string(), "POS25".to_string()]);
}
