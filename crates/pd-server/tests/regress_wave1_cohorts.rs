use axum::extract::State;
use axum::Json;
use pd_model::canonicalize_and_verify;
use pd_parsers::parse_hand_auto;
use pd_server::handlers_players::{create_cohort, CreateCohortRequest};
use pd_server::handlers_stats::{upsert_custom_stat, UpsertCustomStatRequest};
use pd_server::state::{AppState, ServerConfig};
use std::path::PathBuf;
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
