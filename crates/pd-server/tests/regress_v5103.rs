//! Wave v5.0.103 server regression tests (`A4`, `S01`, `S02`, `S04`, `D-01`, `S08`, `S11`, `S12`, `S14`, `S15`, `S16`, `S17`, `S19`).

use axum::routing::{get, post};
use axum::{Json, Router};
use pd_equity::classify::enrich_hand;
use pd_model::{canonicalize_and_verify, Room};
use pd_parsers::parse_hand_auto;
use pd_server::build_router;
use pd_server::handlers_auto_import::run_auto_import_cycle;
use pd_server::state::{AppState, ServerConfig};
use pd_storage::{IngestOptions, SETTING_AUTO_IMPORT_CONFIG, SETTING_BULOCHKA_API_KEY, SETTING_BULOCHKA_BASE_URL};
use reqwest::Client;
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use tokio::net::TcpListener;

static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDir(PathBuf);
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn new_state(tag: &str, token: &str) -> (Arc<AppState>, PathBuf, TempDir) {
    let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "pd_srv_v5103_{tag}_{}_{seq}",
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
    state.set_api_token(Some(token.to_string()));
    (state, dir.clone(), TempDir(dir))
}

async fn spawn_server(state: Arc<AppState>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = build_router(state);
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}")
}

fn sample_ps_cash(hand_id: u64, table: &str, hero: &str, villain: &str, bet_to: &str) -> String {
    format!(
        "PokerStars Hand #{hand_id}: Hold'em No Limit ($0.50/$1.00 USD) - 2026/12/01 10:00:{:02} UTC\n\
         Table '{table}' 6-max Seat #1 is the button\n\
         Seat 1: {hero} ($100.00 in chips)\n\
         Seat 2: {villain} ($100.00 in chips)\n\
         {hero}: posts small blind $0.50\n\
         {villain}: posts big blind $1.00\n\
         *** HOLE CARDS ***\n\
         Dealt to {hero} [As Ks]\n\
         {hero}: raises ${} to ${bet_to}\n\
         {villain}: folds\n\
         Uncalled bet (${}) returned to {hero}\n\
         {hero} collected $2.00 from pot\n\
         *** SUMMARY ***\n\
         Total pot $2.00 | Rake $0\n",
        (hand_id % 50) + 1,
        "2.00",
        "1.50"
    )
}

fn ingest_raws(db_path: &Path, state: &Arc<AppState>, tag: &str, raws: &[&str]) {
    let (_p, db_arc) = state.open_or_create_db(db_path, true, true).unwrap();
    let hands: Vec<_> = raws
        .iter()
        .enumerate()
        .map(|(i, raw)| {
            let mut ch = canonicalize_and_verify(parse_hand_auto(raw).unwrap(), (i + 1) as u64, 1).unwrap();
            enrich_hand(&mut ch);
            ch
        })
        .collect();
    let mut db = db_arc.write().unwrap();
    let _ = db.ingest_hands(tag, hands, vec![]).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a4_batch_raw_export_matches_legacy_get_hand_by_uid_parity() {
    let tok = "tok_a4";
    let (state, dir, _guard) = new_state("a4", tok);
    let db_path = dir.join("a4.pddb");
    let h1 = sample_ps_cash(10001, "ExportA", "Hero", "Villain1", "2.50");
    let h2 = sample_ps_cash(10002, "ExportB", "Hero", "Villain1", "2.50");
    ingest_raws(&db_path, &state, "a4.txt", &[&h1, &h2]);

    {
        let (_, db_arc) = state.active_db().unwrap();
        let db = db_arc.read().unwrap();
        let batch = db.read_raw_hands_batch_for_export(&[2, 1, 999]).unwrap();
        assert_eq!(batch.len(), 3);
        assert_eq!(batch[2], None, "non-existent UID must map to None");
        let legacy1 = db.get_hand_by_uid(1).unwrap().unwrap().raw_text;
        let legacy2 = db.get_hand_by_uid(2).unwrap().unwrap().raw_text;
        assert_eq!(batch[0].as_ref().and_then(|o| o.as_deref()), Some(legacy2.as_str()));
        assert_eq!(batch[1].as_ref().and_then(|o| o.as_deref()), Some(legacy1.as_str()));
    }

    let base = spawn_server(state).await;
    let client = Client::new();
    let dl = client
        .post(format!("{base}/api/hands/export/download"))
        .header("X-H2N5-Token", tok)
        .json(&json!({
            "source_mode": "db",
            "format": "original",
            "output_mode": "single_txt"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(dl.status(), 200);
    let text = dl.text().await.unwrap();
    assert!(text.contains("PokerStars Hand #10001"));
    assert!(text.contains("PokerStars Hand #10002"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn s01_s14_db_uuid_conflicts_on_rollback_and_research_runs() {
    let tok = "tok_s01_s14";
    let (state, dir, _guard) = new_state("s01_s14", tok);
    let db_a = dir.join("db_a.pddb");
    let db_b = dir.join("db_b.pddb");

    let a1 = sample_ps_cash(20001, "TabA", "HeroA", "VilA", "2.50");
    let b1 = sample_ps_cash(20002, "TabB1", "HeroB", "VilB", "2.50");
    let b2 = sample_ps_cash(20003, "TabB2", "HeroB", "VilB", "2.50");

    ingest_raws(&db_a, &state, "a.txt", &[&a1]);
    let uuid_a = {
        let (_, arc) = state.active_db().unwrap();
        let db = arc.read().unwrap();
        let rec = db
            .create_research_run_in_folder("RunFromA", "table", "", "native", "{}", "{\"v\":\"A\"}", "")
            .unwrap();
        assert_eq!(rec.run_id, 1);
        db.db_uuid().to_string()
    };

    ingest_raws(&db_b, &state, "b.txt", &[&b1, &b2]);
    let uuid_b = {
        let (_, arc) = state.active_db().unwrap();
        let db = arc.read().unwrap();
        let rec = db
            .create_research_run_in_folder("RunFromB", "table", "", "native", "{}", "{\"v\":\"B\"}", "")
            .unwrap();
        assert_eq!(rec.run_id, 1);
        db.db_uuid().to_string()
    };
    assert_ne!(uuid_a, uuid_b);

    let base = spawn_server(state.clone()).await;
    let client = Client::new();

    // Active DB is B. Stale `GET /api/uploads` from A had `uuid_a`.
    let up_b: Value = client
        .get(format!("{base}/api/uploads"))
        .header("X-H2N5-Token", tok)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(up_b["db_uuid"].as_str(), Some(uuid_b.as_str()));
    assert!(up_b["manifest_generation"].is_u64());

    // S01: Rollback WITHOUT `expected_db_uuid` or WITH stale `uuid_a` must 409 Conflict!
    for bad_body in [json!({}), json!({ "expected_db_uuid": uuid_a })] {
        let res = client
            .post(format!("{base}/api/uploads/1/rollback"))
            .header("X-H2N5-Token", tok)
            .json(&bad_body)
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 409, "stale/missing expected_db_uuid rollback must return 409: {bad_body}");
    }
    assert_eq!(state.active_db().unwrap().1.read().unwrap().fast_live_hand_count(), 2);

    // S14: Fetching or exporting run_id=1 while sending `expected_db_uuid = uuid_a` MUST 409 Conflict!
    let get_stale = client
        .get(format!("{base}/api/research/1?expected_db_uuid={uuid_a}"))
        .header("X-H2N5-Token", tok)
        .send()
        .await
        .unwrap();
    assert_eq!(get_stale.status(), 409, "stale get_research_run must return 409");

    let exp_stale = client
        .get(format!("{base}/api/research/1/export?expected_db_uuid={uuid_a}"))
        .header("X-H2N5-Token", tok)
        .send()
        .await
        .unwrap();
    assert_eq!(exp_stale.status(), 409, "stale export_research_run must return 409");

    let get_ok = client
        .get(format!("{base}/api/research/1?expected_db_uuid={uuid_b}"))
        .header("X-H2N5-Token", tok)
        .send()
        .await
        .unwrap();
    assert_eq!(get_ok.status(), 200);
    assert_eq!(get_ok.json::<Value>().await.unwrap()["title"], "RunFromB");

    // Matching expected_db_uuid rolls back B upload 1 cleanly.
    let ok_rb = client
        .post(format!("{base}/api/uploads/1/rollback"))
        .header("X-H2N5-Token", tok)
        .json(&json!({ "expected_db_uuid": uuid_b }))
        .send()
        .await
        .unwrap();
    assert_eq!(ok_rb.status(), 200);
    assert_eq!(ok_rb.json::<Value>().await.unwrap()["rolled_back"], true);
    assert_eq!(state.active_db().unwrap().1.read().unwrap().fast_live_hand_count(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn s02_s15_s16_auto_import_cancel_db_recreate_and_upload_cleanup() {
    let tok = "tok_s02_s16";
    let (state, dir, _guard) = new_state("s02_s16", tok);
    let watch_dir = dir.join("watch");
    fs::create_dir_all(&watch_dir).unwrap();
    let hh_file = watch_dir.join("auto_hand.txt");
    fs::write(&hh_file, sample_ps_cash(30001, "AutoT", "AutoHero", "AutoVil", "2.50")).unwrap();
    if let Ok(f) = fs::OpenOptions::new().write(true).open(&hh_file) {
        let _ = f.set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(10));
    }

    let db_path = dir.join("recreate.pddb");
    let (_, db_arc_1) = state.open_or_create_db(&db_path, true, true).unwrap();
    let uuid_1 = db_arc_1.read().unwrap().db_uuid().to_string();

    {
        let mut g = state.global_config.lock().unwrap();
        let cfg_json = json!({
            "enabled": true,
            "poll_interval_secs": 15,
            "folders": [{
                "id": "f1",
                "label": "Watch1",
                "path": watch_dir.display().to_string(),
                "enabled": true,
                "store_raw_text": false,
                "target_db_path": null
            }]
        })
        .to_string();
        g.set_setting(SETTING_AUTO_IMPORT_CONFIG, &cfg_json).unwrap();
    }

    // S02: Shutting down before read returns skipped/cancelled AND must NEVER mark file as `seen`.
    state.auto_import.shutdown.store(true, Ordering::Release);
    let cancelled = run_auto_import_cycle(&state, true);
    assert_eq!(cancelled.hands_inserted, 0);
    state.auto_import.shutdown.store(false, Ordering::Release);

    let after_cancel = run_auto_import_cycle(&state, true);
    assert_eq!(
        after_cancel.hands_inserted, 1,
        "cancelled cycle must leave file unmarked so retry imports it (inserted={})",
        after_cancel.hands_inserted
    );

    // S16: Recreate a brand-new empty DB at the EXACT same path -> new `db_uuid` -> MUST re-import same file!
    drop(db_arc_1);
    let db_b_tmp = dir.join("temp_other.pddb");
    let _ = state.open_or_create_db(&db_b_tmp, true, true).unwrap();
    state.delete_database(&db_path).unwrap();

    let (_, db_arc_2) = state.open_or_create_db(&db_path, true, true).unwrap();
    let uuid_2 = db_arc_2.read().unwrap().db_uuid().to_string();
    assert_ne!(uuid_1, uuid_2);

    let after_recreate = run_auto_import_cycle(&state, true);
    assert_eq!(
        after_recreate.hands_inserted, 1,
        "recreated DB at same path with new db_uuid must NOT inherit old `seen` (inserted={})",
        after_recreate.hands_inserted
    );

    // S15: Cancelling a streaming upload on finalize error frees `active_uploads` cleanly so rollback/compact aren't stuck Busy.
    {
        let mut db = db_arc_2.write().unwrap();
        let uid_bad = db.begin_streaming_upload("bad.txt", IngestOptions::default()).unwrap();
        db.cancel_streaming_upload(uid_bad, false).unwrap();
        assert!(db.compact_segments().is_ok(), "compaction must not hit Busy after cancelled streaming upload");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn s04_d01_sync_cabinet_never_uploads_hh_and_ask_checks_expected_db_uuid() {
    let eval_calls = Arc::new(AtomicUsize::new(0));
    let eval_calls_srv = Arc::clone(&eval_calls);
    let mock_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mock_base = format!("http://{}", mock_listener.local_addr().unwrap());

    let mock_app = Router::new()
        .route(
            "/api/v1/me",
            get(|| async {
                Json(json!({
                    "ok": true,
                    "auth_kind": "api_key",
                    "key_last4": "0401",
                    "hands_left": 50000,
                    "hands_held": 0,
                    "credits_balance": 20,
                    "credits_held": 0,
                    "plan": { "kind": "pro", "name": "Pro", "expires_at": "2026-12-31T00:00:00Z", "renews": true },
                    "coach_mode": false
                }))
            }),
        )
        .route(
            "/api/v1/cabinet",
            get(|| async {
                Json(json!({
                    "ok": true,
                    "role": "street",
                    "target": "hero_s04",
                    "label": "HeroS04",
                    "school_auto_upload": false,
                    "total_hands": 1,
                    "first_day": "2026-12-01",
                    "last_day": "2026-12-01",
                    "last_hand_at": 1796000000000i64,
                    "days": {},
                    "months": []
                }))
            }),
        )
        .route(
            "/api/v1/cabinet/mistakes",
            get(|| async {
                Json(json!({
                    "ok": true,
                    "month": "2026-12",
                    "threshold": "20",
                    "total": 1,
                    "offset": 0,
                    "returned": 1,
                    "has_more": false,
                    "next_offset": Value::Null,
                    "size_lo": [0.0, 0.3, 0.5, 0.8, 1.2],
                    "size_hi": [0.3, 0.5, 0.8, 1.2, 9.9],
                    "mistakes": [{
                        "hand_id": "40001",
                        "room": "PokerStars",
                        "nick": "HeroS04",
                        "flag_key": "fk_s04",
                        "done": false,
                        "starred": false,
                        "zone": "<10%",
                        "hero_action": "check",
                        "models_consensus": "raise",
                        "hero_action_prob_avg": 0.05,
                        "hero_dec_index": 1,
                        "topic": "RvBB",
                        "decision": "cbet_ip",
                        "spot": { "street": "flop", "pot_bb": 4.5, "to_call_bb": 0.0 },
                        "models": [{ "model": "Glum", "fold": 0.0, "check": 0.05, "call": 0.0, "raise": 0.95, "allin": 0.0, "raise_size_pot": 0.33, "bins": [0.1,0.8,0.1,0.0,0.0] }]
                    }]
                }))
            }),
        )
        .route(
            "/api/v1/hands/evaluate",
            post(move || {
                let c = Arc::clone(&eval_calls_srv);
                async move {
                    c.fetch_add(1, Ordering::SeqCst);
                    Json(json!({ "ok": true }))
                }
            }),
        );
    tokio::spawn(async move {
        let _ = axum::serve(mock_listener, mock_app).await;
    });

    let tok = "tok_s04";
    let (state, dir, _guard) = new_state("s04_d01", tok);
    let db_path = dir.join("s04.pddb");
    let raw_hh = sample_ps_cash(40001, "CabinetT", "HeroS04", "VillainS04", "2.50");
    ingest_raws(&db_path, &state, "s04.txt", &[&raw_hh]);
    let db_uuid = state.active_db().unwrap().1.read().unwrap().db_uuid().to_string();

    {
        let mut g = state.global_config.lock().unwrap();
        g.set_setting(SETTING_BULOCHKA_API_KEY, "vyk_s04_test_0123456789abcdef").unwrap();
        g.set_setting(SETTING_BULOCHKA_BASE_URL, &mock_base).unwrap();
    }

    let base = spawn_server(state).await;
    let client = Client::new();

    let sync_res = client
        .post(format!("{base}/api/bulochka/vychitka/sync-cabinet"))
        .header("X-H2N5-Token", tok)
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(sync_res.status(), 200);
    tokio::time::sleep(std::time::Duration::from_millis(120)).await;
    assert_eq!(
        eval_calls.load(Ordering::SeqCst),
        0,
        "S04: sync-cabinet must NEVER trigger outbound POST /api/v1/hands/evaluate HH uploads"
    );

    // D-01 & P1#12: Hand detail + Hand state expose db_uuid; switching DB or omitting/mismatching expected_db_uuid must 409!
    let hd: Value = client
        .get(format!("{base}/api/hands/1"))
        .header("X-H2N5-Token", tok)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(hd["db_uuid"].as_str(), Some(db_uuid.as_str()));

    let hs: Value = client
        .get(format!("{base}/api/bulochka/hands/1?expected_db_uuid={db_uuid}"))
        .header("X-H2N5-Token", tok)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(hs["db_uuid"].as_str(), Some(db_uuid.as_str()));

    let stale_state = client
        .get(format!("{base}/api/bulochka/hands/1?expected_db_uuid=00000000-0000-0000-0000-000000000000"))
        .header("X-H2N5-Token", tok)
        .send()
        .await
        .unwrap();
    assert_eq!(stale_state.status(), 409, "stale expected_db_uuid on hand state must fail 409");

    for bad_ask in [
        json!({ "question": "Check line", "expected_db_uuid": "00000000-0000-0000-0000-000000000000" }),
        json!({ "question": "Check line", "expected_db_uuid": null }),
        json!({ "question": "Check line" }),
    ] {
        let stale_ask = client
            .post(format!("{base}/api/bulochka/hands/1/ask"))
            .header("X-H2N5-Token", tok)
            .json(&bad_ask)
            .send()
            .await
            .unwrap();
        assert_eq!(stale_ask.status(), 409, "P1#12 Ask with missing/stale expected_db_uuid must fail 409: {bad_ask}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn s08_s11_s12_s19_compare_validation_dirty_af_and_stale_pots_save() {
    let tok = "tok_s08_s19";
    let (state, dir, _guard) = new_state("s08_s19", tok);
    let db_path = dir.join("s08_s19.pddb");

    // 2 hands: Alpha opens SB in hand 1 and folds SB in hand 2 -> 2 hands, VPIP=50%.
    let hh1 = "\
PokerStars Hand #50001: Hold'em No Limit ($0.50/$1.00 USD) - 2026/12/01 10:00:01 UTC
Table 'R1' 6-max Seat #1 is the button
Seat 1: Alpha ($100.00 in chips)
Seat 2: Bravo ($100.00 in chips)
Alpha: posts small blind $0.50
Bravo: posts big blind $1.00
*** HOLE CARDS ***
Dealt to Alpha [As Ks]
Alpha: raises $2.00 to $2.50
Bravo: folds
Uncalled bet ($1.50) returned to Alpha
Alpha collected $2.00 from pot
*** SUMMARY ***
Total pot $2.00 | Rake $0
";
    let hh2 = "\
PokerStars Hand #50002: Hold'em No Limit ($0.50/$1.00 USD) - 2026/12/01 10:00:02 UTC
Table 'R1' 6-max Seat #1 is the button
Seat 1: Alpha ($100.00 in chips)
Seat 2: Bravo ($100.00 in chips)
Alpha: posts small blind $0.50
Bravo: posts big blind $1.00
*** HOLE CARDS ***
Alpha: folds
Uncalled bet ($0.50) returned to Bravo
Bravo collected $1.00 from pot
*** SUMMARY ***
Total pot $1.00 | Rake $0
";
    ingest_raws(&db_path, &state, "s08_seed.txt", &[hh1, hh2]);
    let base = spawn_server(state.clone()).await;
    let client = Client::new();

    // S08: Reject blank subject id, duplicate subject id, and unknown reference_subject_id with 400 (0 rows saved).
    for bad_req in [
        json!({
            "subjects": [{ "id": "   ", "spec": { "kind": "all" } }],
            "stats": [{ "stat_id": "VPIP" }],
            "save": true
        }),
        json!({
            "subjects": [
                { "id": "x", "spec": { "kind": "all" } },
                { "id": "x", "spec": { "kind": "all" } }
            ],
            "stats": [{ "stat_id": "VPIP" }],
            "save": true
        }),
        json!({
            "subjects": [{ "id": "a", "spec": { "kind": "all" } }],
            "stats": [{ "stat_id": "VPIP" }],
            "reference_subject_id": "missing_id",
            "save": true
        }),
    ] {
        let r = client
            .post(format!("{base}/api/research/compare"))
            .header("X-H2N5-Token", tok)
            .json(&bad_req)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 400, "S08 invalid compare request must fail 400: {bad_req}");
    }
    assert!(
        state
            .active_db()
            .unwrap()
            .1
            .read()
            .unwrap()
            .list_research_run_summaries(Some("subjects_compare"), 10, 0)
            .unwrap()
            .is_empty()
    );

    // S11 & S12: Force dirty player_summary delta (+99 bogus hands on Alpha -> is_summary_dirty() == true),
    // then run custom profile (`minHands: 2`) with `min_hands: null, save: true`.
    let alpha_pid = state
        .active_db()
        .unwrap()
        .1
        .read()
        .unwrap()
        .resolve_player_id(Room::PokerStars, "Alpha")
        .unwrap()
        .unwrap();
    state
        .active_db()
        .unwrap()
        .1
        .write()
        .unwrap()
        .debug_force_summary_dirty_delta(alpha_pid, 99)
        .unwrap();

    let custom_prof = json!({
        "id": "s12-custom",
        "label": "S12 Screen",
        "room": "pokerstars",
        "minHands": 2,
        "statKeys": ["VPIP"],
        "values": { "vpip": { "statKey": "VPIP", "label": "VPIP" } },
        "layers": {
            "reduce": [{ "id": "r1", "valueKey": "vpip", "op": ">=", "value": 0.0 }],
            "prove": [],
            "veto": []
        }
    });
    // P2#4: Non-saved /api/antifraud/run MUST still return profile_sha256, profile_json, effective_rooms, profile_room_tag.
    let af_unsaved: Value = client
        .post(format!("{base}/api/antifraud/run"))
        .header("X-H2N5-Token", tok)
        .json(&json!({
            "custom_profile_json": custom_prof,
            "min_hands": 2,
            "save": false
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        af_unsaved["profile_sha256"].as_str().is_some_and(|s| s.len() == 64),
        "P2#4 unsaved antifraud response must include profile_sha256: {af_unsaved}"
    );
    assert!(af_unsaved["profile_json"].is_object());
    assert_eq!(af_unsaved["profile_room_tag"].as_str(), Some("pokerstars"));

    let af_res: Value = client
        .post(format!("{base}/api/antifraud/run"))
        .header("X-H2N5-Token", tok)
        .json(&json!({
            "custom_profile_json": custom_prof,
            "min_hands": null,
            "save": true
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    let alpha_row = af_res["roster"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["player_name"] == "Alpha")
        .unwrap();
    // 1/2 VPIP = 50% (NOT poisoned by dirty 99-hand delta!).
    assert_eq!(alpha_row["hands"].as_u64(), Some(2), "S11 dirty summary must report exact hands=2: {alpha_row}");
    assert_eq!(alpha_row["total_db_hands"].as_u64(), Some(2), "S11 dirty summary must report total_db_hands=2: {alpha_row}");
    assert!(
        (alpha_row["vpip_pct"].as_f64().unwrap() - 50.0).abs() < 0.01,
        "S11 dirty summary must fall back to exact segment scan even with <=2000 rows: {alpha_row}"
    );
    let saved_id = af_res["saved_run_id"].as_i64().unwrap();
    let run_detail: Value = client
        .get(format!("{base}/api/research/{saved_id}"))
        .header("X-H2N5-Token", tok)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        run_detail["title"].as_str().unwrap().contains("≥2 рук"),
        "S12 default title must use effective report.min_hands=2: {}",
        run_detail["title"]
    );
    assert_eq!(run_detail["params"]["min_hands"].as_u64(), Some(2));
    assert!(run_detail["params"]["profile_sha256"].as_str().is_some_and(|s| s.len() == 64));
    assert!(run_detail["params"]["profile_json"].is_object());
    assert_eq!(run_detail["params"]["profile_room_tag"].as_str(), Some("pokerstars"));

    // S19: Compute pots on snapshot A, import new hand to advance to snapshot B and warm index on B,
    // then save old snapshot A report with empty top lists -> must NOT enrich from snapshot B!
    let pots_a: Value = client
        .post(format!("{base}/api/research/pots-report"))
        .header("X-H2N5-Token", tok)
        .json(&json!({ "subject": { "kind": "all" } }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let sig_a = pots_a["db_snapshot_sig"].as_str().unwrap().to_string();
    let uuid_cur = pots_a["db_uuid"].as_str().unwrap().to_string();

    let hh3_big = "\
PokerStars Hand #50099: Hold'em No Limit ($0.50/$1.00 USD) - 2026/12/01 10:00:03 UTC
Table 'BigPotB' 6-max Seat #1 is the button
Seat 1: Alpha ($100.00 in chips)
Seat 2: Bravo ($100.00 in chips)
Alpha: posts small blind $0.50
Bravo: posts big blind $1.00
*** HOLE CARDS ***
Dealt to Alpha [As Ah]
Alpha: raises $2.00 to $2.50
Bravo: calls $1.50
*** FLOP *** [Kc 7d 2s]
Bravo: checks
Alpha: bets $5.00
Bravo: folds
Uncalled bet ($5.00) returned to Alpha
Alpha collected $5.00 from pot
*** SUMMARY ***
Total pot $5.00 | Rake $0
";
    ingest_raws(&db_path, &state, "s19_b.txt", &[&hh3_big]);

    // Warm B's pots index cache.
    let pots_b: Value = client
        .post(format!("{base}/api/research/pots-report"))
        .header("X-H2N5-Token", tok)
        .json(&json!({ "subject": { "kind": "all" } }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_ne!(sig_a, pots_b["db_snapshot_sig"].as_str().unwrap());

    // Submit old snapshot A with empty top_won/top_lost/largest_pots
    let mut old_report = pots_a["report"].clone();
    old_report["top_won"] = json!([]);
    old_report["top_lost"] = json!([]);
    old_report["largest_pots"] = json!([]);
    let saved_a: Value = client
        .post(format!("{base}/api/research/runs"))
        .header("X-H2N5-Token", tok)
        .json(&json!({
            "title": "OldSnapshotA",
            "kind": "pots_report",
            "expected_db_uuid": uuid_cur,
            "params": {
                "db_uuid": uuid_cur,
                "db_snapshot_sig": sig_a
            },
            "pot_report": old_report,
            "pots_request": { "subject": { "kind": "all" } }
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let saved_a_id = saved_a["run_id"].as_i64().unwrap();
    let detail_a: Value = client
        .get(format!("{base}/api/research/{saved_a_id}"))
        .header("X-H2N5-Token", tok)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    for list_key in ["top_won", "top_lost", "largest_pots"] {
        let len = detail_a["payload"]["pot_report"][list_key]
            .as_array()
            .map(|a| a.len())
            .unwrap_or(0);
        assert_eq!(
            len, 0,
            "S19: stale snapshot A save must NOT inject live snapshot B hands into {list_key}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn s17_per_consumer_popup_scopes_and_db_switch_eviction() {
    let tok = "tok_s17";
    let (state, dir, _guard) = new_state("s17", tok);
    let db_a = dir.join("s17_a.pddb");
    let db_b = dir.join("s17_b.pddb");
    let h1 = sample_ps_cash(60001, "PopA", "Alpha", "Bravo", "2.50");
    let h2 = sample_ps_cash(60002, "PopB", "Charlie", "Delta", "2.50");
    ingest_raws(&db_a, &state, "a.txt", &[&h1]);

    let base = spawn_server(state.clone()).await;
    let client = Client::new();

    let add_pop: Value = client
        .post(format!("{base}/api/popups/add-stat"))
        .header("X-H2N5-Token", tok)
        .json(&json!({
            "new_popup_name": "S17Popup",
            "new_page_title": "Main",
            "stat_id": "VPIP"
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let pid = add_pop["popup_id"].as_i64().unwrap();

    // Two concurrent unscoped requests (no X-H2N5-Client-Id) AND two different X-H2N5-Client-Id windows
    // evaluating the SAME `popup_id` for different subjects must ALL succeed (never cancel each other!).
    let (r1, r2) = tokio::join!(
        client
            .post(format!("{base}/api/popups/{pid}/evaluate"))
            .header("X-H2N5-Token", tok)
            .json(&json!({ "subject": { "kind": "all" } }))
            .send(),
        client
            .post(format!("{base}/api/popups/{pid}/evaluate"))
            .header("X-H2N5-Token", tok)
            .json(&json!({ "subject": { "kind": "room", "rooms": ["pokerstars"] } }))
            .send()
    );
    assert_eq!(r1.unwrap().status(), 200);
    assert_eq!(r2.unwrap().status(), 200);

    let (w1, w2) = tokio::join!(
        client
            .post(format!("{base}/api/popups/{pid}/evaluate"))
            .header("X-H2N5-Token", tok)
            .header("X-H2N5-Client-Id", "win-alpha")
            .json(&json!({ "subject": { "kind": "room", "rooms": ["ggpoker"] } }))
            .send(),
        client
            .post(format!("{base}/api/popups/{pid}/evaluate"))
            .header("X-H2N5-Token", tok)
            .header("X-H2N5-Client-Id", "win-beta")
            .json(&json!({ "subject": { "kind": "room", "rooms": ["888poker"] } }))
            .send()
    );
    assert_eq!(w1.unwrap().status(), 200);
    assert_eq!(w2.unwrap().status(), 200);

    // Switching active DB bumps `active_db_epoch` and evicts idle handle for `db_a`.
    let (_, _, locked_epoch) = state.active_db_with_epoch().unwrap();
    let epoch_before = state.active_db_epoch.load(Ordering::Acquire);
    assert_eq!(locked_epoch, epoch_before);
    ingest_raws(&db_b, &state, "b.txt", &[&h2]);
    let (_, _, epoch_after_atomic) = state.active_db_with_epoch().unwrap();
    let epoch_after = state.active_db_epoch.load(Ordering::Acquire);
    assert_eq!(epoch_after_atomic, epoch_after);
    assert!(epoch_after > epoch_before, "switching active DB must bump active_db_epoch");
    let (_, dbs) = state.list_registered_dbs().unwrap();
    assert_eq!(
        dbs.len(),
        1,
        "idle db_a must be evicted once active DB switches to db_b (registered={})",
        dbs.len()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn astra_r1_p1_10_marks_allow_ci_fallback_false_on_case_collision() {
    let tok = "tok_p1_10";
    let (state, dir, _guard) = new_state("p1_10", tok);
    let db_path = dir.join("p1_10.pddb");
    let h1 = sample_ps_cash(70001, "CaseT", "Ace", "ace", "2.50");
    ingest_raws(&db_path, &state, "p1_10.txt", &[&h1]);

    let base = spawn_server(state).await;
    let client = Client::new();

    // Mark only `Ace` while `ace` also exists in same room -> `allow_ci_fallback` MUST be false!
    let up = client
        .post(format!("{base}/api/marks"))
        .header("X-H2N5-Token", tok)
        .json(&json!({
            "room": "pokerstars",
            "player_name": "Ace",
            "mark": "review",
            "note": "Exact Ace note"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(up.status(), 200);

    // Also add an orphan mark for `SoloMissing` (no collision in players table) -> `allow_ci_fallback` MUST be true!
    let up2 = client
        .post(format!("{base}/api/marks"))
        .header("X-H2N5-Token", tok)
        .json(&json!({
            "room": "pokerstars",
            "player_name": "SoloMissing",
            "mark": "flagged",
            "note": "No collision"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(up2.status(), 200);

    let list: Value = client
        .get(format!("{base}/api/marks"))
        .header("X-H2N5-Token", tok)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let marks = list["marks"].as_array().unwrap();
    let ace_mark = marks.iter().find(|m| m["player_name"] == "Ace").unwrap();
    assert_eq!(
        ace_mark["allow_ci_fallback"].as_bool(),
        Some(false),
        "P1#10 existing case-colliding Ace/ace must forbid CI fallback: {ace_mark}"
    );
    let solo_mark = marks.iter().find(|m| m["player_name"] == "SoloMissing").unwrap();
    assert_eq!(
        solo_mark["allow_ci_fallback"].as_bool(),
        Some(true),
        "P1#10 non-colliding mark should keep allow_ci_fallback=true: {solo_mark}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn astra_r2_new_p2_05_unsaved_pots_report_aborts_on_active_db_switch() {
    let tok = "tok_new_p2_05";
    let (state, dir, _guard) = new_state("new_p2_05", tok);
    let db_a = dir.join("a.pddb");
    let db_b = dir.join("b.pddb");
    let h1 = sample_ps_cash(80001, "EpochA", "HeroA", "VillainA", "2.50");
    let h2 = sample_ps_cash(80002, "EpochB", "HeroB", "VillainB", "2.50");
    ingest_raws(&db_a, &state, "a.txt", &[&h1]);
    ingest_raws(&db_b, &state, "b.txt", &[&h2]);

    // Switch back to db_a as active DB, then hold its write lock while POST /api/research/pots-report (save: false) starts.
    let (_pa, db_a_arc) = state.open_or_create_db(&db_a, false, true).unwrap();
    let base = spawn_server(state.clone()).await;
    let client = Client::new();

    let write_guard = db_a_arc.write().unwrap();
    let req_task = tokio::spawn({
        let client = client.clone();
        let url = format!("{base}/api/research/pots-report");
        async move {
            client
                .post(url)
                .header("X-H2N5-Token", tok)
                .json(&json!({
                    "subject": { "kind": "room", "rooms": ["pokerstars"] },
                    "save": false
                }))
                .send()
                .await
                .unwrap()
        }
    });

    // Give the handler time to enter spawn_blocking and block on db_a_arc.read().
    tokio::time::sleep(std::time::Duration::from_millis(60)).await;
    // Switch active DB to db_b -> bumps active_db_epoch without locking db_a_arc.
    state.open_or_create_db(&db_b, false, true).unwrap();
    drop(write_guard);

    let resp = req_task.await.unwrap();
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    assert!(
        !status.is_success(),
        "NEW-P2-05 unsaved pots-report must abort cleanly on mid-flight DB switch instead of returning 200 stale db_a data (status={status}, body={body})"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r4_p1_02_compact_start_and_p1_10_players_graph_ev_overlay_parity() {
    let tok = "tok_r4_srv";
    let (state, dir, _guard) = new_state("r4_srv", tok);
    let db_path = dir.join("r4.pddb");
    let hidden_ps = "\
PokerStars Hand #910001: Hold'em No Limit ($0.50/$1.00 USD) - 2026/12/01 12:00:01 UTC
Table 'R4Exp' 6-max Seat #1 is the button
Seat 1: HeroR4 ($20.00 in chips)
Seat 2: VillainR4 ($20.00 in chips)
HeroR4: posts small blind $0.50
VillainR4: posts big blind $1.00
*** HOLE CARDS ***
Dealt to HeroR4 [Ah Ad]
HeroR4: calls $0.50
VillainR4: checks
*** FLOP *** [As 7d 2c]
VillainR4: checks
HeroR4: checks
*** TURN *** [As 7d 2c] [Ks]
VillainR4: bets $19.00 and is all-in
HeroR4: calls $19.00 and is all-in
*** RIVER *** [As 7d 2c Ks] [9h]
*** SHOW DOWN ***
HeroR4: shows [Ah Ad] (three of a kind, Aces)
HeroR4 collected $40.00 from pot
*** SUMMARY ***
Total pot $40.00 | Rake $0
Board [As 7d 2c Ks 9h]
";
    let full_ps = "\
PokerStars Hand #910001: Hold'em No Limit ($0.50/$1.00 USD) - 2026/12/01 12:00:01 UTC
Table 'R4Exp' 6-max Seat #1 is the button
Seat 1: HeroR4 ($20.00 in chips)
Seat 2: VillainR4 ($20.00 in chips)
HeroR4: posts small blind $0.50
VillainR4: posts big blind $1.00
*** HOLE CARDS ***
Dealt to HeroR4 [Ah Ad]
HeroR4: calls $0.50
VillainR4: checks
*** FLOP *** [As 7d 2c]
VillainR4: checks
HeroR4: checks
*** TURN *** [As 7d 2c] [Ks]
VillainR4: bets $19.00 and is all-in
HeroR4: calls $19.00 and is all-in
*** RIVER *** [As 7d 2c Ks] [9h]
*** SHOW DOWN ***
HeroR4: shows [Ah Ad] (three of a kind, Aces)
VillainR4: shows [Kh Kd] (three of a kind, Kings)
HeroR4 collected $40.00 from pot
*** SUMMARY ***
Total pot $40.00 | Rake $0
Board [As 7d 2c Ks 9h]
";
    ingest_raws(&db_path, &state, "u1.txt", &[hidden_ps]);
    ingest_raws(&db_path, &state, "u2.txt", &[full_ps]);
    let hero_pid = state
        .active_db()
        .unwrap()
        .1
        .read()
        .unwrap()
        .resolve_player_id(Room::PokerStars, "HeroR4")
        .unwrap()
        .unwrap();

    let base = spawn_server(state.clone()).await;
    let client = Client::new();

    // P1-10: POST /api/players/graph without hole-card filter (`only_with_hole_cards: false`) must return
    // overlaid ~19.0909 bb EV for both single-player and pool subjects.
    for subj in [json!({ "kind": "player", "player_id": hero_pid }), json!({ "kind": "all" })] {
        let gr: Value = client
            .post(format!("{base}/api/players/graph"))
            .header("X-H2N5-Token", tok)
            .json(&json!({ "subject": subj }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let ev_bb = gr["ev_bb"].as_f64().unwrap();
        assert!(
            (ev_bb - 19.0909).abs() < 0.05 || (subj["kind"] == "all" && ev_bb.abs() < 0.05),
            "graph ev_bb mismatch for subject={subj}: {ev_bb}"
        );
        if subj["kind"] == "player" {
            assert!(
                (ev_bb - 19.0909).abs() < 0.05,
                "Hero graph without hole-card filter must return overlaid ~19.0909 bb EV, got {ev_bb}"
            );
        }
    }

    // P1-02: Simulate deferred EV backfill pending (> 5,000 live overlays) on active DB (`ev_overlay_backfill_pending=true`),
    // verify GET /api/databases surfaces summary_dirty=true & ev_overlay_backfill_pending=true,
    // and verify POST /api/compact/start runs EV backfill before repacking cleanly.
    drop(client);
    {
        let (_, db_arc) = state.active_db().unwrap();
        let tmpl_h_raw = "\
PokerStars Hand #910500: Hold'em No Limit ($0.50/$1.00 USD) - 2026/12/01 12:05:00 UTC
Table 'R4Fill' 6-max Seat #1 is the button
Seat 1: FillA ($100.00 in chips)
Seat 2: FillB ($100.00 in chips)
FillA: posts small blind $0.50
FillB: posts big blind $1.00
*** HOLE CARDS ***
Dealt to FillA [As Ks]
FillA: raises $1.50 to $2.00
FillB: folds
Uncalled bet ($1.00) returned to FillA
FillA collected $2.00 from pot
*** SUMMARY ***
Total pot $2.00 | Rake $0
";
        let tmpl_r_raw = "\
PokerStars Hand #910500: Hold'em No Limit ($0.50/$1.00 USD) - 2026/12/01 12:05:00 UTC
Table 'R4Fill' 6-max Seat #1 is the button
Seat 1: FillA ($100.00 in chips)
Seat 2: FillB ($100.00 in chips)
FillA: posts small blind $0.50
FillB: posts big blind $1.00
*** HOLE CARDS ***
Dealt to FillA [As Ks]
FillA: raises $1.50 to $2.00
FillB: folds
Uncalled bet ($1.00) returned to FillA
FillA collected $2.00 from pot
*** SHOW DOWN ***
FillB: shows [7c 7d]
*** SUMMARY ***
Total pot $2.00 | Rake $0
";
        let mut ch_h = canonicalize_and_verify(parse_hand_auto(tmpl_h_raw).unwrap(), 10, 1).unwrap();
        enrich_hand(&mut ch_h);
        let mut ch_r = canonicalize_and_verify(parse_hand_auto(tmpl_r_raw).unwrap(), 10, 1).unwrap();
        enrich_hand(&mut ch_r);
        let mut batch_h = Vec::with_capacity(5_001);
        let mut batch_r = Vec::with_capacity(5_001);
        for i in 0..5_001usize {
            let dk = 920_000 + i as u64;
            let mut a = ch_h.clone();
            a.hand_rec.dedup_key = dk;
            a.room_hand_id = dk.to_string();
            batch_h.push(a);
            let mut b = ch_r.clone();
            b.hand_rec.dedup_key = dk;
            b.room_hand_id = dk.to_string();
            batch_r.push(b);
        }
        let mut db = db_arc.write().unwrap();
        db.ingest_hands("fill_h.txt", batch_h, vec![]).unwrap();
        db.ingest_hands("fill_r.txt", batch_r, vec![]).unwrap();
    }
    // Close active DB via sibling DB, strip ev_overlay.log & rebuild summary with EV=20.0 via public Database API,
    // then mark ev_overlay_backfill_pending=true (> 5,000 overlays keeps it deferred on open!).
    let sibling_p = dir.join("sib.pddb");
    ingest_raws(&sibling_p, &state, "sib.txt", &[&sample_ps_cash(910009, "Sib", "SA", "SB", "2.50")]);
    let _ = fs::remove_file(db_path.join("ev_overlay.log"));
    let mut mf: serde_json::Value =
        serde_json::from_slice(&fs::read(db_path.join("manifest.json")).unwrap()).unwrap();
    if let Some(obj) = mf.as_object_mut() {
        obj.insert("ev_overlay_committed_count".into(), json!(0));
        obj.insert("ev_overlay_backfill_pending".into(), json!(false));
    }
    fs::write(db_path.join("manifest.json"), serde_json::to_vec_pretty(&mf).unwrap()).unwrap();
    {
        let mut raw_db = pd_storage::Database::open_or_create(&db_path).unwrap();
        raw_db.rebuild_player_summary().unwrap();
        let sum_pre = raw_db.get_player_summary(hero_pid).unwrap().unwrap();
        assert!((sum_pre.ev_bb_sum - 20.0).abs() < 0.002);
    }
    let mut mf2: serde_json::Value =
        serde_json::from_slice(&fs::read(db_path.join("manifest.json")).unwrap()).unwrap();
    if let Some(obj) = mf2.as_object_mut() {
        obj.insert("ev_overlay_committed_count".into(), json!(0));
        obj.insert("ev_overlay_backfill_pending".into(), json!(true));
    }
    fs::write(db_path.join("manifest.json"), serde_json::to_vec_pretty(&mf2).unwrap()).unwrap();
    let _ = state.open_or_create_db(&db_path, false, true).unwrap();
    let client = Client::new();
    let dbs: Value = client
        .get(format!("{base}/api/databases"))
        .header("X-H2N5-Token", tok)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let active_entry = dbs["databases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["is_active"] == true)
        .unwrap();
    assert_eq!(active_entry["summary_dirty"].as_bool(), Some(false));
    assert_eq!(active_entry["ev_overlay_backfill_pending"].as_bool(), Some(true));

    // Verify GET /api/hands/1 retains O(1) populated live_stats for all seats even while ev_overlay_backfill_pending=true.
    let hand_res: Value = client
        .get(format!("{base}/api/hands/1"))
        .header("X-H2N5-Token", tok)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let seats_arr = hand_res["seats"].as_array().unwrap();
    assert!(!seats_arr.is_empty());
    for seat in seats_arr {
        let h_cnt = seat["live_stats"]["hands"].as_u64().unwrap_or(0);
        assert!(
            h_cnt >= 1,
            "deferred ev_overlay_backfill_pending must not blank seat live_stats: {seat}"
        );
    }

    let cmp_start: Value = client
        .post(format!("{base}/api/compact/start"))
        .header("X-H2N5-Token", tok)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let job_id = cmp_start["job_id"].as_str().unwrap().to_string();
    let mut done_status = Value::Null;
    for _ in 0..100 {
        let st: Value = client
            .get(format!("{base}/api/compact/jobs/{job_id}"))
            .header("X-H2N5-Token", tok)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        if st["status"].as_str() != Some("running") {
            done_status = st;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
    }
    assert_eq!(done_status["status"].as_str(), Some("done"), "compact job must finish cleanly: {done_status}");
    let sum = state
        .active_db()
        .unwrap()
        .1
        .read()
        .unwrap()
        .get_player_summary(hero_pid)
        .unwrap()
        .unwrap();
    assert!(
        (sum.ev_bb_sum - 19.0909).abs() < 0.002,
        "UI /api/compact/start must run EV backfill so player_summary.ev_bb_sum becomes ~19.0909, got {}",
        sum.ev_bb_sum
    );
    assert!(!state.active_db().unwrap().1.read().unwrap().has_ev_overlay_backfill_pending());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r5_p1_02_compact_cancel_invalidates_popup_cache_and_new_p1_02_dirty_list_players() {
    let tok = "tok_r5_p1_02";
    let (state, dir, _guard) = new_state("r5_p1_02", tok);
    let db_path = dir.join("r5_p1_02.pddb");

    let hidden_ps = "\
PokerStars Hand #920001: Hold'em No Limit ($0.50/$1.00 USD) - 2026/12/01 12:00:00 UTC
Table 'R5Pop' 6-max Seat #1 is the button
Seat 1: HeroR5 ($20.00 in chips)
Seat 2: VillainR5 ($20.00 in chips)
HeroR5: posts small blind $0.50
VillainR5: posts big blind $1.00
*** HOLE CARDS ***
Dealt to HeroR5 [Ah Ad]
HeroR5: calls $0.50
VillainR5: checks
*** FLOP *** [As 7d 2c]
VillainR5: checks
HeroR5: checks
*** TURN *** [As 7d 2c] [Ks]
VillainR5: bets $19.00 and is all-in
HeroR5: calls $19.00 and is all-in
*** RIVER *** [As 7d 2c Ks] [9h]
*** SHOW DOWN ***
HeroR5: shows [Ah Ad] (three of a kind, Aces)
HeroR5 collected $40.00 from pot
*** SUMMARY ***
Total pot $40.00 | Rake $0
Board [As 7d 2c Ks 9h]
";
    let full_ps = "\
PokerStars Hand #920001: Hold'em No Limit ($0.50/$1.00 USD) - 2026/12/01 12:00:01 UTC
Table 'R5Pop' 6-max Seat #1 is the button
Seat 1: HeroR5 ($20.00 in chips)
Seat 2: VillainR5 ($20.00 in chips)
HeroR5: posts small blind $0.50
VillainR5: posts big blind $1.00
*** HOLE CARDS ***
Dealt to HeroR5 [Ah Ad]
HeroR5: calls $0.50
VillainR5: checks
*** FLOP *** [As 7d 2c]
VillainR5: checks
HeroR5: checks
*** TURN *** [As 7d 2c] [Ks]
VillainR5: bets $19.00 and is all-in
HeroR5: calls $19.00 and is all-in
*** RIVER *** [As 7d 2c Ks] [9h]
*** SHOW DOWN ***
HeroR5: shows [Ah Ad] (three of a kind, Aces)
VillainR5: shows [Kh Kd] (three of a kind, Kings)
HeroR5 collected $40.00 from pot
*** SUMMARY ***
Total pot $40.00 | Rake $0
Board [As 7d 2c Ks 9h]
";
    ingest_raws(&db_path, &state, "u1.txt", &[hidden_ps]);
    ingest_raws(&db_path, &state, "u2.txt", &[full_ps]);
    let (hero_pid, villain_pid) = {
        let (_, db_arc) = state.active_db().unwrap();
        let g = db_arc.read().unwrap();
        (
            g.resolve_player_id(Room::PokerStars, "HeroR5").unwrap().unwrap(),
            g.resolve_player_id(Room::PokerStars, "VillainR5").unwrap().unwrap(),
        )
    };

    // Seed 70 multi-segment chunks totaling 5,040 revealed hands (`> SYNC_EV_BACKFILL_MAX_OVERLAYS`)
    // so /api/compact/start repacking spans dozens of segments cleanly cancellable after backfill.
    {
        let (_, db_arc) = state.active_db().unwrap();
        let tmpl_h_raw = "\
PokerStars Hand #920500: Hold'em No Limit ($0.50/$1.00 USD) - 2026/12/01 12:05:00 UTC
Table 'R5Fill' 6-max Seat #1 is the button
Seat 1: FillR5A ($100.00 in chips)
Seat 2: FillR5B ($100.00 in chips)
FillR5A: posts small blind $0.50
FillR5B: posts big blind $1.00
*** HOLE CARDS ***
Dealt to FillR5A [As Ks]
FillR5A: raises $1.50 to $2.00
FillR5B: folds
Uncalled bet ($1.00) returned to FillR5A
FillR5A collected $2.00 from pot
*** SUMMARY ***
Total pot $2.00 | Rake $0
";
        let tmpl_r_raw = "\
PokerStars Hand #920500: Hold'em No Limit ($0.50/$1.00 USD) - 2026/12/01 12:05:00 UTC
Table 'R5Fill' 6-max Seat #1 is the button
Seat 1: FillR5A ($100.00 in chips)
Seat 2: FillR5B ($100.00 in chips)
FillR5A: posts small blind $0.50
FillR5B: posts big blind $1.00
*** HOLE CARDS ***
Dealt to FillR5A [As Ks]
FillR5A: raises $1.50 to $2.00
FillR5B: folds
Uncalled bet ($1.00) returned to FillR5A
FillR5A collected $2.00 from pot
*** SHOW DOWN ***
FillR5B: shows [7c 7d]
*** SUMMARY ***
Total pot $2.00 | Rake $0
";
        let mut ch_h = canonicalize_and_verify(parse_hand_auto(tmpl_h_raw).unwrap(), 10, 1).unwrap();
        enrich_hand(&mut ch_h);
        let mut ch_r = canonicalize_and_verify(parse_hand_auto(tmpl_r_raw).unwrap(), 10, 1).unwrap();
        enrich_hand(&mut ch_r);
        let mut db = db_arc.write().unwrap();
        for seg_idx in 0..70usize {
            let mut batch_h = Vec::with_capacity(72);
            let mut batch_r = Vec::with_capacity(72);
            for j in 0..72usize {
                let dk = 930_000 + (seg_idx * 72 + j) as u64;
                let mut a = ch_h.clone();
                a.hand_rec.dedup_key = dk;
                a.room_hand_id = dk.to_string();
                batch_h.push(a);
                let mut b = ch_r.clone();
                b.hand_rec.dedup_key = dk;
                b.room_hand_id = dk.to_string();
                batch_r.push(b);
            }
            db.ingest_hands(&format!("fh_{seg_idx}.txt"), batch_h, vec![]).unwrap();
            db.ingest_hands(&format!("fr_{seg_idx}.txt"), batch_r, vec![]).unwrap();
        }
    }

    // Close DB cleanly, reset BOTH HeroR5 (+20.0) & VillainR5 (-20.0) pre-backfill SQLite EVs,
    // strip ev_overlay.log, delete ev_overlay_committed_for_gen & mark ev_overlay_backfill_pending=true.
    let sibling_p = dir.join("sib_r5.pddb");
    ingest_raws(&sibling_p, &state, "sib.txt", &[&sample_ps_cash(920009, "SibR5", "SA", "SB", "2.50")]);
    {
        let mut meta = pd_storage::MetaStore::open_or_create(&db_path.join("meta.sqlite"), false).unwrap();
        let cur_h = meta.get_player_summary(hero_pid).unwrap().unwrap();
        let cur_v = meta.get_player_summary(villain_pid).unwrap().unwrap();
        let mut dh = pd_storage::PlayerSummaryDelta::default();
        dh.ev_bb_sum = 20.0 - cur_h.ev_bb_sum;
        let mut dv = pd_storage::PlayerSummaryDelta::default();
        dv.ev_bb_sum = -20.0 - cur_v.ev_bb_sum;
        meta.apply_player_summary_deltas(&[(hero_pid, dh), (villain_pid, dv)]).unwrap();
        meta.set_db_setting("ev_overlay_committed_for_gen", "0:0").unwrap();
    }
    let _ = fs::remove_file(db_path.join("ev_overlay.log"));
    let mut mf: serde_json::Value =
        serde_json::from_slice(&fs::read(db_path.join("manifest.json")).unwrap()).unwrap();
    if let Some(obj) = mf.as_object_mut() {
        obj.insert("ev_overlay_committed_count".into(), json!(0));
        obj.insert("ev_overlay_backfill_pending".into(), json!(true));
    }
    fs::write(db_path.join("manifest.json"), serde_json::to_vec_pretty(&mf).unwrap()).unwrap();
    let _ = state.open_or_create_db(&db_path, false, true).unwrap();

    let base = spawn_server(state.clone()).await;
    let client = Client::new();

    // Warm popup cache BEFORE backfill (obsolete ~20.0 bb total EV).
    let add_pop: Value = client
        .post(format!("{base}/api/popups/add-stat"))
        .header("X-H2N5-Token", tok)
        .json(&json!({
            "new_popup_name": "R5CachePopup",
            "new_page_title": "Main",
            "stat_id": "EV_BB_PER_100"
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let popup_id = add_pop["popup_id"].as_i64().unwrap();
    let pre_eval: Value = client
        .post(format!("{base}/api/popups/{popup_id}/evaluate"))
        .header("X-H2N5-Token", tok)
        .json(&json!({ "subject": { "kind": "player", "player_id": hero_pid } }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let pre_ev_total = pre_eval["cells"]
        .as_object()
        .unwrap()
        .values()
        .find(|c| c["stat_id"].as_str() == Some("EV_BB_PER_100"))
        .unwrap()["ev_net_bb_total"]
        .as_f64()
        .unwrap();
    assert!((pre_ev_total - 20.0).abs() < 0.05, "expected pre-backfill cached ~20.0, got {pre_ev_total}");

    // Start compaction and cancel immediately after backfill enters repacking.
    let cmp_start: Value = client
        .post(format!("{base}/api/compact/start"))
        .header("X-H2N5-Token", tok)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let job_id = cmp_start["job_id"].as_str().unwrap().to_string();
    let mut sent_cancel = false;
    let mut final_st = Value::Null;
    for _ in 0..2_000 {
        let st: Value = client
            .get(format!("{base}/api/compact/jobs/{job_id}"))
            .header("X-H2N5-Token", tok)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let phase = st["phase"].as_str().unwrap_or("");
        let status = st["status"].as_str().unwrap_or("");
        if !sent_cancel && status == "running" && phase == "repacking" {
            let _ = client
                .post(format!("{base}/api/compact/jobs/{job_id}/cancel"))
                .header("X-H2N5-Token", tok)
                .send()
                .await
                .unwrap();
            sent_cancel = true;
        }
        if status != "running" {
            final_st = st;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    }
    assert_eq!(final_st["status"].as_str(), Some("cancelled"), "expected cancellation during repacking: {final_st}");
    assert!(!state.active_db().unwrap().1.read().unwrap().has_ev_overlay_backfill_pending());

    // Popup cache MUST have been invalidated right after EV backfill so evaluate sees ~19.0909 bb immediately!
    let post_eval: Value = client
        .post(format!("{base}/api/popups/{popup_id}/evaluate"))
        .header("X-H2N5-Token", tok)
        .json(&json!({ "subject": { "kind": "player", "player_id": hero_pid } }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let post_ev_total = post_eval["cells"]
        .as_object()
        .unwrap()
        .values()
        .find(|c| c["stat_id"].as_str() == Some("EV_BB_PER_100"))
        .unwrap()["ev_net_bb_total"]
        .as_f64()
        .unwrap();
    assert!(
        (post_ev_total - 19.0909).abs() < 0.05,
        "P1-02 popup cache after cancelled compaction must reflect backfilled ~19.0909 (not stale 20.0), got {post_ev_total}"
    );

    // R5-P2-01: Assert clean SQLite summary via GET /api/players reflects BOTH Hero (+19.0909)
    // and Villain (-19.0909) + zero-sum BEFORE forcing dirty fallback.
    assert!(!state.active_db().unwrap().1.read().unwrap().is_summary_dirty());
    let clean_pl: Value = client
        .get(format!("{base}/api/players?limit=50&offset=0&sort=hands"))
        .header("X-H2N5-Token", tok)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let clean_h = clean_pl["players"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["player_id"].as_u64() == Some(hero_pid))
        .unwrap()["ev_bb"]
        .as_f64()
        .unwrap();
    let clean_v = clean_pl["players"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["player_id"].as_u64() == Some(villain_pid))
        .unwrap()["ev_bb"]
        .as_f64()
        .unwrap();
    assert!((clean_h - 19.0909).abs() < 0.05, "expected clean SQLite Hero EV ~19.0909, got {clean_h}");
    assert!((clean_v + 19.0909).abs() < 0.05, "expected clean SQLite Villain EV ~-19.0909, got {clean_v}");
    assert!((clean_h + clean_v).abs() < 0.002);

    // NEW-P1-02: Mark summary structurally dirty and verify GET /api/players scan fallback applies EV overlays (~19.0909 bb).
    state
        .active_db()
        .unwrap()
        .1
        .write()
        .unwrap()
        .debug_force_summary_dirty_delta(hero_pid, 0)
        .unwrap();
    assert!(state.active_db().unwrap().1.read().unwrap().is_summary_dirty());
    let pl_res: Value = client
        .get(format!("{base}/api/players?limit=50&offset=0&sort=hands"))
        .header("X-H2N5-Token", tok)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let hero_row = pl_res["players"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["player_id"].as_u64() == Some(hero_pid))
        .unwrap();
    let list_ev_bb = hero_row["ev_bb"].as_f64().unwrap();
    assert!(
        (list_ev_bb - 19.0909).abs() < 0.05,
        "NEW-P1-02 dirty GET /api/players fallback must apply EV overlays (~19.0909), got {list_ev_bb}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r6_p1_03_post_commit_manifest_error_invalidates_popup_cache() {
    let tok = "tok_r6_p103";
    let (state, dir, _tmp) = new_state("r6_p103", tok);
    let db_path = dir.join("p103_main.pddb");

    let hidden_ps = "\
PokerStars Hand #925001: Hold'em No Limit ($0.50/$1.00 USD) - 2026/12/01 12:00:00 UTC
Table 'R6Cache' 6-max Seat #1 is the button
Seat 1: HeroR6 ($20.00 in chips)
Seat 2: VillainR6 ($20.00 in chips)
HeroR6: posts small blind $0.50
VillainR6: posts big blind $1.00
*** HOLE CARDS ***
Dealt to HeroR6 [Ah Ad]
HeroR6: calls $0.50
VillainR6: checks
*** FLOP *** [As 7d 2c]
VillainR6: checks
HeroR6: checks
*** TURN *** [As 7d 2c] [Ks]
VillainR6: bets $19.00 and is all-in
HeroR6: calls $19.00 and is all-in
*** RIVER *** [As 7d 2c Ks] [9h]
*** SHOW DOWN ***
HeroR6: shows [Ah Ad] (three of a kind, Aces)
VillainR6: mucks hand
HeroR6 collected $40.00 from pot
*** SUMMARY ***
Total pot $40.00 | Rake $0
Board [As 7d 2c Ks 9h]
";
    let full_ps = "\
PokerStars Hand #925001: Hold'em No Limit ($0.50/$1.00 USD) - 2026/12/01 12:00:00 UTC
Table 'R6Cache' 6-max Seat #1 is the button
Seat 1: HeroR6 ($20.00 in chips)
Seat 2: VillainR6 ($20.00 in chips)
HeroR6: posts small blind $0.50
VillainR6: posts big blind $1.00
*** HOLE CARDS ***
Dealt to HeroR6 [Ah Ad]
HeroR6: calls $0.50
VillainR6: checks
*** FLOP *** [As 7d 2c]
VillainR6: checks
HeroR6: checks
*** TURN *** [As 7d 2c] [Ks]
VillainR6: bets $19.00 and is all-in
HeroR6: calls $19.00 and is all-in
*** RIVER *** [As 7d 2c Ks] [9h]
*** SHOW DOWN ***
HeroR6: shows [Ah Ad] (three of a kind, Aces)
VillainR6: shows [Kh Kd] (three of a kind, Kings)
HeroR6 collected $40.00 from pot
*** SUMMARY ***
Total pot $40.00 | Rake $0
Board [As 7d 2c Ks 9h]
";
    ingest_raws(&db_path, &state, "u1.txt", &[hidden_ps]);
    ingest_raws(&db_path, &state, "u2.txt", &[full_ps]);
    let (hero_pid, villain_pid) = {
        let (_, db_arc) = state.active_db().unwrap();
        let g = db_arc.read().unwrap();
        (
            g.resolve_player_id(Room::PokerStars, "HeroR6").unwrap().unwrap(),
            g.resolve_player_id(Room::PokerStars, "VillainR6").unwrap().unwrap(),
        )
    };

    // Seed > 5,000 filler overlays so RW reopen leaves ev_overlay_backfill_pending=true.
    {
        let tmpl_h_raw = "\
PokerStars Hand #925500: Hold'em No Limit ($0.50/$1.00 USD) - 2026/12/01 12:05:00 UTC
Table 'R6Fill' 6-max Seat #1 is the button
Seat 1: FillR6A ($100.00 in chips)
Seat 2: FillR6B ($100.00 in chips)
FillR6A: posts small blind $0.50
FillR6B: posts big blind $1.00
*** HOLE CARDS ***
Dealt to FillR6A [As Ks]
FillR6A: raises $1.50 to $2.00
FillR6B: folds
Uncalled bet ($1.00) returned to FillR6A
FillR6A collected $2.00 from pot
*** SUMMARY ***
Total pot $2.00 | Rake $0
";
        let tmpl_r_raw = "\
PokerStars Hand #925500: Hold'em No Limit ($0.50/$1.00 USD) - 2026/12/01 12:05:00 UTC
Table 'R6Fill' 6-max Seat #1 is the button
Seat 1: FillR6A ($100.00 in chips)
Seat 2: FillR6B ($100.00 in chips)
FillR6A: posts small blind $0.50
FillR6B: posts big blind $1.00
*** HOLE CARDS ***
Dealt to FillR6A [As Ks]
FillR6A: raises $1.50 to $2.00
FillR6B: folds
Uncalled bet ($1.00) returned to FillR6A
FillR6A collected $2.00 from pot
*** SHOW DOWN ***
FillR6B: shows [7c 7d]
*** SUMMARY ***
Total pot $2.00 | Rake $0
";
        let mut ch_h = canonicalize_and_verify(parse_hand_auto(tmpl_h_raw).unwrap(), 10, 1).unwrap();
        enrich_hand(&mut ch_h);
        let mut ch_r = canonicalize_and_verify(parse_hand_auto(tmpl_r_raw).unwrap(), 10, 1).unwrap();
        enrich_hand(&mut ch_r);
        let (_, db_arc) = state.active_db().unwrap();
        let mut db = db_arc.write().unwrap();
        let mut batch_h = Vec::with_capacity(5_040);
        let mut batch_r = Vec::with_capacity(5_040);
        for j in 0..5_040usize {
            let dk = 940_000 + j as u64;
            let mut a = ch_h.clone();
            a.hand_rec.dedup_key = dk;
            a.room_hand_id = dk.to_string();
            batch_h.push(a);
            let mut b = ch_r.clone();
            b.hand_rec.dedup_key = dk;
            b.room_hand_id = dk.to_string();
            batch_r.push(b);
        }
        db.ingest_hands("fh.txt", batch_h, vec![]).unwrap();
        db.ingest_hands("fr.txt", batch_r, vec![]).unwrap();
    }

    let sibling_p = dir.join("sib_r6.pddb");
    ingest_raws(&sibling_p, &state, "sib.txt", &[&sample_ps_cash(925009, "SibR6", "SA", "SB", "2.50")]);
    {
        let mut meta = pd_storage::MetaStore::open_or_create(&db_path.join("meta.sqlite"), false).unwrap();
        let cur_h = meta.get_player_summary(hero_pid).unwrap().unwrap();
        let cur_v = meta.get_player_summary(villain_pid).unwrap().unwrap();
        let mut dh = pd_storage::PlayerSummaryDelta::default();
        dh.ev_bb_sum = 20.0 - cur_h.ev_bb_sum;
        let mut dv = pd_storage::PlayerSummaryDelta::default();
        dv.ev_bb_sum = -20.0 - cur_v.ev_bb_sum;
        meta.apply_player_summary_deltas(&[(hero_pid, dh), (villain_pid, dv)]).unwrap();
        meta.set_db_setting("ev_overlay_committed_for_gen", "0:0").unwrap();
    }
    let _ = fs::remove_file(db_path.join("ev_overlay.log"));
    let mut mf: serde_json::Value =
        serde_json::from_slice(&fs::read(db_path.join("manifest.json")).unwrap()).unwrap();
    if let Some(obj) = mf.as_object_mut() {
        obj.insert("ev_overlay_committed_count".into(), json!(0));
        obj.insert("ev_overlay_backfill_pending".into(), json!(true));
    }
    fs::write(db_path.join("manifest.json"), serde_json::to_vec_pretty(&mf).unwrap()).unwrap();
    let _ = state.open_or_create_db(&db_path, false, true).unwrap();

    let base = spawn_server(state.clone()).await;
    let client = Client::new();

    // Warm popup cache BEFORE post-commit backfill failure (~20.0 bb).
    let add_pop: Value = client
        .post(format!("{base}/api/popups/add-stat"))
        .header("X-H2N5-Token", tok)
        .json(&json!({
            "new_popup_name": "R6CachePopup",
            "new_page_title": "Main",
            "stat_id": "EV_BB_PER_100"
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let popup_id = add_pop["popup_id"].as_i64().unwrap();
    let pre_eval: Value = client
        .post(format!("{base}/api/popups/{popup_id}/evaluate"))
        .header("X-H2N5-Token", tok)
        .json(&json!({ "subject": { "kind": "player", "player_id": hero_pid } }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let pre_ev = pre_eval["cells"].as_object().unwrap().values()
        .find(|c| c["stat_id"].as_str() == Some("EV_BB_PER_100"))
        .unwrap()["ev_net_bb_total"].as_f64().unwrap();
    assert!((pre_ev - 20.0).abs() < 0.05);

    // 1. Trigger post-commit failure in `start_compact_job` by blocking `manifest.json.tmp` with a dir:
    //    `commit_ev_overlays_append` commits EV log + SQLite count, then `write_manifest_snapshot` fails!
    let blocker = db_path.join("manifest.json.tmp");
    fs::create_dir_all(&blocker).unwrap();
    let cmp_start: Value = client
        .post(format!("{base}/api/compact/start"))
        .header("X-H2N5-Token", tok)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let job_id = cmp_start["job_id"].as_str().unwrap().to_string();
    let mut final_st = Value::Null;
    for _ in 0..2_000 {
        let st: Value = client
            .get(format!("{base}/api/compact/jobs/{job_id}"))
            .header("X-H2N5-Token", tok)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        if st["status"].as_str() != Some("running") {
            final_st = st;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    }
    assert_eq!(final_st["status"].as_str(), Some("error"), "blocked manifest.json.tmp must error job: {final_st}");

    // Even WHILE manifest write failed after EV commit, popup cache MUST have been invalidated!
    let post_err_eval: Value = client
        .post(format!("{base}/api/popups/{popup_id}/evaluate"))
        .header("X-H2N5-Token", tok)
        .json(&json!({ "subject": { "kind": "player", "player_id": hero_pid } }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let post_err_ev = post_err_eval["cells"].as_object().unwrap().values()
        .find(|c| c["stat_id"].as_str() == Some("EV_BB_PER_100"))
        .unwrap()["ev_net_bb_total"].as_f64().unwrap();
    assert!(
        (post_err_ev - 19.0909).abs() < 0.05,
        "R5-P1-03 post-commit backfill manifest error must STILL invalidate popup cache (~19.0909), got {post_err_ev}"
    );

    // 2. Same post-commit manifest failure during `/api/uploads/2/rollback` (`u2` revealed VillainR6 cards):
    //    SQLite tombstone + replacement EV log commit, then `write_manifest_snapshot` fails (`500`),
    //    yet popup cache MUST invalidate immediately and revert HeroR6 EV to ~20.0 bb!
    let db_uuid = state.active_db().unwrap().1.read().unwrap().db_uuid().to_string();
    let mf_gen = state.active_db().unwrap().1.read().unwrap().manifest_generation();
    let rb_resp = client
        .post(format!("{base}/api/uploads/2/rollback"))
        .header("X-H2N5-Token", tok)
        .json(&json!({
            "expected_db_uuid": db_uuid,
            "expected_generation": mf_gen
        }))
        .send()
        .await
        .unwrap();
    assert!(
        !rb_resp.status().is_success(),
        "rollback with blocked manifest.json.tmp must fail HTTP status"
    );
    let post_rb_eval: Value = client
        .post(format!("{base}/api/popups/{popup_id}/evaluate"))
        .header("X-H2N5-Token", tok)
        .json(&json!({ "subject": { "kind": "player", "player_id": hero_pid } }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let post_rb_ev = post_rb_eval["cells"].as_object().unwrap().values()
        .find(|c| c["stat_id"].as_str() == Some("EV_BB_PER_100"))
        .unwrap()["ev_net_bb_total"].as_f64().unwrap();
    assert!(
        (post_rb_ev - 20.0).abs() < 0.05,
        "R5-P1-03 post-commit rollback manifest error must STILL invalidate popup cache (~20.0), got {post_rb_ev}"
    );
    let _ = fs::remove_dir_all(&blocker);

    // 3. R6-P1-05: Synchronous `POST /api/compact` post-commit failure (both post-backfill manifest error
    //    AND Windows post-commit segment dir deletion error) MUST invalidate popup cache immediately!
    let sync_db_p = dir.join("p105_sync_compact.pddb");
    ingest_raws(&sync_db_p, &state, "u1.txt", &[hidden_ps]);
    ingest_raws(&sync_db_p, &state, "u2.txt", &[full_ps]);
    let (hero_s, vil_s) = {
        let (_, db_arc) = state.active_db().unwrap();
        let g = db_arc.read().unwrap();
        (
            g.resolve_player_id(Room::PokerStars, "HeroR6").unwrap().unwrap(),
            g.resolve_player_id(Room::PokerStars, "VillainR6").unwrap().unwrap(),
        )
    };
    {
        let mut ch_h = canonicalize_and_verify(
            parse_hand_auto(
                "PokerStars Hand #925600: Hold'em No Limit ($0.50/$1.00 USD) - 2026/12/01 12:05:00 UTC\n\
                 Table 'R7Fill' 6-max Seat #1 is the button\n\
                 Seat 1: FillR7A ($100.00 in chips)\n\
                 Seat 2: FillR7B ($100.00 in chips)\n\
                 FillR7A: posts small blind $0.50\n\
                 FillR7B: posts big blind $1.00\n\
                 *** HOLE CARDS ***\n\
                 Dealt to FillR7A [As Ks]\n\
                 FillR7A: raises $1.50 to $2.00\n\
                 FillR7B: folds\n\
                 Uncalled bet ($1.00) returned to FillR7A\n\
                 FillR7A collected $2.00 from pot\n\
                 *** SUMMARY ***\n\
                 Total pot $2.00 | Rake $0\n",
            )
            .unwrap(),
            10,
            1,
        )
        .unwrap();
        enrich_hand(&mut ch_h);
        let mut ch_r = canonicalize_and_verify(
            parse_hand_auto(
                "PokerStars Hand #925600: Hold'em No Limit ($0.50/$1.00 USD) - 2026/12/01 12:05:00 UTC\n\
                 Table 'R7Fill' 6-max Seat #1 is the button\n\
                 Seat 1: FillR7A ($100.00 in chips)\n\
                 Seat 2: FillR7B ($100.00 in chips)\n\
                 FillR7A: posts small blind $0.50\n\
                 FillR7B: posts big blind $1.00\n\
                 *** HOLE CARDS ***\n\
                 Dealt to FillR7A [As Ks]\n\
                 FillR7A: raises $1.50 to $2.00\n\
                 FillR7B: folds\n\
                 Uncalled bet ($1.00) returned to FillR7A\n\
                 FillR7A collected $2.00 from pot\n\
                 *** SHOW DOWN ***\n\
                 FillR7B: shows [7c 7d]\n\
                 *** SUMMARY ***\n\
                 Total pot $2.00 | Rake $0\n",
            )
            .unwrap(),
            10,
            1,
        )
        .unwrap();
        enrich_hand(&mut ch_r);
        let (_, db_arc) = state.active_db().unwrap();
        let mut db = db_arc.write().unwrap();
        let mut batch_h = Vec::with_capacity(5_040);
        let mut batch_r = Vec::with_capacity(5_040);
        for j in 0..5_040usize {
            let dk = 945_000 + j as u64;
            let mut a = ch_h.clone();
            a.hand_rec.dedup_key = dk;
            a.room_hand_id = dk.to_string();
            batch_h.push(a);
            let mut b = ch_r.clone();
            b.hand_rec.dedup_key = dk;
            b.room_hand_id = dk.to_string();
            batch_r.push(b);
        }
        db.ingest_hands("fh.txt", batch_h, vec![]).unwrap();
        db.ingest_hands("fr.txt", batch_r, vec![]).unwrap();
    }
    // Switch active DB to sibling briefly so sync_db_p closes cleanly on disk, then reseed stale EV.
    let _ = state.open_or_create_db(&sibling_p, false, true).unwrap();
    {
        let mut meta = pd_storage::MetaStore::open_or_create(&sync_db_p.join("meta.sqlite"), false).unwrap();
        let cur_h = meta.get_player_summary(hero_s).unwrap().unwrap();
        let cur_v = meta.get_player_summary(vil_s).unwrap().unwrap();
        let mut dh = pd_storage::PlayerSummaryDelta::default();
        dh.ev_bb_sum = 20.0 - cur_h.ev_bb_sum;
        let mut dv = pd_storage::PlayerSummaryDelta::default();
        dv.ev_bb_sum = -20.0 - cur_v.ev_bb_sum;
        meta.apply_player_summary_deltas(&[(hero_s, dh), (vil_s, dv)]).unwrap();
        meta.set_db_setting("ev_overlay_committed_for_gen", "0:0").unwrap();
    }
    let _ = fs::remove_file(sync_db_p.join("ev_overlay.log"));
    let mut mf_sync: serde_json::Value =
        serde_json::from_slice(&fs::read(sync_db_p.join("manifest.json")).unwrap()).unwrap();
    if let Some(obj) = mf_sync.as_object_mut() {
        obj.insert("ev_overlay_committed_count".into(), json!(0));
        obj.insert("ev_overlay_backfill_pending".into(), json!(true));
    }
    fs::write(sync_db_p.join("manifest.json"), serde_json::to_vec_pretty(&mf_sync).unwrap()).unwrap();
    let _ = state.open_or_create_db(&sync_db_p, false, true).unwrap();

    let warm_sync: Value = client
        .post(format!("{base}/api/popups/{popup_id}/evaluate"))
        .header("X-H2N5-Token", tok)
        .json(&json!({ "subject": { "kind": "player", "player_id": hero_s } }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let warm_sync_ev = warm_sync["cells"]
        .as_object()
        .unwrap()
        .values()
        .find(|c| c["stat_id"].as_str() == Some("EV_BB_PER_100"))
        .unwrap()["ev_net_bb_total"]
        .as_f64()
        .unwrap();
    assert!((warm_sync_ev - 20.0).abs() < 0.05);

    let sync_blocker = sync_db_p.join("manifest.json.tmp");
    fs::create_dir_all(&sync_blocker).unwrap();
    let sync_err_resp = client
        .post(format!("{base}/api/compact"))
        .header("X-H2N5-Token", tok)
        .send()
        .await
        .unwrap();
    assert!(!sync_err_resp.status().is_success());
    let _ = fs::remove_dir_all(&sync_blocker);
    state.popup_eval_cache.lock().unwrap().clear();

    let post_sync_err: Value = client
        .post(format!("{base}/api/popups/{popup_id}/evaluate"))
        .header("X-H2N5-Token", tok)
        .json(&json!({ "subject": { "kind": "player", "player_id": hero_s } }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let post_sync_ev = post_sync_err["cells"]
        .as_object()
        .unwrap()
        .values()
        .find(|c| c["stat_id"].as_str() == Some("EV_BB_PER_100"))
        .unwrap()["ev_net_bb_total"]
        .as_f64()
        .unwrap();
    assert!(
        (post_sync_ev - 19.0909).abs() < 0.05,
        "R6-P1-05 sync POST /api/compact post-commit error must invalidate popup cache (~19.0909), got {post_sync_ev}"
    );

    // Also verify post-commit segment dir cleanup failure in `POST /api/compact` invalidates cache after `commit_compaction`!
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        let sig_before_seg = state
            .get_cached_db_sig(&sync_db_p)
            .expect("R7-P2-04 cached db sig before");
        assert!(
            state.popup_eval_cache.lock().unwrap().len() >= 1,
            "R7-P2-04 popup_eval_cache must contain evaluated entry before cleanup error"
        );
        let old_seg_hands = sync_db_p.join("segments").join("seg_000001").join("hands.bin");
        let seg_lock = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(3) // FILE_SHARE_READ | FILE_SHARE_WRITE (no DELETE)
            .open(&old_seg_hands)
            .unwrap();
        let sync_cmp_err = client
            .post(format!("{base}/api/compact"))
            .header("X-H2N5-Token", tok)
            .send()
            .await
            .unwrap();
        drop(seg_lock);
        assert!(!sync_cmp_err.status().is_success());
        assert_eq!(state.active_db().unwrap().1.read().unwrap().segments().len(), 1);
        assert_eq!(
            state.popup_eval_cache.lock().unwrap().len(),
            0,
            "R7-P2-04 post-commit segment cleanup failure must invalidate popup_eval_cache immediately"
        );
        let sig_after_seg = state
            .get_cached_db_sig(&sync_db_p)
            .expect("R7-P2-04 cached db sig after");
        assert_ne!(
            sig_before_seg, sig_after_seg,
            "R7-P2-04 post-commit segment cleanup failure must update cached_db_sig immediately"
        );
        let post_seg_eval: Value = client
            .post(format!("{base}/api/popups/{popup_id}/evaluate"))
            .header("X-H2N5-Token", tok)
            .json(&json!({ "subject": { "kind": "player", "player_id": hero_s } }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let post_seg_ev = post_seg_eval["cells"]
            .as_object()
            .unwrap()
            .values()
            .find(|c| c["stat_id"].as_str() == Some("EV_BB_PER_100"))
            .unwrap()["ev_net_bb_total"]
            .as_f64()
            .unwrap();
        assert!((post_seg_ev - 19.0909).abs() < 0.05);
        assert_eq!(state.popup_eval_cache.lock().unwrap().len(), 1);
    }

    // 4. R6-P1-09: `/api/compact/start` self-heals a live DB stuck with `compaction_dedup_pending = true`.
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        let heal_db_p = dir.join("p109_srv_heal.pddb");
        ingest_raws(&heal_db_p, &state, "h1.txt", &[hidden_ps]);
        ingest_raws(&heal_db_p, &state, "h2.txt", &[full_ps]);
        {
            let (_, db_arc) = state.active_db().unwrap();
            let mut db = db_arc.write().unwrap();
            let lock_f = std::fs::OpenOptions::new()
                .read(true)
                .share_mode(1)
                .open(heal_db_p.join("dedup.idx"))
                .unwrap();
            let err = db.compact_segments();
            drop(lock_f);
            assert!(err.is_err());
            assert!(db.has_compaction_dedup_pending());
        }
        let heal_start: Value = client
            .post(format!("{base}/api/compact/start"))
            .header("X-H2N5-Token", tok)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let heal_job_id = heal_start["job_id"].as_str().unwrap().to_string();
        let mut heal_st = Value::Null;
        for _ in 0..2_000 {
            let st: Value = client
                .get(format!("{base}/api/compact/jobs/{heal_job_id}"))
                .header("X-H2N5-Token", tok)
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            if st["status"].as_str() != Some("running") {
                heal_st = st;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        }
        assert_eq!(heal_st["status"].as_str(), Some("done"), "pending compaction must self-heal: {heal_st}");
        assert!(!state.active_db().unwrap().1.read().unwrap().has_compaction_dedup_pending());
    }
}
