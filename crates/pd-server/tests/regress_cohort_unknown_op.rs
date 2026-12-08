use axum::extract::State;
use axum::Json;
use pd_model::canonicalize_and_verify;
use pd_parsers::parse_hand_auto;
use pd_server::handlers_players::{create_cohort, list_cohorts, CreateCohortRequest};
use pd_server::state::{AppState, ServerConfig};
use std::path::PathBuf;
use std::sync::Arc;

struct TempDir(PathBuf);
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn setup(tag: &str) -> (Arc<AppState>, TempDir) {
    let dir = std::env::temp_dir().join(format!(
        "pd_server_regress_cohort_op_{tag}_{}",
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
    let (_p, db_arc) = state
        .open_or_create_db(&dir.join("test.pddb"), true, true)
        .unwrap();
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
";
    let mut ch = canonicalize_and_verify(parse_hand_auto(hh).unwrap(), 1, 1).unwrap();
    pd_equity::classify::enrich_hand(&mut ch);
    db_arc
        .write()
        .unwrap()
        .ingest_hands("sample.txt", vec![ch], vec![])
        .unwrap();
    (state, TempDir(dir))
}

fn req(name: &str, op: &str) -> CreateCohortRequest {
    serde_json::from_value(serde_json::json!({
        "name": name,
        "mode": "dynamic",
        "rule": {
            "min_hands": 1,
            "conditions": [ { "stat_id": "HANDS", "op": op, "value": 1.0 } ]
        }
    }))
    .unwrap()
}

// SVD-101: an unknown operator is rejected with 400 and an existing cohort keeps its members.
#[tokio::test(flavor = "multi_thread")]
async fn unknown_operator_is_rejected_and_keeps_existing_cohort() {
    let (state, _tmp) = setup("keep");
    let ok = create_cohort(State(state.clone()), Json(req("c1", ">="))).await.unwrap().0;
    assert!(ok.member_count > 0, "valid cohort must have members");

    for bad in ["=>", "\u{2265}", "foo", ""] {
        let err = create_cohort(State(state.clone()), Json(req("c1", bad)))
            .await
            .err()
            .unwrap_or_else(|| panic!("operator {bad:?} must be rejected"));
        assert_eq!(err.status, axum::http::StatusCode::BAD_REQUEST, "op {bad:?}");
    }

    let list = list_cohorts(State(state.clone())).await.unwrap().0;
    assert_eq!(list.cohorts.len(), 1);
    assert_eq!(list.cohorts[0].member_count, ok.member_count);
    assert_eq!(list.cohorts[0].player_ids, ok.player_ids);
}

// SVD-101: the six supported operators (and "=") are still accepted.
#[tokio::test(flavor = "multi_thread")]
async fn supported_operators_still_accepted() {
    let (state, _tmp) = setup("valid");
    for (i, op) in [">=", ">", "<=", "<", "==", "=", "!="].iter().enumerate() {
        let _ = create_cohort(State(state.clone()), Json(req(&format!("c{i}"), op)))
            .await
            .unwrap_or_else(|_| panic!("operator {op} must be accepted"));
    }
}
