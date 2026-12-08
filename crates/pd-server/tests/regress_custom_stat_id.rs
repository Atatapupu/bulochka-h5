//! Saving a custom stat must never shadow one of the public built-in stats (`CORE_BUILTIN_STAT_IDS`).

use axum::extract::State;
use axum::Json;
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
        "pd_regress_custom_stat_id_{tag}_{}",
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

fn req(stat_id: &str) -> UpsertCustomStatRequest {
    serde_json::from_value(serde_json::json!({
        "stat_id": stat_id,
        "name": "Mine",
        "kind": "plain",
        "plain": {
            "id": stat_id,
            "scope": "Flop",
            "positions": ["BTN"],
            "is_pfa": true,
            "action_kinds": ["bet"]
        }
    }))
    .unwrap()
}

// A public built-in id in any letter case is rejected with 400 and nothing is stored.
#[tokio::test(flavor = "multi_thread")]
async fn custom_stat_with_core_builtin_id_is_rejected_case_insensitively() {
    let (state, _tmp) = new_state("reject");
    assert!(state.default_registry.get("VPIP").is_some());
    for id in ["VPIP", "vpip", "Pfr", "rfi_ep1", "rfi_ep2", "Ev_Bb_Per_100"] {
        assert!(pd_stats::is_core_builtin_stat_id(id), "{id} is expected to be a core id");
        let res = upsert_custom_stat(State(state.clone()), Json(req(id))).await;
        let err = match res {
            Ok(_) => panic!("custom stat '{id}' must be rejected: it shadows a built-in"),
            Err(e) => e,
        };
        assert_eq!(err.status.as_u16(), 400, "id {id}");
    }
    let list = list_custom_stats(State(state.clone())).await.ok().unwrap();
    assert!(list.0.stats.is_empty(), "rejected stats must not be stored");
    assert!(!state.build_registry_with_custom_stats().get("vpip").map_or(false, |d| {
        matches!(d, pd_stats::StatDef::Plain(p) if p.group == "Custom")
    }));
}

// Updating an existing custom stat under its own id keeps working.
#[tokio::test(flavor = "multi_thread")]
async fn custom_stat_can_be_updated_under_its_own_id() {
    let (state, _tmp) = new_state("update");
    for _ in 0..2 {
        let res = upsert_custom_stat(State(state.clone()), Json(req("MY_BTN_CBET"))).await;
        assert!(res.is_ok(), "own-id save must succeed");
    }
    let list = list_custom_stats(State(state.clone())).await.ok().unwrap();
    assert_eq!(list.0.stats.len(), 1);
}
