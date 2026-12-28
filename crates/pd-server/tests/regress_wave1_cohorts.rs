use axum::extract::{Query, State};
#[cfg(feature = "cloud")]
use axum::http::StatusCode;
use axum::Json;
use pd_model::canonicalize_and_verify;
use pd_parsers::parse_hand_auto;
use pd_server::handlers_players::{
    batch_delete_cohorts, batch_move_cohorts_folder, create_cohort, list_cohorts,
    BatchDeleteCohortsRequest, BatchMoveCohortsFolderRequest, CreateCohortRequest, ListCohortsQuery,
};
use pd_server::handlers_research::{
    create_research_folder, delete_research_folder, list_research_folders, rename_research_folder,
    CreateFolderRequest, DeleteFolderRequest, FolderScopeQuery, RenameFolderRequest,
};
use pd_server::handlers_stats::{upsert_custom_stat, UpsertCustomStatRequest};
use pd_server::state::{AppState, ServerConfig};
#[cfg(feature = "cloud")]
use pd_server::updater::launch_installer;
use std::path::PathBuf;
#[cfg(feature = "cloud")]
use std::sync::atomic::Ordering;
use std::sync::Arc;

struct TempDir(PathBuf);
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn setup_nlh_state(tag: &str) -> (Arc<AppState>, TempDir) {
    let dir = std::env::temp_dir().join(format!(
        "pd_server_regress_wave1_cohorts_{tag}_{}",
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
    let db_path = dir.join("test.pddb");
    let (_p, db_arc) = state.open_or_create_db(&db_path, true, true).unwrap();

    let hh = "\
PokerStars Hand #1001: Hold'em No Limit ($0.50/$1.00 USD) - 2026/12/01 10:00:00 UTC
Table 'T1' 6-max Seat #1 is the button
Seat 1: Alpha ($100.00 in chips)
Seat 2: Bravo ($100.00 in chips)
Alpha: posts small blind $0.50
Bravo: posts big blind $1.00
*** HOLE CARDS ***
Dealt to Alpha [As Kd]
Alpha: raises $2.00 to $2.50
Bravo: folds
Uncalled bet ($1.50) returned to Alpha
Alpha collected $2.00 from pot
*** SUMMARY ***
Total pot $2.00 | Rake $0

PokerStars Hand #1002: Hold'em No Limit ($0.50/$1.00 USD) - 2026/12/01 10:01:00 UTC
Table 'T1' 6-max Seat #2 is the button
Seat 1: Alpha ($100.00 in chips)
Seat 2: Bravo ($100.00 in chips)
Bravo: posts small blind $0.50
Alpha: posts big blind $1.00
*** HOLE CARDS ***
Dealt to Bravo [Qc Jh]
Bravo: folds
Uncalled bet ($0.50) returned to Alpha
Alpha collected $1.00 from pot
*** SUMMARY ***
Total pot $1.00 | Rake $0
";
    let hands: Vec<_> = hh
        .split("\n\n")
        .enumerate()
        .map(|(i, raw_s)| {
            let mut ch = canonicalize_and_verify(
                parse_hand_auto(raw_s).unwrap(),
                (i + 1) as u64,
                1,
            )
            .unwrap();
            pd_equity::classify::enrich_hand(&mut ch);
            ch
        })
        .collect();
    {
        let mut db = db_arc.write().unwrap();
        db.ingest_hands("sample.txt", hands, vec![]).unwrap();
    }
    (state, TempDir(dir))
}

#[tokio::test]
async fn by_player_selection_keeps_labels_order_and_stats() {
    use pd_server::handlers_stats::{stats_by_player, StatsByPlayerRequest};

    let (state, _tmp) = setup_nlh_state("by_player_selection");
    for stat_ids in [vec!["HANDS", "BB_PER_100"], vec!["HANDS", "VPIP"]] {
        let request = |player_ids| StatsByPlayerRequest {
            popup_id: None,
            stat_ids: stat_ids.iter().map(|s| s.to_string()).collect(),
            min_hands: Some(2),
            player_ids,
            filter: None,
            limit: None,
            offset: None,
        };
        let all = stats_by_player(State(state.clone()), Json(request(None))).await.unwrap().0;
        assert_eq!(all.players.len(), 2);
        let a = &all.players[0];
        let b = &all.players[1];
        assert_eq!((a.hands, b.hands), (2, 2));
        assert!(a.player_id < b.player_id);
        assert_eq!((a.name.as_str(), b.name.as_str()), ("Alpha", "Bravo"));
        let ids = vec![b.player_id, 999_999, a.player_id, b.player_id];
        let selected = stats_by_player(State(state.clone()), Json(request(Some(ids))))
            .await
            .unwrap()
            .0;
        assert_eq!(serde_json::json!(selected.players), serde_json::json!(all.players));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn svd4_empty_conditions_dynamic_cohort_honors_rule_filter() {
    let (state, _tmp) = setup_nlh_state("svd4");

    // Empty conditions + filter matching ZERO hands in NLH-only DB (`game_types: ["plo4"]`).
    let req_plo: CreateCohortRequest = serde_json::from_value(serde_json::json!({
        "name": "OnlyPlo4EmptyConds",
        "mode": "dynamic",
        "rule": {
            "min_hands": 1,
            "conditions": [],
            "filter": { "game_types": ["plo4"] }
        }
    }))
    .unwrap();
    let res_plo = create_cohort(State(state.clone()), Json(req_plo)).await.unwrap().0;
    assert_eq!(res_plo.member_count, 0, "empty conditions must respect rule.filter");

    // Empty conditions + filter matching NLH hands.
    let req_nlh: CreateCohortRequest = serde_json::from_value(serde_json::json!({
        "name": "OnlyNlhEmptyConds",
        "mode": "dynamic",
        "rule": {
            "min_hands": 2,
            "conditions": [],
            "filter": { "game_types": ["nlh"] }
        }
    }))
    .unwrap();
    let res_nlh = create_cohort(State(state.clone()), Json(req_nlh)).await.unwrap().0;
    assert_eq!(res_nlh.member_count, 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn dynamic_cohort_resolves_saved_custom_stats() {
    let (state, _tmp) = setup_nlh_state("custom_cond");

    let custom_req: UpsertCustomStatRequest = serde_json::from_value(serde_json::json!({
        "stat_id": "CUSTOM_SB_RAISE_PRE",
        "name": "SB Raise Pre",
        "kind": "plain",
        "plain": {
            "scope": "Preflop",
            "positions": ["SB"],
            "unopened": true,
            "action_kinds": ["raise"]
        }
    }))
    .unwrap();
    let _ = upsert_custom_stat(State(state.clone()), Json(custom_req)).await.unwrap();

    let cohort_req: CreateCohortRequest = serde_json::from_value(serde_json::json!({
        "name": "SbRaisers",
        "mode": "dynamic",
        "rule": {
            "min_hands": 1,
            "conditions": [
                { "stat_id": "CUSTOM_SB_RAISE_PRE", "op": ">=", "value": 90.0 }
            ]
        }
    }))
    .unwrap();
    let dto = create_cohort(State(state.clone()), Json(cohort_req)).await.unwrap().0;
    assert_eq!(dto.member_count, 1, "expected only Alpha to match CUSTOM_SB_RAISE_PRE >= 90%");
}

#[tokio::test(flavor = "multi_thread")]
async fn v5091_cohort_summary_batch_and_folder_endpoints() {
    let (state, _tmp) = setup_nlh_state("v5091_cohorts");

    let mk_req = |name: &str, folder: &str| -> CreateCohortRequest {
        serde_json::from_value(serde_json::json!({
            "name": name,
            "mode": "dynamic",
            "folder": folder,
            "rule": { "min_hands": 1, "conditions": [] }
        }))
        .unwrap()
    };
    let c1 = create_cohort(State(state.clone()), Json(mk_req("PS10 | One", "PS10")))
        .await
        .unwrap()
        .0;
    let c2 = create_cohort(State(state.clone()), Json(mk_req("PS10 | Two", "")))
        .await
        .unwrap()
        .0;
    assert_eq!(c1.folder, "PS10");
    assert_eq!(c1.member_count, 2);

    // Default GET /api/cohorts omits `player_ids` to prevent O(N) payload bloat.
    let summary_res = list_cohorts(
        State(state.clone()),
        Query(ListCohortsQuery { include_members: false }),
    )
    .await
    .unwrap()
    .0;
    assert_eq!(summary_res.cohorts.len(), 2);
    assert!(summary_res.cohorts.iter().all(|c| c.player_ids.is_empty() && c.member_count == 2));

    // `?include_members=true` populates player_ids explicitly when requested.
    let full_res = list_cohorts(
        State(state.clone()),
        Query(ListCohortsQuery { include_members: true }),
    )
    .await
    .unwrap()
    .0;
    assert!(full_res.cohorts.iter().all(|c| c.player_ids.len() == 2));

    // Research folder CRUD for `cohorts` and `aliases` scopes + batch move / delete.
    let created = create_research_folder(
        State(state.clone()),
        Json(CreateFolderRequest {
            scope: "cohorts".into(),
            folder: "BatchGrp".into(),
            expected_db_uuid: None,
        }),
    )
    .await
    .unwrap()
    .0;
    assert!(created.folders.contains(&"BatchGrp".to_string()));

    let moved = batch_move_cohorts_folder(
        State(state.clone()),
        Json(BatchMoveCohortsFolderRequest {
            cohort_ids: vec![c1.cohort_id, c2.cohort_id],
            folder: "BatchGrp".into(),
        }),
    )
    .await
    .unwrap()
    .0;
    assert_eq!(moved.updated_count, 2);

    let _ = rename_research_folder(
        State(state.clone()),
        Json(RenameFolderRequest {
            scope: "cohorts".into(),
            old_folder: "BatchGrp".into(),
            new_folder: "RenamedGrp".into(),
            expected_db_uuid: None,
        }),
    )
    .await
    .unwrap();
    let after_rename = list_research_folders(
        State(state.clone()),
        Query(FolderScopeQuery { scope: "cohorts".into() }),
    )
    .await
    .unwrap()
    .0;
    assert!(after_rename.folders.contains(&"RenamedGrp".to_string()));

    let _ = delete_research_folder(
        State(state.clone()),
        Json(DeleteFolderRequest {
            scope: "cohorts".into(),
            folder: "RenamedGrp".into(),
            expected_db_uuid: None,
        }),
    )
    .await
    .unwrap();
    let del_res = batch_delete_cohorts(
        State(state.clone()),
        Json(BatchDeleteCohortsRequest {
            cohort_ids: vec![c1.cohort_id, c2.cohort_id],
        }),
    )
    .await
    .unwrap()
    .0;
    assert_eq!(del_res.deleted_count, 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn v5091_evict_idle_inactive_dbs_and_updater_single_flight() {
    let dir = std::env::temp_dir().join(format!("pd_v5091_evict_upd_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let state = AppState::new_with_config_path(ServerConfig::default(), dir.join("config.sqlite"))
        .unwrap();

    let db1_path = dir.join("db1.pddb");
    let db2_path = dir.join("db2.pddb");
    let (norm1, arc1) = state.open_or_create_db(&db1_path, true, true).unwrap();
    let job = state
        .export_jobs
        .create_job(10, "out.txt".into(), Some(norm1.clone()));
    let (norm2, _arc2) = state.open_or_create_db(&db2_path, true, true).unwrap();

    // While running export job + external Arc exist on db1, eviction must spare db1!
    state.evict_idle_inactive_dbs(&norm2);
    assert_eq!(
        state.db_mgr.read().unwrap().databases.len(),
        2,
        "db1 must remain resident while export job + strong Arc hold it"
    );

    // Finish job and drop external Arc -> eviction frees db1 immediately.
    job.update(|s| s.status = "done".into());
    drop(arc1);
    state.evict_idle_inactive_dbs(&norm2);
    assert_eq!(
        state.db_mgr.read().unwrap().databases.len(),
        1,
        "idle db1 should be evicted once export finishes and external Arc drops"
    );

    // Updater single-flight guard returns 409 Conflict when busy and resets cleanly on error.
    #[cfg(feature = "cloud")]
    {
        state.update_launch_in_progress.store(true, Ordering::Release);
        let conflict_err = launch_installer(State(state.clone())).await.unwrap_err();
        assert_eq!(conflict_err.status, StatusCode::CONFLICT);
        state.update_launch_in_progress.store(false, Ordering::Release);
        let bad_req = launch_installer(State(state.clone())).await.unwrap_err();
        assert_eq!(bad_req.status, StatusCode::BAD_REQUEST);
        assert!(
            !state.update_launch_in_progress.load(Ordering::Acquire),
            "single-flight flag must reset cleanly after early error"
        );
    }

    drop(state);
    let _ = std::fs::remove_dir_all(&dir);
}
