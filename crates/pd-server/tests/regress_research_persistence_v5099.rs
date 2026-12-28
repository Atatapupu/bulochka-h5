#![cfg(feature = "cloud")]
//! Regression tests for v5.0.99 report persistence, instant snapshot save (`POST /api/research/runs`),
//! fast summary listing (`list_research_run_summaries`), auto-save on heavy runs, antifraud clear-tail
//! trimming, O(1) pots top-hands cache enrichment, and `is_stale` database snapshot staleness tracking.

use axum::extract::State;
use axum::Json;
use pd_equity::classify::enrich_hand;
use pd_model::canonicalize_and_verify;
use pd_parsers::parse_hand_auto;
use pd_server::build_router;
use pd_server::handlers_research::{save_research_run, SaveResearchRunRequest};
use pd_server::state::{AppState, ServerConfig};
use reqwest::Client;
use serde_json::{json, Value};
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

struct TempDir(PathBuf);
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn setup_state_and_hands(tag: &str) -> (Arc<AppState>, PathBuf, TempDir) {
    let dir = std::env::temp_dir().join(format!(
        "pd_regress_research_v5099_{tag}_{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();

    let cfg = ServerConfig {
        host: "127.0.0.1".into(),
        port: 0,
        initial_db: None,
        ui_dist_dir: None,
        ..Default::default()
    };
    let state = AppState::new_with_config_path(cfg, dir.join("config.sqlite")).unwrap();
    state.set_api_token(Some("v5099_test_token".to_string()));
    let db_path = dir.join("test_v5099.pddb");
    let (_p, db_arc) = state.open_or_create_db(&db_path, true, true).unwrap();

    let cash_hh_1 = "\
PokerStars Hand #100001: Hold'em No Limit ($0.50/$1.00 USD) - 2026/12/01 10:00:00 UTC
Table 'CashAlpha' 6-max Seat #1 is the button
Seat 1: Hero ($100.00 in chips)
Seat 2: VillainA ($100.00 in chips)
Seat 3: VillainB ($100.00 in chips)
VillainA: posts small blind $0.50
VillainB: posts big blind $1.00
*** HOLE CARDS ***
Dealt to Hero [As Ks]
Hero: raises $2.00 to $3.00
VillainA: folds
VillainB: calls $2.00
*** FLOP *** [Ad 7c 2h]
VillainB: checks
Hero: bets $4.00
VillainB: calls $4.00
*** TURN *** [Ad 7c 2h] [Kd]
VillainB: checks
Hero: bets $10.00
VillainB: calls $10.00
*** RIVER *** [Ad 7c 2h Kd] [4s]
VillainB: checks
Hero: bets $20.00
VillainB: folds
Uncalled bet ($20.00) returned to Hero
Hero collected $34.50 from pot
*** SUMMARY ***
Total pot $34.50 | Rake $0";

    let cash_hh_2 = "\
PokerStars Hand #100002: Hold'em No Limit ($0.50/$1.00 USD) - 2026/12/01 10:05:00 UTC
Table 'CashAlpha' 6-max Seat #2 is the button
Seat 1: Hero ($117.50 in chips)
Seat 2: VillainA ($99.50 in chips)
Seat 3: VillainB ($83.00 in chips)
VillainB: posts small blind $0.50
Hero: posts big blind $1.00
*** HOLE CARDS ***
Dealt to VillainA [Qh Qs]
VillainA: raises $2.00 to $3.00
VillainB: folds
Hero: calls $2.00
*** FLOP *** [Qc 5d 9h]
Hero: checks
VillainA: bets $4.50
Hero: calls $4.50
*** TURN *** [Qc 5d 9h] [2c]
Hero: checks
VillainA: bets $11.00
Hero: folds
Uncalled bet ($11.00) returned to VillainA
VillainA collected $15.50 from pot
*** SUMMARY ***
Total pot $15.50 | Rake $0";

    let spin_hh = "\
Poker Hand #SG900001: Tournament #326025542, Spin&Gold #4 Hold'em No Limit - Level1(10/20) - 2026/11/09 05:11:51
Table '1' 3-max Seat #1 is the button
Seat 1: Hero (500 in chips)
Seat 2: VillainA (500 in chips)
Seat 3: VillainB (500 in chips)
VillainA: posts small blind 10
VillainB: posts big blind 20
*** HOLE CARDS ***
Dealt to Hero [As Ks]
Hero: raises 20 to 40
VillainA: folds
VillainB: calls 20
*** FLOP *** [2c 7d Jh]
VillainB: checks
Hero: bets 30
VillainB: folds
Uncalled bet (30) returned to Hero
Hero collected 90 from pot
*** SUMMARY ***
Total pot 90 | Rake 0";

    let raw_hands = [cash_hh_1, cash_hh_2, spin_hh];
    let parsed: Vec<_> = raw_hands
        .iter()
        .enumerate()
        .map(|(i, raw)| {
            let mut ch = canonicalize_and_verify(
                parse_hand_auto(raw).unwrap(),
                (i + 1) as u64,
                1,
            )
            .unwrap();
            enrich_hand(&mut ch);
            ch
        })
        .collect();

    {
        let mut db = db_arc.write().unwrap();
        db.ingest_hands("v5099_seed.txt", parsed, vec![]).unwrap();
    }

    (state, db_path, TempDir(dir))
}

async fn spawn_test_server(state: Arc<AppState>) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = build_router(state);
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}")
}

fn minimal_vpip_profile() -> Value {
    json!({
        "id": "v5099_test_vpip",
        "label": "Test Screening VPIP",
        "minHands": 1,
        "statKeys": ["VPIP", "PFR"],
        "values": {
            "vpip": { "statKey": "VPIP", "label": "VPIP %" }
        },
        "layers": {
            "reduce": [{ "id": "vpip-min", "valueKey": "vpip", "op": ">=", "value": 0.0 }],
            "prove": [{ "id": "vpip-hit", "valueKey": "vpip", "op": ">=", "value": 40.0 }],
            "veto": []
        }
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn v5099_instant_save_all_kinds_cache_enrichment_trimming_and_staleness() {
    let (state, _db_path, _tmp) = setup_state_and_hands("all");
    let base_url = spawn_test_server(state.clone()).await;
    let client = Client::new();
    let tok = "v5099_test_token";

    let db_sig_before = {
        let (_, db_arc) = state.active_db().unwrap();
        let db = db_arc.read().unwrap();
        db.db_snapshot_sig()
    };

    // 1. Auto-save on Compare Subjects (`save: true, transposed: true`)
    let cmp_resp: Value = client
        .post(format!("{base_url}/api/research/compare"))
        .header("X-H2N5-Token", tok)
        .json(&json!({
            "title": "AutoCompare",
            "subjects": [
                { "id": "pool", "label": "Pool", "spec": { "kind": "all" } }
            ],
            "stats": [
                { "stat_id": "VPIP", "label": "VPIP" },
                { "stat_id": "PFR", "label": "PFR" }
            ],
            "reference_subject_id": "pool",
            "max_sample_hands": 15,
            "transposed": true,
            "save": true,
            "folder": "CompareFolder/Sub"
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let cmp_auto_id = cmp_resp["saved_run_id"].as_i64().expect("compare saved_run_id");
    assert_eq!(cmp_resp["db_snapshot_sig"].as_str(), Some(db_sig_before.as_str()));

    let cmp_detail: Value = client
        .get(format!("{base_url}/api/research/{cmp_auto_id}"))
        .header("X-H2N5-Token", tok)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(cmp_detail["params"]["transposed"], true);
    assert_eq!(cmp_detail["params"]["subjects"][0]["id"], "pool");
    assert_eq!(cmp_detail["is_stale"], false);

    // 2. Compute Pots with `top_hands_limit: 0` + `save: true` -> auto-saved payload gets top hands from O(1) cache!
    let pots_req = json!({
        "subject": { "kind": "all" },
        "stack_basis": "effective",
        "top_hands_limit": 0,
        "max_bucket_sample_hands": 0,
        "save": true,
        "title": "AutoPots"
    });
    let pots_auto: Value = client
        .post(format!("{base_url}/api/research/pots-report"))
        .header("X-H2N5-Token", tok)
        .json(&pots_req)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let pots_auto_id = pots_auto["saved_run_id"].as_i64().expect("pots saved_run_id");
    let pots_auto_detail: Value = client
        .get(format!("{base_url}/api/research/{pots_auto_id}"))
        .header("X-H2N5-Token", tok)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        !pots_auto_detail["payload"]["pot_report"]["top_won"]
            .as_array()
            .unwrap()
            .is_empty(),
        "auto-saved pots report must enrich top_won from O(1) cache"
    );

    // 3. Instant snapshot Save (`POST /api/research/runs`) for `pots_report` with BOTH `pots_request` and `params.db_snapshot_sig`
    let instant_pots: Value = client
        .post(format!("{base_url}/api/research/runs"))
        .header("X-H2N5-Token", tok)
        .json(&json!({
            "title": "InstantPotsSnapshot",
            "kind": "pots_report",
            "folder": "Pots/Live",
            "params": { "db_snapshot_sig": db_sig_before },
            "pot_report": pots_auto["report"],
            "pots_request": {
                "subject": { "kind": "all" },
                "stack_basis": "effective",
                "top_hands_limit": 0,
                "max_bucket_sample_hands": 0
            }
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let instant_pots_id = instant_pots["run_id"].as_i64().unwrap();
    let instant_pots_detail: Value = client
        .get(format!("{base_url}/api/research/{instant_pots_id}"))
        .header("X-H2N5-Token", tok)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(instant_pots_detail["params"]["stack_basis"], "effective");
    assert_eq!(instant_pots_detail["params"]["subject"]["kind"], "all");
    assert_eq!(
        instant_pots_detail["params"]["db_snapshot_sig"].as_str(),
        Some(db_sig_before.as_str())
    );
    assert!(
        !instant_pots_detail["payload"]["pot_report"]["top_won"]
            .as_array()
            .unwrap()
            .is_empty(),
        "POST /api/research/runs must enrich empty top_won from O(1) cache"
    );

    // 4. Spins `save: true` flattened response + Instant Save (`POST /api/research/runs`) for `spin_report` & `subjects_compare`
    let spin_auto: Value = client
        .post(format!("{base_url}/api/research/spin-report"))
        .header("X-H2N5-Token", tok)
        .json(&json!({
            "subject": { "kind": "all" },
            "max_games_listed": 50,
            "save": true,
            "title": "AutoSpins"
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(spin_auto["tournaments_count"].as_u64().unwrap() >= 1);
    assert!(spin_auto["saved_run_id"].as_i64().is_some());
    assert_eq!(spin_auto["db_snapshot_sig"].as_str(), Some(db_sig_before.as_str()));

    let instant_spin_res = client
        .post(format!("{base_url}/api/research/runs"))
        .header("X-H2N5-Token", tok)
        .json(&json!({
            "title": "InstantSpins",
            "kind": "spin_report",
            "folder": "",
            "params": { "subject": { "kind": "all" } },
            "payload": spin_auto
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(instant_spin_res.status(), 200);

    let instant_cmp_res = client
        .post(format!("{base_url}/api/research/runs"))
        .header("X-H2N5-Token", tok)
        .json(&json!({
            "title": "InstantCompare",
            "kind": "subjects_compare",
            "folder": "",
            "params": { "transposed": false },
            "payload": cmp_resp["payload"]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(instant_cmp_res.status(), 200);

    // 5. AntiFraud Screening & Similarity `save: true` auto-save
    let af_run: Value = client
        .post(format!("{base_url}/api/antifraud/run"))
        .header("X-H2N5-Token", tok)
        .json(&json!({
            "custom_profile_json": serde_json::to_string(&minimal_vpip_profile()).unwrap(),
            "min_hands": 1,
            "save": true,
            "title": "AutoScreening"
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(af_run["saved_run_id"].as_i64().is_some());

    let sim_run: Value = client
        .post(format!("{base_url}/api/antifraud/similarity"))
        .header("X-H2N5-Token", tok)
        .json(&json!({
            "min_hands": 1,
            "top_pairs": 50,
            "include_detectors": true,
            "save": true,
            "scan_limit": 60,
            "title": "AutoClones"
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let sim_id = sim_run["saved_run_id"].as_i64().expect("similarity saved_run_id");

    // Verify `antifraud_similarity` instant save
    let sim_instant = client
        .post(format!("{base_url}/api/research/runs"))
        .header("X-H2N5-Token", tok)
        .json(&json!({
            "title": "InstantClones",
            "kind": "antifraud_similarity",
            "folder": "AF",
            "params": { "scan_limit": 60 },
            "payload": sim_run
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(sim_instant.status(), 200);

    // 6. AntiFraud `clear`-tail trimming on save (> 2,000 `clear` rows trimmed, 100% non-clear + marked preserved)
    let mut big_roster = Vec::with_capacity(2_505);
    for idx in 0..2_500 {
        big_roster.push(json!({
            "player_id": 1000 + idx,
            "room": "pokerstars",
            "player_name": format!("Clear_{idx}"),
            "hands": 100,
            "vpip_pct": 22.0,
            "pfr_pct": 18.0,
            "bb_per_100": 1.0,
            "ev_bb_per_100": 1.0,
            "verdict": "clear",
            "needs_review": false,
            "reduce_passed": false,
            "prove_hits": 0,
            "veto_triggered": false,
            "score": 0.0,
            "why": "",
            "values": {},
            "reasons": [],
            "evidence_hand_uids": [],
            "mark": if idx == 2_499 { Value::String("review".into()) } else { Value::Null },
            "note": ""
        }));
    }
    big_roster.push(json!({
        "player_id": 9001, "room": "pokerstars", "player_name": "ReviewBot", "hands": 100,
        "verdict": "review", "needs_review": true, "reduce_passed": true, "prove_hits": 2,
        "veto_triggered": false, "score": 0.9, "why": "test", "values": {}, "reasons": [],
        "evidence_hand_uids": [1], "mark": null, "note": ""
    }));
    big_roster.push(json!({
        "player_id": 9002, "room": "pokerstars", "player_name": "WatchPlayer", "hands": 100,
        "verdict": "watch", "needs_review": false, "reduce_passed": true, "prove_hits": 1,
        "veto_triggered": false, "score": 0.5, "why": "watch", "values": {}, "reasons": [],
        "evidence_hand_uids": [], "mark": null, "note": ""
    }));
    big_roster.push(json!({
        "player_id": 9003, "room": "pokerstars", "player_name": "VetoedPlayer", "hands": 100,
        "verdict": "vetoed", "needs_review": false, "reduce_passed": true, "prove_hits": 1,
        "veto_triggered": true, "score": 0.2, "why": "veto", "values": {}, "reasons": [],
        "evidence_hand_uids": [], "mark": null, "note": ""
    }));

    let trimmed_save: Value = client
        .post(format!("{base_url}/api/research/runs"))
        .header("X-H2N5-Token", tok)
        .json(&json!({
            "title": "TrimmedScreening",
            "kind": "antifraud_run",
            "folder": "",
            "params": {},
            "payload": {
                "profile_id": "v5099_test",
                "profile_name": "Trim Test",
                "run_ms": 12.0,
                "evaluated_players": 2503,
                "flagged_for_review": 1,
                "needs_review": 1,
                "pool_summary": { "n_players": 2503, "mean_hands": 100.0, "min_hands": 100, "max_hands": 100, "sigma_hands": 0.0 },
                "roster": big_roster
            }
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let trimmed_id = trimmed_save["run_id"].as_i64().unwrap();
    let trimmed_detail: Value = client
        .get(format!("{base_url}/api/research/{trimmed_id}"))
        .header("X-H2N5-Token", tok)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let stored_roster = trimmed_detail["payload"]["roster"].as_array().unwrap();
    // 2000 unmarked clear + 1 marked clear (idx 2499) + 3 non-clear (review, watch, vetoed) = 2004
    assert_eq!(stored_roster.len(), 2004);
    assert_eq!(trimmed_detail["payload"]["roster_truncated_clear"], 499);
    assert!(stored_roster.iter().any(|r| r["player_name"] == "Clear_2499"));
    assert!(stored_roster.iter().any(|r| r["player_name"] == "ReviewBot"));
    assert!(stored_roster.iter().any(|r| r["player_name"] == "WatchPlayer"));
    assert!(stored_roster.iter().any(|r| r["player_name"] == "VetoedPlayer"));

    // 7. Validation rejections (empty title, >240 char title, invalid kind, >32 MiB payload)
    for (title, kind, status_desc) in [
        ("   ".to_string(), "spin_report", "empty title"),
        ("X".repeat(241), "spin_report", "title > 240"),
        ("Valid".to_string(), "bad kind!", "invalid kind"),
    ] {
        let bad = client
            .post(format!("{base_url}/api/research/runs"))
            .header("X-H2N5-Token", tok)
            .json(&json!({ "title": title, "kind": kind, "payload": {} }))
            .send()
            .await
            .unwrap();
        assert_eq!(bad.status(), 400, "expected 400 for {status_desc}");
    }

    // Direct handler call for 32 MiB serialized limit (`params_json + payload_json > 32 MiB`)
    let oversized_str = "A".repeat(33 * 1024 * 1024);
    let oversized_err = save_research_run(
        State(state.clone()),
        Json(SaveResearchRunRequest {
            title: "TooBig".into(),
            kind: "spin_report".into(),
            folder: String::new(),
            expected_db_uuid: None,
            params: json!({}),
            payload: json!({ "blob": oversized_str }),
            pot_report: None,
            pots_request: None,
        }),
    )
    .await;
    assert!(oversized_err.is_err(), "> 32 MiB snapshot must be rejected");

    // 8. `list_research_run_summaries` omits `payload_json` while HTTP `GET /api/research` returns signatures
    {
        let (_, db_arc) = state.active_db().unwrap();
        let db = db_arc.read().unwrap();
        let summaries = db.list_research_run_summaries(None, 50, 0).unwrap();
        assert!(!summaries.is_empty());
        for s in &summaries {
            assert!(
                s.payload_json.is_empty(),
                "summary listing must omit payload_json"
            );
            assert!(
                s.params_json.contains("db_snapshot_sig"),
                "params_json must retain db_snapshot_sig"
            );
        }
        let full = db.list_research_runs(None, 50, 0).unwrap();
        assert!(full.iter().any(|r| !r.payload_json.is_empty()));
    }

    let list_http: Value = client
        .get(format!("{base_url}/api/research?limit=50"))
        .header("X-H2N5-Token", tok)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        list_http["current_db_snapshot_sig"].as_str(),
        Some(db_sig_before.as_str())
    );
    assert!(list_http["runs"].as_array().unwrap().len() >= 8);

    // 9. Staleness flips `false -> true` after ingesting one more hand
    let pre_stale: Value = client
        .get(format!("{base_url}/api/research/{sim_id}"))
        .header("X-H2N5-Token", tok)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(pre_stale["is_stale"], false);

    let extra_hh = "\
PokerStars Hand #100003: Hold'em No Limit ($0.50/$1.00 USD) - 2026/12/01 10:15:00 UTC
Table 'CashAlpha' 6-max Seat #1 is the button
Seat 1: Hero ($100.00 in chips)
Seat 2: VillainA ($100.00 in chips)
Hero: posts small blind $0.50
VillainA: posts big blind $1.00
*** HOLE CARDS ***
Dealt to Hero [7d 2c]
Hero: folds
Uncalled bet ($0.50) returned to VillainA
VillainA collected $1.00 from pot
*** SUMMARY ***
Total pot $1.00 | Rake $0";
    let mut ch3 = canonicalize_and_verify(parse_hand_auto(extra_hh).unwrap(), 100003, 2).unwrap();
    enrich_hand(&mut ch3);
    {
        let (_, db_arc) = state.active_db().unwrap();
        let mut db = db_arc.write().unwrap();
        db.ingest_hands("v5099_extra.txt", vec![ch3], vec![]).unwrap();
    }

    let post_stale: Value = client
        .get(format!("{base_url}/api/research/{sim_id}"))
        .header("X-H2N5-Token", tok)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(post_stale["is_stale"], true);
    assert_ne!(
        post_stale["current_db_snapshot_sig"].as_str(),
        post_stale["db_snapshot_sig"].as_str()
    );
}

#[tokio::test]
async fn v5099_http_save_research_run_accepts_over_2mib_and_caps_over_32mib() {
    let (state, _db_path, _tmp) = setup_state_and_hands("http_limit");
    let base_url = spawn_test_server(state).await;
    let client = Client::new();
    let tok = "v5099_test_token";

    // Over Axum's 2 MiB default limit (~3 MiB JSON body) must succeed with 200 OK
    let big_blob = "x".repeat(3 * 1024 * 1024);
    let resp_3mb = client
        .post(format!("{base_url}/api/research/runs"))
        .header("X-H2N5-Token", tok)
        .json(&json!({
            "title": "LargeHttpSnapshot3MB",
            "kind": "subjects_compare",
            "payload": { "blob": big_blob },
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp_3mb.status(),
        reqwest::StatusCode::OK,
        "POST /api/research/runs > 2 MiB must not return 413"
    );
    let saved: Value = resp_3mb.json().await.unwrap();
    let saved_id = saved["run_id"].as_i64().unwrap();
    assert!(saved_id > 0);
    let get_3mb = client
        .get(format!("{base_url}/api/research/{saved_id}"))
        .header("X-H2N5-Token", tok)
        .send()
        .await
        .unwrap();
    assert_eq!(get_3mb.status(), reqwest::StatusCode::OK);

    // Over configured 32 MiB ceiling (~33 MiB raw JSON body) must be rejected cleanly
    let huge_blob = "y".repeat(33 * 1024 * 1024);
    let body_33mb = serde_json::to_vec(&json!({
        "title": "TooLargeHttpSnapshot33MB",
        "kind": "subjects_compare",
        "payload": { "blob": huge_blob },
    }))
    .unwrap();
    match client
        .post(format!("{base_url}/api/research/runs"))
        .header("X-H2N5-Token", tok)
        .header("Content-Type", "application/json")
        .body(body_33mb)
        .send()
        .await
    {
        Ok(resp_33mb) => assert!(
            resp_33mb.status() == reqwest::StatusCode::PAYLOAD_TOO_LARGE
                || resp_33mb.status() == reqwest::StatusCode::BAD_REQUEST,
            "POST /api/research/runs > 32 MiB should be rejected (got {})",
            resp_33mb.status()
        ),
        // On Windows loopback, Axum rejects >32 MiB immediately before draining the upload,
        // so hyper/reqwest can observe WSAECONNABORTED / BrokenPipe while still writing the body.
        Err(err) => assert!(
            err.is_request(),
            "unexpected non-request transport error for > 32 MiB payload: {err:?}"
        ),
    }
    let after_runs: Value = client
        .get(format!("{base_url}/api/research"))
        .header("X-H2N5-Token", tok)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let leaked = after_runs["runs"]
        .as_array()
        .unwrap()
        .iter()
        .any(|r| r["title"].as_str() == Some("TooLargeHttpSnapshot33MB"));
    assert!(!leaked, "rejected > 32 MiB payload must not be persisted");
}
