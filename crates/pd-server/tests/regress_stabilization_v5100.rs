#![cfg(feature = "cloud")]
use pd_equity::classify::enrich_hand;
use pd_model::canonicalize_and_verify;
use pd_parsers::parse_hand_auto;
use pd_server::build_router;
use pd_server::state::{AppState, ServerConfig};
use reqwest::Client;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::Arc;

struct TempDir(PathBuf);
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn setup_server_state(tag: &str) -> (Arc<AppState>, TempDir) {
    let dir = std::env::temp_dir().join(format!(
        "pd_server_v5100_{tag}_{}",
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
    state.set_api_token(Some("v5100_test_token".to_string()));
    let db_path = dir.join("test_v5100.pddb");
    let (_p, db_arc) = state.open_or_create_db(&db_path, true, true).unwrap();

    let mk_cash = |id: u64| {
        format!(
            "PokerStars Hand #{id}: Hold'em No Limit ($0.50/$1.00 USD) - 2026/12/01 10:00:{id:02} UTC\n\
             Table 'CashA' 6-max Seat #1 is the button\n\
             Seat 1: Alpha ($100.00 in chips)\n\
             Seat 2: Bravo ($100.00 in chips)\n\
             Seat 3: Charlie ($100.00 in chips)\n\
             Bravo: posts small blind $0.50\n\
             Charlie: posts big blind $1.00\n\
             *** HOLE CARDS ***\n\
             Dealt to Alpha [As Ks]\n\
             Alpha: raises $2.00 to $3.00\n\
             Bravo: folds\n\
             Charlie: folds\n\
             Uncalled bet ($2.00) returned to Alpha\n\
             Alpha collected $2.50 from pot\n\
             *** SUMMARY ***\n\
             Total pot $2.50 | Rake $0\n"
        )
    };
    // 2 Cash hands + 8 Spin hands -> Alpha/Bravo/Charlie have 10 total DB hands, but only 2 Cash hands
    let mut raws: Vec<String> = (1..=2).map(mk_cash).collect();
    for i in 1..=8u64 {
        raws.push(format!(
            "Poker Hand #SG90{i:04}: Tournament #326025542, Spin&Gold #4 Hold'em No Limit - Level1(10/20) - 2026/12/01 11:00:{i:02}\n\
             Table '1' 3-max Seat #1 is the button\n\
             Seat 1: Alpha (500 in chips)\n\
             Seat 2: Bravo (500 in chips)\n\
             Seat 3: Charlie (500 in chips)\n\
             Bravo: posts small blind 10\n\
             Charlie: posts big blind 20\n\
             *** HOLE CARDS ***\n\
             Dealt to Alpha [Ah Kd]\n\
             Alpha: raises 20 to 40\n\
             Bravo: folds\n\
             Charlie: folds\n\
             Uncalled bet (20) returned to Alpha\n\
             Alpha collected 50 from pot\n\
             *** SUMMARY ***\n\
             Total pot 50 | Rake 0\n"
        ));
    }

    let parsed: Vec<_> = raws
        .iter()
        .enumerate()
        .map(|(i, raw)| {
            let mut ch =
                canonicalize_and_verify(parse_hand_auto(raw).unwrap(), (i + 1) as u64, 1).unwrap();
            enrich_hand(&mut ch);
            ch
        })
        .collect();

    {
        let mut db = db_arc.write().unwrap();
        db.ingest_hands("v5100_seed.txt", parsed, vec![]).unwrap();
    }

    (state, TempDir(dir))
}

async fn spawn_server(state: Arc<AppState>) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = build_router(state);
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}")
}

#[tokio::test]
async fn p0_11_p1_02_p1_14_server_routes_behavior() {
    let (state, _guard) = setup_server_state("routes");
    let base = spawn_server(state).await;
    let client = Client::new();
    let tok = "v5100_test_token";

    // P0-11: Dynamic cohort min_hands=8 under Cash filter (only 2 Cash hands, 10 total DB hands)
    // Must yield 0 players BOTH without conditions and with neutral `HANDS >= 0`.
    let c_no_cond: Value = client
        .post(format!("{base}/api/cohorts"))
        .header("X-H2N5-Token", tok)
        .json(&json!({
            "name": "p0_11_no_cond",
            "mode": "dynamic",
            "rule": {
                "min_hands": 8,
                "filter": { "game_formats": ["cash"] },
                "conditions": []
            }
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let c_with_neutral: Value = client
        .post(format!("{base}/api/cohorts"))
        .header("X-H2N5-Token", tok)
        .json(&json!({
            "name": "p0_11_with_neutral",
            "mode": "dynamic",
            "rule": {
                "min_hands": 8,
                "filter": { "game_formats": ["cash"] },
                "conditions": [{ "stat_id": "HANDS", "op": ">=", "value": 0.0 }]
            }
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(c_no_cond["member_count"].as_u64(), Some(0));
    assert_eq!(
        c_with_neutral["member_count"].as_u64(),
        Some(0),
        "neutral HANDS>=0 condition must not disable filtered min_hands check"
    );

    // P1-02: /api/stats/by-player returns exact total_players, truncated flag, and limit/offset slicing
    let page1: Value = client
        .post(format!("{base}/api/stats/by-player"))
        .header("X-H2N5-Token", tok)
        .json(&json!({
            "stat_ids": ["HANDS", "VPIP"],
            "limit": 2,
            "offset": 0
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    // Seed has 3 PokerStars players + 3 GGPoker players = 6 distinct players
    assert_eq!(page1["total_players"].as_u64(), Some(6));
    assert_eq!(page1["truncated"].as_bool(), Some(true));
    assert_eq!(page1["players"].as_array().unwrap().len(), 2);

    // P1-14: /api/popups/{id}/evaluate on AllPlayers returns invariant total_hands across starter_preflop & starter_postflop
    let starter: Value = client
        .post(format!("{base}/api/popups/starter"))
        .header("X-H2N5-Token", tok)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let popup_id = starter["popup_id"].as_i64().unwrap();

    let eval_pre: Value = client
        .post(format!("{base}/api/popups/{popup_id}/evaluate"))
        .header("X-H2N5-Token", tok)
        .json(&json!({ "subject": { "kind": "all" }, "page_ids": ["starter_preflop"] }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let eval_post: Value = client
        .post(format!("{base}/api/popups/{popup_id}/evaluate"))
        .header("X-H2N5-Token", tok)
        .json(&json!({ "subject": { "kind": "all" }, "page_ids": ["starter_postflop"] }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    assert_eq!(eval_pre["total_hands"], eval_post["total_hands"]);
    assert_eq!(eval_pre["player_hands"].as_u64(), Some(30)); // 10 3-handed hands = 30 player-hands
    assert_eq!(eval_post["player_hands"].as_u64(), Some(30));
    assert_eq!(eval_pre["unique_hands"].as_u64(), Some(10));
    assert_eq!(eval_post["unique_hands"].as_u64(), Some(10));
}

#[tokio::test]
async fn p0_04_same_second_db_uuids_isolate_hand_detail_quick_stats_cache() {
    let dir = std::env::temp_dir().join(format!("pd_p0_04_http_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let _guard = TempDir(dir.clone());

    let cfg = ServerConfig {
        host: "127.0.0.1".into(),
        port: 0,
        initial_db: None,
        ui_dist_dir: None,
        ..Default::default()
    };
    let state = AppState::new_with_config_path(cfg, dir.join("config.sqlite")).unwrap();
    state.set_api_token(Some("v5100_p0_04_tok".to_string()));
    let tok = "v5100_p0_04_tok";

    let hand_a = "PokerStars Hand #1001: Hold'em No Limit ($0.50/$1.00 USD) - 2026/12/01 10:00:01 UTC\n\
         Table 'SameSecA' 6-max Seat #1 is the button\n\
         Seat 1: SharedHero ($100.00 in chips)\n\
         Seat 2: OppOne ($100.00 in chips)\n\
         Seat 3: OppTwo ($100.00 in chips)\n\
         OppOne: posts small blind $0.50\n\
         OppTwo: posts big blind $1.00\n\
         *** HOLE CARDS ***\n\
         Dealt to SharedHero [As Ks]\n\
         SharedHero: raises $2.00 to $3.00\n\
         OppOne: folds\n\
         OppTwo: folds\n\
         Uncalled bet ($2.00) returned to SharedHero\n\
         SharedHero collected $2.50 from pot\n\
         *** SUMMARY ***\n\
         Total pot $2.50 | Rake $0\n";

    // Identical seat/event counts so pre-P0-04 count-based db_snapshot_sig would collide if created in same second,
    // except OppOne raises instead of SharedHero (SharedHero VPIP = 0% here vs 100% in db_a).
    let hand_b = "PokerStars Hand #1001: Hold'em No Limit ($0.50/$1.00 USD) - 2026/12/01 10:00:01 UTC\n\
         Table 'SameSecB' 6-max Seat #1 is the button\n\
         Seat 1: SharedHero ($100.00 in chips)\n\
         Seat 2: OppOne ($100.00 in chips)\n\
         Seat 3: OppTwo ($100.00 in chips)\n\
         OppOne: posts small blind $0.50\n\
         OppTwo: posts big blind $1.00\n\
         *** HOLE CARDS ***\n\
         Dealt to SharedHero [2c 7d]\n\
         SharedHero: folds\n\
         OppOne: raises $2.00 to $3.00\n\
         OppTwo: folds\n\
         Uncalled bet ($2.00) returned to OppOne\n\
         OppOne collected $2.00 from pot\n\
         *** SUMMARY ***\n\
         Total pot $2.00 | Rake $0\n";

    let db_a_path = dir.join("same_sec_a.pddb");
    let db_b_path = dir.join("same_sec_b.pddb");
    let uid_a = {
        let mut db_a = pd_storage::Database::open_or_create(&db_a_path).unwrap();
        let mut ch = canonicalize_and_verify(parse_hand_auto(hand_a).unwrap(), 1, 1).unwrap();
        enrich_hand(&mut ch);
        let uid = ch.hand_rec.hand_uid;
        db_a.ingest_hands("a.txt", vec![ch], vec![]).unwrap();
        uid
    };
    let uid_b = {
        let mut db_b = pd_storage::Database::open_or_create(&db_b_path).unwrap();
        let mut ch = canonicalize_and_verify(parse_hand_auto(hand_b).unwrap(), 1, 1).unwrap();
        enrich_hand(&mut ch);
        let uid = ch.hand_rec.hand_uid;
        db_b.ingest_hands("b.txt", vec![ch], vec![]).unwrap();
        uid
    };
    assert_eq!(uid_a, uid_b);

    let base = spawn_server(state).await;
    let client = Client::new();

    // Activate db_a and warm quick_stats_game_cache for SharedHero (VPIP = 100%)
    let open_a: Value = client
        .post(format!("{base}/api/databases"))
        .header("X-H2N5-Token", tok)
        .json(&json!({ "path": db_a_path.display().to_string(), "activate": true }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let uuid_a = open_a["db_uuid"].as_str().unwrap().to_string();

    let det_a: Value = client
        .get(format!("{base}/api/hands/{uid_a}"))
        .header("X-H2N5-Token", tok)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let vpip_a = det_a["seats"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["player_name"] == "SharedHero")
        .unwrap()["live_stats"]["vpip_pct"]
        .as_f64()
        .unwrap();
    assert!((vpip_a - 100.0).abs() < 0.01);

    // Activate db_b: cache key MUST isolate by db_uuid so SharedHero shows VPIP = 0%
    let open_b: Value = client
        .post(format!("{base}/api/databases"))
        .header("X-H2N5-Token", tok)
        .json(&json!({ "path": db_b_path.display().to_string(), "activate": true }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let uuid_b = open_b["db_uuid"].as_str().unwrap().to_string();
    assert_ne!(uuid_a, uuid_b, "same-second DBs must have distinct db_uuid");

    let det_b: Value = client
        .get(format!("{base}/api/hands/{uid_b}"))
        .header("X-H2N5-Token", tok)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let vpip_b = det_b["seats"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["player_name"] == "SharedHero")
        .unwrap()["live_stats"]["vpip_pct"]
        .as_f64()
        .unwrap();
    assert!(
        vpip_b.abs() < 0.01,
        "db_b must NOT reuse db_a quick_stats cache even with identical counts/second (got vpip_b={vpip_b})"
    );
}

#[tokio::test]
async fn p0_13_expected_db_uuid_conflict_and_is_stale_on_db_switch() {
    let (state, guard) = setup_server_state("p0_13");
    let db_b_path = guard.0.join("second_v5100.pddb");
    let base = spawn_server(state).await;
    let client = Client::new();
    let tok = "v5100_test_token";

    let health_a: Value = client
        .get(format!("{base}/api/health"))
        .header("X-H2N5-Token", tok)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let uuid_a = health_a["active_db_uuid"].as_str().unwrap().to_string();
    assert!(!uuid_a.is_empty());

    // Matching expected_db_uuid succeeds (HTTP 200) and stamps db_uuid
    let ok_save = client
        .post(format!("{base}/api/research/runs"))
        .header("X-H2N5-Token", tok)
        .json(&json!({
            "title": "Run on DB A",
            "kind": "spin_report",
            "expected_db_uuid": uuid_a,
            "params": {},
            "payload": { "ok": true }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(ok_save.status(), 200);
    let ok_j: Value = ok_save.json().await.unwrap();
    assert_eq!(ok_j["db_uuid"].as_str(), Some(uuid_a.as_str()));
    assert_eq!(ok_j["is_stale"].as_bool(), Some(false));

    // Switch active DB to DB B
    let open_b: Value = client
        .post(format!("{base}/api/databases"))
        .header("X-H2N5-Token", tok)
        .json(&json!({
            "path": db_b_path.display().to_string(),
            "create_if_missing": true,
            "activate": true
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let uuid_b = open_b["db_uuid"].as_str().unwrap().to_string();
    assert_ne!(uuid_a, uuid_b);

    // Posting with expected_db_uuid == uuid_a must fail with 409 Conflict and NOT write to DB B
    let conflict = client
        .post(format!("{base}/api/research/runs"))
        .header("X-H2N5-Token", tok)
        .json(&json!({
            "title": "Should Conflict",
            "kind": "spin_report",
            "expected_db_uuid": uuid_a,
            "params": {},
            "payload": { "ok": true }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(conflict.status(), 409);

    let list_b_before: Value = client
        .get(format!("{base}/api/research"))
        .header("X-H2N5-Token", tok)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(list_b_before["runs"].as_array().unwrap().len(), 0);
    assert_eq!(list_b_before["current_db_uuid"].as_str(), Some(uuid_b.as_str()));

    // Verify server marks stale runs whose db_uuid != current_db_uuid
    let foreign_save: Value = client
        .post(format!("{base}/api/research/runs"))
        .header("X-H2N5-Token", tok)
        .json(&json!({
            "title": "Foreign Snapshot",
            "kind": "dashboard",
            "params": { "db_uuid": uuid_a },
            "payload": { "rows": [] }
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(foreign_save["is_stale"].as_bool(), Some(true));
    let foreign_id = foreign_save["run_id"].as_i64().unwrap();

    let foreign_detail: Value = client
        .get(format!("{base}/api/research/{foreign_id}"))
        .header("X-H2N5-Token", tok)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(foreign_detail["is_stale"].as_bool(), Some(true));
    assert_eq!(
        foreign_detail["current_db_uuid"].as_str(),
        Some(uuid_b.as_str())
    );
}

fn find_pokerdesk_dll() -> Option<PathBuf> {
    if let Some(target_dir) = std::env::var_os("CARGO_TARGET_DIR") {
        let base = PathBuf::from(target_dir);
        for sub in ["debug/pokerdesk.dll", "release/pokerdesk.dll"] {
            let p = base.join(sub);
            if p.is_file() {
                return Some(p.canonicalize().unwrap_or(p));
            }
        }
    }
    for rel in [
        "target/debug/pokerdesk.dll",
        "target/release/pokerdesk.dll",
        "../../target/debug/pokerdesk.dll",
        "../../target/release/pokerdesk.dll",
    ] {
        let p = PathBuf::from(rel);
        if p.is_file() {
            return Some(p.canonicalize().unwrap_or(p));
        }
    }
    None
}

#[tokio::test]
async fn p1_12_p1_13_run_script_ro_staging_and_isolation() {
    let dir = std::env::temp_dir().join(format!("pd_p1_12_13_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let _guard = TempDir(dir.clone());

    let cfg = ServerConfig {
        host: "127.0.0.1".into(),
        port: 0,
        initial_db: None,
        ui_dist_dir: None,
        dll_path: find_pokerdesk_dll(),
        ..Default::default()
    };
    let state = AppState::new_with_config_path(cfg, dir.join("config.sqlite")).unwrap();
    state.set_api_token(Some("v5100_script_tok".to_string()));
    let db_path = dir.join("script_stage.pddb");
    let (_p, db_arc) = state.open_or_create_db(&db_path, true, true).unwrap();
    let expected_uuid = db_arc.read().unwrap().db_uuid().to_string();

    let py_script = dir.join("staged_sdk_test.py");
    std::fs::write(
        &py_script,
        r#"import os, time
assert os.environ.get("POKERDESK_READ_ONLY") == "1", os.environ.get("POKERDESK_READ_ONLY")
assert os.environ.get("POKERDESK_EXECUTION_ID")
assert os.environ.get("POKERDESK_RUN_OUTPUT_DIR")
from pokerdesk import PokerDesk
with PokerDesk(os.environ["POKERDESK_DB"]) as db:
    assert db.read_only is True, f"expected read_only=True, got {db.read_only}"
    rows = [0]
    def on_b(_ptr, cnt):
        rows[0] += cnt
        return False
    db.scan_player_hands_raw(0, on_b)
    time.sleep(0.15)
    db.save_research_run(
        "Staged SDK Report",
        "table",
        {"rows": [{"scanned": rows[0]}]},
        params={"mode": "staged"},
        script_path=__file__,
        folder="SDKRuns",
    )
print("STAGED_OK")
"#,
    )
    .unwrap();

    let base = spawn_server(state.clone()).await;
    let client = Client::new();

    // Concurrently save a UI report (script_path == "") AND a different script row while Python sleeps
    let db_conc = db_arc.clone();
    let conc_task = tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let db = db_conc.read().unwrap();
        db.create_research_run("Concurrent UI Save", "spin_report", "", "", "{}", "{}")
            .unwrap();
        db.create_research_run("Other Script Save", "script", "other_script.py", "", "{}", "{}")
            .unwrap();
    });

    let run_resp = client
        .post(format!("{base}/api/research/run-script"))
        .header("X-H2N5-Token", "v5100_script_tok")
        .json(&json!({ "script_path": py_script.display().to_string() }))
        .send()
        .await
        .unwrap();
    assert_eq!(run_resp.status(), 200);
    conc_task.await.unwrap();

    let j: Value = run_resp.json().await.unwrap();
    assert_eq!(
        j["success"].as_bool(),
        Some(true),
        "script failed: stdout={:?} stderr={:?}",
        j["stdout"],
        j["stderr"]
    );
    assert!(j["stdout"].as_str().unwrap_or("").contains("STAGED_OK"));
    let new_runs = j["new_runs"].as_array().unwrap();
    assert_eq!(
        new_runs.len(),
        1,
        "must claim ONLY staged run, never concurrent UI/other-script saves: {new_runs:?}"
    );
    assert_eq!(new_runs[0]["title"].as_str(), Some("Staged SDK Report"));
    assert_eq!(new_runs[0]["folder"].as_str(), Some("SDKRuns"));
    assert_eq!(new_runs[0]["db_uuid"].as_str(), Some(expected_uuid.as_str()));
}

#[tokio::test]
async fn p1_07_and_p1_17_import_wpn_warning_and_export_pddb_guard() {
    let (state, guard) = setup_server_state("p1_07_17");
    let wpn_file = guard.0.join("classic_wpn.txt");
    std::fs::write(
        &wpn_file,
        "Game started at: 2026/12/01 10:00:00\n\
         Game ID: 999999999 0.50/1.00 Hold'em (NL)\n\
         Seat 1: ClassicHero (100.00)\n\
         ClassicHero received a card.\n",
    )
    .unwrap();

    let base = spawn_server(state).await;
    let client = Client::new();
    let tok = "v5100_test_token";

    // P1-07: Sync POST /api/import exposes files_scanned, warnings, and no_hands_recognised
    let imp_resp: Value = client
        .post(format!("{base}/api/import"))
        .header("X-H2N5-Token", tok)
        .json(&json!({ "path": wpn_file.display().to_string() }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(imp_resp["hands_parsed"].as_u64(), Some(0));
    assert_eq!(imp_resp["files_scanned"].as_u64(), Some(1));
    assert!(
        !imp_resp["warnings"].as_array().unwrap().is_empty(),
        "expected non-empty warnings on unsupported classic WPN text: {imp_resp:?}"
    );
    assert!(
        imp_resp["no_hands_recognised"]
            .as_str()
            .is_some_and(|s| !s.is_empty()),
        "expected no_hands_recognised message: {imp_resp:?}"
    );

    // P1-17: Exporting into <active>.pddb directory is rejected cleanly with HTTP 400
    let bad_export = guard.0.join("test_v5100.pddb").join("evil_export.txt");
    let exp_resp = client
        .post(format!("{base}/api/hands/export/start"))
        .header("X-H2N5-Token", tok)
        .json(&json!({
            "output_path": bad_export.display().to_string(),
            "query": { "subject": { "kind": "all" } }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(exp_resp.status(), 400);
    assert!(!bad_export.exists());
}

#[tokio::test]
async fn wave2_stats_pagination_similarity_export_dates_and_research_guards() {
    let (state, guard) = setup_server_state("w2_routes");
    let base = spawn_server(state.clone()).await;
    let client = Client::new();
    let tok = "v5100_test_token";

    // 1. NEW-P2 20: POST /api/stats/by-player next_offset walks all 6 players deterministically to null
    let mut seen_ids = std::collections::HashSet::new();
    let mut offset_arg: Option<usize> = Some(0);
    let mut page_count = 0usize;
    while let Some(off) = offset_arg {
        let p: Value = client
            .post(format!("{base}/api/stats/by-player"))
            .header("X-H2N5-Token", tok)
            .json(&json!({ "stat_ids": ["HANDS"], "limit": 2, "offset": off }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        page_count += 1;
        for row in p["players"].as_array().unwrap() {
            seen_ids.insert(row["player_id"].as_u64().unwrap());
        }
        offset_arg = p["next_offset"].as_u64().map(|v| v as usize);
        assert!(page_count <= 5);
    }
    assert_eq!(seen_ids.len(), 6, "paginated next_offset walk must visit all 6 players");

    // Grab Alpha ID and db_uuid
    let runs0: Value = client
        .get(format!("{base}/api/research"))
        .header("X-H2N5-Token", tok)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let db_a_uuid = runs0["current_db_uuid"].as_str().unwrap().to_string();

    let players_list: Value = client
        .get(format!("{base}/api/players?limit=50"))
        .header("X-H2N5-Token", tok)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let all_players = players_list["players"].as_array().unwrap();
    let ps_alpha = all_players
        .iter()
        .find(|p| {
            p["name"] == "Alpha"
                && p["room"].as_str().unwrap_or("").eq_ignore_ascii_case("pokerstars")
        })
        .unwrap()["player_id"]
        .as_u64()
        .unwrap();
    let ps_bravo = all_players
        .iter()
        .find(|p| {
            p["name"] == "Bravo"
                && p["room"].as_str().unwrap_or("").eq_ignore_ascii_case("pokerstars")
        })
        .unwrap()["player_id"]
        .as_u64()
        .unwrap();

    // 2. NEW-P0 12 / NEW-P1 16: POST /api/antifraud/similarity with include_detectors=false yields null detectors,
    // and enforces min_hands even on explicit player_ids + respects focus_player_id before top_pairs truncation.
    let sim_no_det: Value = client
        .post(format!("{base}/api/antifraud/similarity"))
        .header("X-H2N5-Token", tok)
        .json(&json!({
            "player_ids": [ps_alpha, ps_bravo],
            "min_hands": 1,
            "include_detectors": false
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let p0 = &sim_no_det["pairs"][0];
    assert!(p0["shared_tables"].is_null());
    assert!(p0["h2h_hands"].is_null());
    assert!(p0["h2h_net_a_to_b_bb"].is_null());

    let sim_high_min: Value = client
        .post(format!("{base}/api/antifraud/similarity"))
        .header("X-H2N5-Token", tok)
        .json(&json!({
            "player_ids": [ps_alpha, ps_bravo],
            "min_hands": 1000,
            "include_detectors": true
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(sim_high_min["players_compared"].as_u64(), Some(0));

    let sim_focus: Value = client
        .post(format!("{base}/api/antifraud/similarity"))
        .header("X-H2N5-Token", tok)
        .json(&json!({
            "min_hands": 1,
            "top_pairs": 1,
            "focus_player_id": ps_alpha,
            "include_detectors": true
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let focus_pairs = sim_focus["pairs"].as_array().unwrap();
    assert!(!focus_pairs.is_empty());
    assert!(
        focus_pairs.iter().all(|pair| {
            pair["player_a_id"].as_u64() == Some(ps_alpha)
                || pair["player_b_id"].as_u64() == Some(ps_alpha)
        }),
        "focus_player_id filter must apply before top_pairs truncation: {focus_pairs:?}"
    );

    // 3. Alias member date window in export preview (`handlers_export.rs` AliasMember::matches_timestamp)
    // Seed PS hands are at 2026-12-01 10:00:01..02 UTC; restrict member strictly after that -> 0 matched!
    let created_alias: Value = client
        .post(format!("{base}/api/aliases"))
        .header("X-H2N5-Token", tok)
        .json(&json!({
            "name": "W2DateAlias",
            "members": [{
                "room": "pokerstars",
                "player_name": "Alpha",
                "min_timestamp_utc": 1_800_000_000i64,
                "max_timestamp_utc": 1_800_100_000i64
            }]
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let alias_id = created_alias["alias_id"].as_i64().unwrap();
    let exp_prev: Value = client
        .post(format!("{base}/api/hands/export/preview"))
        .header("X-H2N5-Token", tok)
        .json(&json!({
            "source_mode": "db",
            "subject": { "kind": "alias", "alias_id": alias_id }
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        exp_prev["matched"].as_u64(),
        Some(0),
        "alias export must enforce per-member min/max_timestamp_utc: {exp_prev:?}"
    );

    // 4. Spin report returns effective_filter.game_formats = ["blast_spin"] even when header passes ["cash"]
    let spin_res: Value = client
        .post(format!("{base}/api/research/spin-report"))
        .header("X-H2N5-Token", tok)
        .json(&json!({
            "subject": { "kind": "all" },
            "filter": { "game_formats": ["cash"] }
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        spin_res["effective_filter"]["game_formats"],
        json!(["blast_spin"])
    );

    // 5. Failed Python script never ingests staged artifacts (`exit 1`)
    let fail_py = guard.0.join("fail_stage.py");
    std::fs::write(
        &fail_py,
        "import os, json, sys\n\
         p = os.path.join(os.environ['POKERDESK_RUN_OUTPUT_DIR'], 'run.json')\n\
         json.dump({'execution_id': os.environ['POKERDESK_EXECUTION_ID'], 'title': 'ShouldNotIngest', 'kind': 'table', 'params': {}, 'payload': {}}, open(p, 'w'))\n\
         sys.exit(1)\n",
    )
    .unwrap();
    let run_fail: Value = client
        .post(format!("{base}/api/research/run-script"))
        .header("X-H2N5-Token", tok)
        .json(&json!({ "script_path": fail_py.display().to_string(), "timeout_secs": 30 }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(run_fail["success"].as_bool(), Some(false));
    assert!(run_fail["new_runs"].as_array().unwrap().is_empty());

    // 6. Research run/folder expected_db_uuid 409 guards on DELETE / PATCH / PUT / DELETE folder
    let saved_run: Value = client
        .post(format!("{base}/api/research/runs"))
        .header("X-H2N5-Token", tok)
        .json(&json!({ "title": "W2Guarded", "kind": "table", "folder": "FolderA", "params": {}, "payload": {"rows": []} }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let rid = saved_run["run_id"].as_i64().unwrap();
    let wrong_uuid = "wrong-uuid-w2";
    assert_eq!(
        client
            .delete(format!("{base}/api/research/{rid}?expected_db_uuid={wrong_uuid}"))
            .header("X-H2N5-Token", tok)
            .send()
            .await
            .unwrap()
            .status(),
        409
    );
    assert_eq!(
        client
            .delete(format!("{base}/api/research/{rid}"))
            .header("X-H2N5-Token", tok)
            .header("X-Expected-Db-Uuid", wrong_uuid)
            .send()
            .await
            .unwrap()
            .status(),
        409
    );
    assert_eq!(
        client
            .patch(format!("{base}/api/research/{rid}/folder"))
            .header("X-H2N5-Token", tok)
            .json(&json!({ "folder": "FolderB", "expected_db_uuid": wrong_uuid }))
            .send()
            .await
            .unwrap()
            .status(),
        409
    );
    assert_eq!(
        client
            .put(format!("{base}/api/research/folders"))
            .header("X-H2N5-Token", tok)
            .json(&json!({ "scope": "runs", "old_folder": "FolderA", "new_folder": "FolderB", "expected_db_uuid": wrong_uuid }))
            .send()
            .await
            .unwrap()
            .status(),
        409
    );
    assert_eq!(
        client
            .delete(format!("{base}/api/research/folders"))
            .header("X-H2N5-Token", tok)
            .json(&json!({ "scope": "runs", "folder": "FolderA", "expected_db_uuid": wrong_uuid }))
            .send()
            .await
            .unwrap()
            .status(),
        409
    );
    // Matching db_uuid deletes cleanly
    assert_eq!(
        client
            .delete(format!("{base}/api/research/{rid}?expected_db_uuid={db_a_uuid}"))
            .header("X-H2N5-Token", tok)
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
}

#[tokio::test]
async fn v5100_folder_create_409_and_h2h_zero_hands_null() {
    let dir = std::env::temp_dir().join(format!(
        "pd_server_v5100_f409_{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let _guard = TempDir(dir.clone());

    let cfg = ServerConfig {
        host: "127.0.0.1".into(),
        port: 0,
        initial_db: None,
        ui_dist_dir: None,
        ..Default::default()
    };
    let state = AppState::new_with_config_path(cfg, dir.join("config.sqlite")).unwrap();
    state.set_api_token(Some("v5100_f409_tok".to_string()));
    let db_path = dir.join("f409.pddb");
    let (_p, db_arc) = state.open_or_create_db(&db_path, true, true).unwrap();

    // Two disjoint HU tables -> Delta and Epsilon share 0 H2H hands (`h2h_hands == 0` -> `h2h_net_a_to_b_bb: null`)
    let mut raws = Vec::new();
    for i in 1..=2u64 {
        raws.push(format!(
            "PokerStars Hand #771{i:03}: Hold'em No Limit ($0.50/$1.00 USD) - 2026/12/01 10:00:{i:02} UTC\n\
             Table 'SepA' 2-max Seat #1 is the button\n\
             Seat 1: Delta ($100.00 in chips)\n\
             Seat 2: OppOne ($100.00 in chips)\n\
             Delta: posts small blind $0.50\n\
             OppOne: posts big blind $1.00\n\
             *** HOLE CARDS ***\n\
             Dealt to Delta [As Kd]\n\
             Delta: raises $1.50 to $2.00\n\
             OppOne: folds\n\
             Uncalled bet ($1.00) returned to Delta\n\
             Delta collected $2.00 from pot\n\
             *** SUMMARY ***\nTotal pot $2.00 | Rake $0\n"
        ));
        raws.push(format!(
            "PokerStars Hand #772{i:03}: Hold'em No Limit ($0.50/$1.00 USD) - 2026/12/01 11:00:{i:02} UTC\n\
             Table 'SepB' 2-max Seat #1 is the button\n\
             Seat 1: Epsilon ($100.00 in chips)\n\
             Seat 2: OppTwo ($100.00 in chips)\n\
             Epsilon: posts small blind $0.50\n\
             OppTwo: posts big blind $1.00\n\
             *** HOLE CARDS ***\n\
             Dealt to Epsilon [Qh Qc]\n\
             Epsilon: raises $1.50 to $2.00\n\
             OppTwo: folds\n\
             Uncalled bet ($1.00) returned to Epsilon\n\
             Epsilon collected $2.00 from pot\n\
             *** SUMMARY ***\nTotal pot $2.00 | Rake $0\n"
        ));
    }
    let mut canonical = Vec::new();
    for (idx, txt) in raws.iter().enumerate() {
        let mut ch = canonicalize_and_verify(parse_hand_auto(txt).unwrap(), idx as u64 + 1, 1).unwrap();
        enrich_hand(&mut ch);
        canonical.push(ch);
    }
    let (db_uuid, delta_id, eps_id) = {
        let mut db = db_arc.write().unwrap();
        db.ingest_hands("sep.txt", canonical, vec![]).unwrap();
        (
            db.db_uuid().to_string(),
            db.resolve_player_id(pd_model::Room::PokerStars, "Delta").unwrap().unwrap(),
            db.resolve_player_id(pd_model::Room::PokerStars, "Epsilon").unwrap().unwrap(),
        )
    };

    let base = spawn_server(state).await;
    let client = Client::new();
    let tok = "v5100_f409_tok";

    // Mismatched expected_db_uuid on POST /api/research/folders -> 409 Conflict
    assert_eq!(
        client
            .post(format!("{base}/api/research/folders"))
            .header("X-H2N5-Token", tok)
            .json(&json!({ "scope": "runs", "folder": "StaleFolder", "expected_db_uuid": "stale-uuid-000" }))
            .send()
            .await
            .unwrap()
            .status(),
        409
    );
    // Matching expected_db_uuid -> 200 OK
    assert_eq!(
        client
            .post(format!("{base}/api/research/folders"))
            .header("X-H2N5-Token", tok)
            .json(&json!({ "scope": "runs", "folder": "FreshFolder", "expected_db_uuid": db_uuid }))
            .send()
            .await
            .unwrap()
            .status(),
        200
    );

    // Similarity with include_detectors=true and 0 shared hands -> h2h_hands=0 and h2h_net_a_to_b_bb=null
    let sim: Value = client
        .post(format!("{base}/api/antifraud/similarity"))
        .header("X-H2N5-Token", tok)
        .json(&json!({
            "player_ids": [delta_id, eps_id],
            "min_hands": 1,
            "include_detectors": true
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let pair = &sim["pairs"][0];
    assert_eq!(pair["h2h_hands"], 0);
    assert!(
        pair["h2h_net_a_to_b_bb"].is_null(),
        "0 shared H2H hands must yield null h2h_net_a_to_b_bb, got: {pair}"
    );
}

#[tokio::test]
async fn v5102_d12_hand_window_aligned_targets_and_d17_preview_expr_components() {
    let (state, _tmp) = setup_server_state("d12_d17");
    let base = spawn_server(state).await;
    let client = Client::new();
    let tok = "v5100_test_token";

    let plist: Value = client
        .get(format!("{base}/api/players?q=Alpha"))
        .header("X-H2N5-Token", tok)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let alpha_id = plist["players"][0]["player_id"].as_u64().unwrap();

    // D12: aligned hand_targets & hand_aliases (short list + legacy caller without arrays + >120 windowing)
    let w1: Value = client
        .post(format!("{base}/api/windows/hand"))
        .header("X-H2N5-Token", tok)
        .json(&json!({
            "hand_uid": 2,
            "target_player_id": 202,
            "hand_list": [1, 2, 3],
            "hand_targets": [101, null, 303],
            "hand_aliases": [null, 55, 0],
            "mode": "both"
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let q1 = w1["query"].as_str().unwrap();
    assert!(q1.contains("&hands=1,2,3"), "q1={q1}");
    assert!(q1.contains("&hand_targets=101,,303"), "q1={q1}");
    assert!(q1.contains("&hand_aliases=,55,"), "q1={q1}");

    let w_legacy: Value = client
        .post(format!("{base}/api/windows/hand"))
        .header("X-H2N5-Token", tok)
        .json(&json!({ "hand_uid": 1, "hand_list": [1, 2, 3] }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let q_legacy = w_legacy["query"].as_str().unwrap();
    assert!(!q_legacy.contains("hand_targets="), "q_legacy={q_legacy}");
    assert!(!q_legacy.contains("hand_aliases="), "q_legacy={q_legacy}");

    let big_hands: Vec<u64> = (1..=150).collect();
    let big_targets: Vec<Option<u64>> = big_hands.iter().map(|u| Some(u * 10)).collect();
    let w_big: Value = client
        .post(format!("{base}/api/windows/hand"))
        .header("X-H2N5-Token", tok)
        .json(&json!({
            "hand_uid": 140,
            "hand_list": big_hands,
            "hand_targets": big_targets
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let q_big = w_big["query"].as_str().unwrap();
    let hands_seg = q_big.split("&hands=").nth(1).unwrap().split('&').next().unwrap();
    let tgts_seg = q_big
        .split("&hand_targets=")
        .nth(1)
        .unwrap()
        .split('&')
        .next()
        .unwrap();
    let h_vals: Vec<u64> = hands_seg.split(',').map(|s| s.parse().unwrap()).collect();
    let t_vals: Vec<u64> = tgts_seg.split(',').map(|s| s.parse().unwrap()).collect();
    assert_eq!(h_vals.len(), 120);
    assert_eq!(t_vals.len(), 120);
    assert_eq!(t_vals[0], h_vals[0] * 10);
    assert_eq!(t_vals[119], h_vals[119] * 10);

    // D17: preview_stat expression mode returns is_expression=true and populated component breakdown
    let expr_prev: Value = client
        .post(format!("{base}/api/stats/preview"))
        .header("X-H2N5-Token", tok)
        .json(&json!({
            "subject": { "kind": "player", "player_id": alpha_id },
            "mode": "expression",
            "expression": { "formula": "Value(VPIP) - Value(PFR)" }
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(expr_prev["is_expression"], true, "{expr_prev}");
    assert_eq!(expr_prev["action_total"], 0);
    assert_eq!(expr_prev["miss_total"], 0);
    let comps = expr_prev["expression_components"].as_array().unwrap();
    assert!(comps.len() >= 2, "expected VPIP+PFR components: {expr_prev}");
    assert!(comps.iter().all(|c| c["opps"].as_u64().unwrap_or(0) > 0), "{expr_prev}");
}
