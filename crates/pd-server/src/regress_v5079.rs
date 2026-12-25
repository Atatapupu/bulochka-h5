use crate::dto::{FilterSpec, SubjectSpec};
use crate::handlers_bulochka::cabinet_scope_key_from_state;
use crate::handlers_export::{
    cancel_hands_export_job, download_hands_export, get_hands_export_job, preview_hands_export,
    start_hands_export, ExportHandsFilterRequest, ExportHandsStartRequest,
};
use crate::handlers_hands::{build_export_hh, build_export_hh_with_options, ExportHhOptions};
use crate::{AppState, ServerConfig};
use axum::body::to_bytes;
use axum::extract::{Path as AxumPath, State};
use axum::http::StatusCode;
use axum::Json;
use pd_model::{
    canonicalize_and_verify, ActionKind, BoardSet, Currency, GameFormat, GameType, HoleCards,
    RawEvent, RawParsedHand, RawSeat, Room, Street,
};
use pd_parsers::parse_hand_auto;
use pd_storage::{
    BulochkaCabinetMistakeRecord, BulochkaHandEvalRecord, Database, SETTING_BULOCHKA_API_KEY,
};
use std::collections::HashSet;
use std::io::Read as _;
use std::path::PathBuf;
use std::sync::Arc;

struct Dir(PathBuf);
impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn new_state_with_db(tag: &str, db: Database, db_dir: &PathBuf) -> Arc<AppState> {
    drop(db);
    let cfg = ServerConfig {
        host: "127.0.0.1".into(),
        port: 0,
        initial_db: None,
        ui_dist_dir: None,
        ..Default::default()
    };
    let state = AppState::new_with_config_path(
        cfg,
        db_dir.with_file_name(format!("cfg_{tag}_{}.sqlite", std::process::id())),
    )
    .unwrap();
    state.set_active_db(db_dir).unwrap();
    state
}

fn mk_mtt_hand(
    room: Room,
    hid: &str,
    hero: &str,
    villain: &str,
    buyin_cents: i32,
    ts_utc: i64,
    level: i16,
    raw_text: &str,
) -> pd_model::CanonicalHand {
    let raw = RawParsedHand {
        room,
        room_hand_id: hid.into(),
        tournament_id: Some("90055".into()),
        table_name: "Table 1".into(),
        game_type: GameType::Nlh,
        format: if buyin_cents >= 10_000 {
            GameFormat::Pko
        } else {
            GameFormat::Mtt
        },
        currency: Currency::Chips,
        table_max: 6,
        button_seat: 1,
        timestamp_utc: ts_utc,
        sb_units: 50_000,
        bb_units: 100_000,
        ante_units: 0,
        straddle_units: 0,
        buyin_cents,
        bounty_pool_cents: if buyin_cents >= 10_000 {
            buyin_cents / 2
        } else {
            0
        },
        buyin_currency: Currency::Usd,
        buyin_known: true,
        tournament_level: level,
        rake_units: 0,
        splash_fee_units: 0,
        splash_dropped_units: 0,
        jackpot_units: 0,
        cashout_fee_units: 0,
        total_pot_reported: Some(200_000),
        is_rit: false,
        is_two_boards: false,
        is_bomb_pot: false,
        fixed_short_bb: false,
        seats: vec![
            RawSeat {
                seat_no: 1,
                player_name: hero.into(),
                starting_stack: 2_000_000,
                bounty: 0,
                hole_cards: HoleCards::parse_tokens("As Kh"),
                is_hero: true,
                is_sitting_out: false,
                showed_hand: false,
                mucked_hand: false,
            },
            RawSeat {
                seat_no: 2,
                player_name: villain.into(),
                starting_stack: 2_000_000,
                bounty: 0,
                hole_cards: HoleCards::EMPTY,
                is_hero: false,
                is_sitting_out: false,
                showed_hand: false,
                mucked_hand: false,
            },
        ],
        events: vec![
            RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, 50_000),
            RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, 100_000),
            RawEvent::simple(1, Street::Preflop, ActionKind::Raise, 150_000),
            RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
            RawEvent::simple(1, Street::Preflop, ActionKind::UncalledReturn, 100_000),
            RawEvent::simple(1, Street::Showdown, ActionKind::Collect, 200_000),
        ],
        boards: BoardSet::EMPTY,
        raw_text: raw_text.to_string(),
    };
    canonicalize_and_verify(raw, 1, 1).unwrap()
}

async fn wait_export_job_done(
    state: &Arc<AppState>,
    job_id: &str,
) -> crate::state::ExportJobStatusDto {
    for _ in 0..200 {
        let Json(snap) = get_hands_export_job(State(Arc::clone(state)), AxumPath(job_id.to_string()))
            .await
            .unwrap();
        if snap.status != "running" {
            return snap;
        }
        tokio::time::sleep(std::time::Duration::from_millis(15)).await;
    }
    panic!("export job {job_id} timed out");
}

#[tokio::test]
async fn v5079_alias_export_filters_dates_buyins_rooms_and_streams_zip_anonymized() {
    let dir = std::env::temp_dir().join(format!("pd_v5079_alias_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let _g = Dir(dir.clone());
    let db_dir = dir.join("alias.pddb");
    let mut db = Database::open_or_create(&db_dir).unwrap();

    // 4 hands across 2 rooms, 2 UTC days, 3 buy-in levels ($5.50, $55, $215), and Hero alias over 2 nicks
    let ts_day1 = 1_767_225_600i64; // 2026-01-01 00:00:00 UTC
    let ts_day2 = 1_767_315_600i64; // 2026-01-02 01:00:00 UTC
    let hands = vec![
        mk_mtt_hand(Room::PokerStars, "ps_1", "HeroPS", "OppA", 550, ts_day1, 3, ""),
        mk_mtt_hand(Room::PokerStars, "ps_2", "HeroPS", "OppB", 5500, ts_day1 + 120, 75, ""),
        mk_mtt_hand(Room::GGPoker, "gg_1", "HeroGG", "OppC", 21500, ts_day2, 12, ""),
        mk_mtt_hand(Room::GGPoker, "gg_2", "OtherReg", "OppD", 5500, ts_day2 + 60, 10, ""),
    ];
    db.ingest_hands("mix.txt", hands, vec![]).unwrap();

    let ps_id = db.resolve_player_id(Room::PokerStars, "HeroPS").unwrap().unwrap();
    let gg_id = db.resolve_player_id(Room::GGPoker, "HeroGG").unwrap().unwrap();
    let state = new_state_with_db("alias", db, &db_dir);

    let alias_id = {
        let mut cfg = state.global_config.lock().unwrap();
        let members_json = serde_json::json!([
            { "room_id": Room::PokerStars as u8, "name": "HeroPS", "player_id": ps_id },
            { "room_id": Room::GGPoker as u8, "name": "HeroGG", "player_id": gg_id }
        ])
        .to_string();
        cfg.upsert_alias("MainAlias", &members_json).unwrap().alias_id
    };

    // 1. Preview all alias hands (must include 3 Hero hands, exclude OtherReg)
    let Json(prev_all) = preview_hands_export(
        State(state.clone()),
        Json(ExportHandsFilterRequest {
            subject: Some(SubjectSpec::Alias { alias_id }),
            ..Default::default()
        }),
    )
    .await
    .unwrap();
    assert_eq!(prev_all.matched, 3);

    // 2. Filter by buy-in $50..$250 + date range covering ts_day1..ts_day2 (excludes $5.50 ps_1 -> 2 hands)
    let Json(prev_bi) = preview_hands_export(
        State(state.clone()),
        Json(ExportHandsFilterRequest {
            subject: Some(SubjectSpec::Alias { alias_id }),
            filter: Some(FilterSpec {
                min_buyin_cents: Some(5000),
                max_buyin_cents: Some(25000),
                min_timestamp_utc: Some(ts_day1),
                max_timestamp_utc: Some(ts_day2 + 10),
                ..Default::default()
            }),
            ..Default::default()
        }),
    )
    .await
    .unwrap();
    assert_eq!(prev_bi.matched, 2);

    // 3. Stream anonymized zip_by_day export to disk
    let zip_out = dir.join("alias_days.zip");
    let Json(started) = start_hands_export(
        State(state.clone()),
        Json(ExportHandsStartRequest {
            query: ExportHandsFilterRequest {
                subject: Some(SubjectSpec::Alias { alias_id }),
                output_mode: Some("zip_by_day".into()),
                anonymize: true,
                ..Default::default()
            },
            output_path: zip_out.display().to_string(),
        }),
    )
    .await
    .unwrap();
    let done = wait_export_job_done(&state, &started.job_id).await;
    assert_eq!(done.status, "done");
    assert_eq!(done.exported, 3);
    assert_eq!(done.files_written, 2);
    assert!(zip_out.is_file());

    // Zero leftover `.tmp` files in target dir
    let leftovers: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().contains(".pdexport."))
        .collect();
    assert!(leftovers.is_empty(), "leftover tmp files: {leftovers:?}");

    let f = std::fs::File::open(&zip_out).unwrap();
    let mut za = zip::ZipArchive::new(f).unwrap();
    assert_eq!(za.len(), 2);
    let mut combined = String::new();
    let mut names = HashSet::new();
    for i in 0..za.len() {
        let mut entry = za.by_index(i).unwrap();
        names.insert(entry.name().unwrap().to_string());
        entry.read_to_string(&mut combined).unwrap();
    }
    assert!(names.contains("2026-01-01.txt"));
    assert!(names.contains("2026-01-02.txt"));
    // SHH-107 check: level 75 must emit LXXV, not L
    assert!(combined.contains("Level LXXV"), "expected Level LXXV in:\n{combined}");
    // Anonymization check: real nicknames must never appear
    for real_nick in ["HeroPS", "HeroGG", "OppA", "OppB", "OppC"] {
        assert!(!combined.contains(real_nick), "real nick {real_nick} leaked:\n{combined}");
    }
    assert!(combined.contains("Dealt to Hero [As Kh]"));
    assert!(combined.contains("Villain_1"));

    // Verify browser /download ZIP endpoint returns valid ZIP too
    let dl_resp = download_hands_export(
        State(state),
        Json(ExportHandsFilterRequest {
            subject: Some(SubjectSpec::Alias { alias_id }),
            output_mode: Some("zip_chunks".into()),
            chunk_size: Some(100),
            anonymize: false,
            ..Default::default()
        }),
    )
    .await
    .unwrap();
    assert_eq!(dl_resp.status(), StatusCode::OK);
    let bytes = to_bytes(dl_resp.into_body(), 4 * 1024 * 1024).await.unwrap();
    let mut za_dl = zip::ZipArchive::new(std::io::Cursor::new(bytes.as_ref())).unwrap();
    assert_eq!(za_dl.len(), 1);
    assert_eq!(za_dl.by_index(0).unwrap().name().unwrap(), "hands_001.txt");
}

#[tokio::test]
async fn v5079_vychitka_zone_filter_db_and_cabinet_without_active_db() {
    let dir = std::env::temp_dir().join(format!("pd_v5079_vy_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let _g = Dir(dir.clone());
    let db_dir = dir.join("vy.pddb");
    let mut db = Database::open_or_create(&db_dir).unwrap();

    let h1 = mk_mtt_hand(Room::PokerStars, "vy1", "HeroV", "Opp1", 1100, 1_767_225_600, 1, "");
    let h2 = mk_mtt_hand(Room::PokerStars, "vy2", "HeroV", "Opp2", 1100, 1_767_225_700, 1, "");
    let h3 = mk_mtt_hand(Room::PokerStars, "vy3", "HeroV", "Opp3", 1100, 1_767_225_800, 1, "");
    db.ingest_hands("vy.txt", vec![h1, h2, h3], vec![]).unwrap();

    let hero_pid = db.resolve_player_id(Room::PokerStars, "HeroV").unwrap().unwrap();
    db.upsert_bulochka_hand_eval(&BulochkaHandEvalRecord {
        hand_uid: 1,
        hero_player_id: hero_pid,
        source: "vychitka".into(),
        worst_zone: "<10%".into(),
        primary_topic: "3BP".into(),
        primary_street: "river".into(),
        hero_dec_index: 2,
        min_hero_prob: 0.04,
        reviewed: false,
        starred: true,
        payload_json: "{}".into(),
        updated_at: 100,
    })
    .unwrap();
    db.upsert_bulochka_hand_eval(&BulochkaHandEvalRecord {
        hand_uid: 2,
        hero_player_id: hero_pid,
        source: "vychitka".into(),
        worst_zone: "10-20%".into(),
        primary_topic: "SRP".into(),
        primary_street: "turn".into(),
        hero_dec_index: 1,
        min_hero_prob: 0.15,
        reviewed: false,
        starred: false,
        payload_json: "{}".into(),
        updated_at: 100,
    })
    .unwrap();
    db.upsert_bulochka_hand_eval(&BulochkaHandEvalRecord {
        hand_uid: 3,
        hero_player_id: hero_pid,
        source: "evaluate".into(),
        worst_zone: "ok".into(),
        primary_topic: "SRP".into(),
        primary_street: "flop".into(),
        hero_dec_index: 0,
        min_hero_prob: 0.85,
        reviewed: false,
        starred: false,
        payload_json: "{}".into(),
        updated_at: 100,
    })
    .unwrap();

    let state = new_state_with_db("vy", db, &db_dir);
    {
        let mut cfg = state.global_config.lock().unwrap();
        cfg.set_setting(SETTING_BULOCHKA_API_KEY, "test_cabinet_key_5079")
            .unwrap();
    }
    let scope_key = cabinet_scope_key_from_state(&state, None).unwrap().unwrap();
    {
        let mut store = state.bulochka_cabinet.lock().unwrap();
        let sample_raw = "\
PokerStars Hand #8880001: Tournament #777, $10+$1 USD Hold'em No Limit - Level I (50/100) - 2026/01/01 12:00:00 UTC\n\
Table '777 1' 6-max Seat #1 is the button\n\
Seat 1: CabHero (2000 in chips)\n\
Seat 2: CabOpp (2000 in chips)\n\
CabHero: posts small blind 50\n\
CabOpp: posts big blind 100\n\
*** HOLE CARDS ***\n\
Dealt to CabHero [As Kc]\n\
CabHero: raises 100 to 200\n\
CabOpp: folds\n\
Uncalled bet (100) returned to CabHero\n\
CabHero collected 200 from pot\n\
*** SUMMARY ***\n\
Total pot 200 | Rake 0\n";
        store
            .upsert_cabinet_mistakes(&[BulochkaCabinetMistakeRecord {
                scope_key: scope_key.clone(),
                remote_hand_id: "rem-1".into(),
                room_hand_id: "8880001".into(),
                room: "PokerStars".into(),
                hero_nick: "CabHero".into(),
                position: "SB".into(),
                hole_cards: "As Kc".into(),
                board_cards: String::new(),
                timestamp_utc: 1_767_268_800,
                net_bb: 1.0,
                worst_zone: "<10%".into(),
                primary_topic: "UO".into(),
                primary_street: "preflop".into(),
                hero_dec_index: 0,
                min_hero_prob: 0.03,
                reviewed: false,
                starred: false,
                payload_json: "{}".into(),
                raw_text: sample_raw.into(),
                dedup_key: 0,
                updated_at: 100,
            }])
            .unwrap();
    }

    // DB mode Vychitka zones
    let check_zone = |zone: &'static str, expected: u64| {
        let st = Arc::clone(&state);
        async move {
            let Json(p) = preview_hands_export(
                State(st),
                Json(ExportHandsFilterRequest {
                    source_mode: Some("db".into()),
                    subject: Some(SubjectSpec::Player { player_id: hero_pid }),
                    vychitka_zone: Some(zone.into()),
                    ..Default::default()
                }),
            )
            .await
            .unwrap();
            assert_eq!(p.matched, expected, "zone={zone}");
        }
    };
    check_zone("10", 1).await;
    check_zone("10-20", 1).await;
    check_zone("20", 2).await;

    // Now test Cabinet export with NO active .pddb opened at all!
    {
        let mut mgr = state.db_mgr.write().unwrap();
        mgr.active_path = None;
        mgr.databases.clear();
    }
    let Json(cab_prev) = preview_hands_export(
        State(state.clone()),
        Json(ExportHandsFilterRequest {
            source_mode: Some("cabinet".into()),
            vychitka_zone: Some("10".into()),
            ..Default::default()
        }),
    )
    .await
    .unwrap();
    assert_eq!(cab_prev.matched, 1);

    let cab_txt = dir.join("cab_anon.txt");
    let Json(cab_job) = start_hands_export(
        State(state.clone()),
        Json(ExportHandsStartRequest {
            query: ExportHandsFilterRequest {
                source_mode: Some("cabinet".into()),
                vychitka_zone: Some("10".into()),
                anonymize: true,
                ..Default::default()
            },
            output_path: cab_txt.display().to_string(),
        }),
    )
    .await
    .unwrap();
    let cab_done = wait_export_job_done(&state, &cab_job.job_id).await;
    assert_eq!(cab_done.status, "done");
    assert_eq!(cab_done.exported, 1);
    let txt_body = std::fs::read_to_string(&cab_txt).unwrap();
    assert!(!txt_body.contains("CabHero") && !txt_body.contains("CabOpp"));
    assert!(txt_body.contains("Dealt to Hero [As Kc]"));
}

#[tokio::test]
async fn v5079_shh101_two_db_noraw_reimport_no_collision_and_svc104_400() {
    let dir = std::env::temp_dir().join(format!("pd_v5079_shh101_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let _g = Dir(dir.clone());

    let db1_dir = dir.join("db1.pddb");
    let db2_dir = dir.join("db2.pddb");
    let db3_dir = dir.join("db3.pddb");
    let mut db1 = Database::open_or_create(&db1_dir).unwrap();
    let mut db2 = Database::open_or_create(&db2_dir).unwrap();

    let c1 = mk_mtt_hand(Room::PokerStars, "100001", "Alice", "Bob", 1100, 1_767_225_600, 2, "");
    let c2 = mk_mtt_hand(Room::PokerStars, "200002", "Charlie", "Dave", 2200, 1_767_226_600, 4, "");
    db1.ingest_hands("a.txt", vec![c1], vec![]).unwrap();
    db2.ingest_hands("b.txt", vec![c2], vec![]).unwrap();

    // Both DBs assigned local hand_uid == 1; exported HH must get non-colliding Hand # IDs
    let s1 = db1.get_hand_by_uid(1).unwrap().unwrap();
    let s2 = db2.get_hand_by_uid(1).unwrap().unwrap();
    let hh1 = build_export_hh(&db1, &s1, None);
    let hh2 = build_export_hh(&db2, &s2, None);

    let r1 = parse_hand_auto(&hh1).unwrap();
    let r2 = parse_hand_auto(&hh2).unwrap();
    assert_ne!(r1.room_hand_id, r2.room_hand_id, "SHH-101 collision:\n{hh1}\nvs\n{hh2}");

    let ch1 = canonicalize_and_verify(r1, 1, 1).unwrap();
    let ch2 = canonicalize_and_verify(r2, 1, 2).unwrap();
    let mut db3 = Database::open_or_create(&db3_dir).unwrap();
    db3.ingest_hands("reimport.txt", vec![ch1, ch2], vec![]).unwrap();
    assert_eq!(db3.fast_live_hand_count(), 2, "both re-imported hands must survive without dedup collision");

    // Verify anonymized option strips player names from DB hand too
    let hh1_anon = build_export_hh_with_options(
        &db1,
        &s1,
        None,
        ExportHhOptions {
            force_ps_format: true,
            anonymize: true,
        },
    );
    assert!(!hh1_anon.contains("Alice") && !hh1_anon.contains("Bob"));
    assert!(hh1_anon.contains("Hero") && hh1_anon.contains("Villain_1"));

    // SVC-104: invalid export path errors must return 400 BAD_REQUEST, never 500
    let state = new_state_with_db("svc104", db1, &db1_dir);
    let err_dir = start_hands_export(
        State(state.clone()),
        Json(ExportHandsStartRequest {
            query: ExportHandsFilterRequest::default(),
            output_path: dir.display().to_string(),
        }),
    )
    .await
    .expect_err("directory path must be rejected");
    assert_eq!(err_dir.status, StatusCode::BAD_REQUEST);

    let missing_parent = dir.join("no_such_subdir").join("out.txt");
    let err_missing = start_hands_export(
        State(state.clone()),
        Json(ExportHandsStartRequest {
            query: ExportHandsFilterRequest::default(),
            output_path: missing_parent.display().to_string(),
        }),
    )
    .await
    .expect_err("missing parent dir must be rejected");
    assert_eq!(err_missing.status, StatusCode::BAD_REQUEST);

    // Cancel check on nonexistent job -> 404
    let err_404 = cancel_hands_export_job(State(state), AxumPath("exp-999999".into()))
        .await
        .expect_err("unknown job must return 404");
    assert_eq!(err_404.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn v5079_zip_chunks_splits_over_100_and_hand_uids_spot_mode() {
    let dir = std::env::temp_dir().join(format!("pd_v5079_chunks_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let _g = Dir(dir.clone());
    let db_dir = dir.join("chunks.pddb");
    let mut db = Database::open_or_create(&db_dir).unwrap();

    let mut hands = Vec::with_capacity(105);
    for i in 0..105i64 {
        hands.push(mk_mtt_hand(
            Room::PokerStars,
            &format!("chk_{i}"),
            "ChunkHero",
            "ChunkOpp",
            1100,
            1_767_225_600 + i * 10,
            5,
            "",
        ));
    }
    db.ingest_hands("chunks.txt", hands, vec![]).unwrap();
    let hero_pid = db.resolve_player_id(Room::PokerStars, "ChunkHero").unwrap().unwrap();
    let state = new_state_with_db("chunks", db, &db_dir);

    let zip_out = dir.join("chunks_100.zip");
    let Json(started) = start_hands_export(
        State(state.clone()),
        Json(ExportHandsStartRequest {
            query: ExportHandsFilterRequest {
                source_mode: Some("hand_uids".into()),
                subject: Some(SubjectSpec::Player { player_id: hero_pid }),
                hand_uids: Some((1..=105u64).collect()),
                output_mode: Some("zip_chunks".into()),
                chunk_size: Some(100),
                ..Default::default()
            },
            output_path: zip_out.display().to_string(),
        }),
    )
    .await
    .unwrap();
    let done = wait_export_job_done(&state, &started.job_id).await;
    assert_eq!(done.status, "done");
    assert_eq!(done.exported, 105);
    assert_eq!(done.files_written, 2);

    let mut za = zip::ZipArchive::new(std::fs::File::open(&zip_out).unwrap()).unwrap();
    assert_eq!(za.len(), 2);
    let mut first = String::new();
    let mut second = String::new();
    za.by_name("hands_001.txt").unwrap().read_to_string(&mut first).unwrap();
    za.by_name("hands_002.txt").unwrap().read_to_string(&mut second).unwrap();
    assert_eq!(first.matches("PokerStars Hand #").count(), 100);
    assert_eq!(second.matches("PokerStars Hand #").count(), 5);
}

#[tokio::test]
async fn v5120_pot_report_export_cache_hit_miss_dedups_and_drills() {
    let dir = std::env::temp_dir().join(format!("pd_v5120_pot_export_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let _g = Dir(dir.clone());
    let db_dir = dir.join("pots.pddb");
    let mut db = Database::open_or_create(&db_dir).unwrap();

    let mut hands = Vec::with_capacity(24);
    for i in 0..24i64 {
        hands.push(mk_mtt_hand(
            Room::PokerStars,
            &format!("pot_{i}"),
            "PotHero",
            "PotOpp",
            1100,
            1_767_225_600 + i * 10,
            5,
            "",
        ));
    }
    db.ingest_hands("pots.txt", hands, vec![]).unwrap();
    let state = new_state_with_db("pots", db, &db_dir);

    let pot_req: crate::handlers_research::PotsReportRequest =
        serde_json::from_value(serde_json::json!({
            "subject": { "kind": "all" }
        }))
        .unwrap();

    // 1. Cache MISS preview & export (Subject::All has 2 seats per hand => must dedup to 24 unique hands)
    let Json(miss_prev) = preview_hands_export(
        State(state.clone()),
        Json(ExportHandsFilterRequest {
            source_mode: Some("pot_report".into()),
            pot_report_req: Some(pot_req.clone()),
            ..Default::default()
        }),
    )
    .await
    .unwrap();
    assert_eq!(miss_prev.source_mode, "pot_report");
    assert_eq!(miss_prev.matched, 24);

    let out_miss = dir.join("miss.txt");
    let Json(started_miss) = start_hands_export(
        State(state.clone()),
        Json(ExportHandsStartRequest {
            query: ExportHandsFilterRequest {
                source_mode: Some("pot_report".into()),
                pot_report_req: Some(pot_req.clone()),
                output_mode: Some("single_txt".into()),
                ..Default::default()
            },
            output_path: out_miss.display().to_string(),
        }),
    )
    .await
    .unwrap();
    let done_miss = wait_export_job_done(&state, &started_miss.job_id).await;
    assert_eq!(done_miss.status, "done");
    assert_eq!(done_miss.exported, 24);
    let txt_miss = std::fs::read_to_string(&out_miss).unwrap();
    assert_eq!(txt_miss.matches("PokerStars Hand #").count(), 24);

    // 2. Populate pots_report_index_cache via compute_pots_report and verify Cache HIT parity
    let _ = crate::handlers_research::compute_pots_report(
        State(state.clone()),
        Json(pot_req.clone()),
    )
    .await
    .unwrap();

    let Json(hit_prev) = preview_hands_export(
        State(state.clone()),
        Json(ExportHandsFilterRequest {
            source_mode: Some("pot_report".into()),
            pot_report_req: Some(pot_req.clone()),
            ..Default::default()
        }),
    )
    .await
    .unwrap();
    assert_eq!(hit_prev.matched, 24);

    let out_hit = dir.join("hit.txt");
    let Json(started_hit) = start_hands_export(
        State(state.clone()),
        Json(ExportHandsStartRequest {
            query: ExportHandsFilterRequest {
                source_mode: Some("pot_report".into()),
                pot_report_req: Some(pot_req.clone()),
                output_mode: Some("single_txt".into()),
                ..Default::default()
            },
            output_path: out_hit.display().to_string(),
        }),
    )
    .await
    .unwrap();
    let done_hit = wait_export_job_done(&state, &started_hit.job_id).await;
    assert_eq!(done_hit.status, "done");
    assert_eq!(done_hit.exported, 24);
    let txt_hit = std::fs::read_to_string(&out_hit).unwrap();
    assert_eq!(txt_hit.matches("PokerStars Hand #").count(), 24);

    // 3. Drilldown filtering by position (2-handed seats are SB and BB => 24 unique hands each, CO => 0)
    let drill_bb = pd_stats::PotBucketDrill::Position {
        position: "BB".to_string(),
    };
    let Json(bb_prev) = preview_hands_export(
        State(state.clone()),
        Json(ExportHandsFilterRequest {
            source_mode: Some("pot_report".into()),
            pot_report_req: Some(pot_req.clone()),
            pot_drill: Some(drill_bb),
            ..Default::default()
        }),
    )
    .await
    .unwrap();
    assert_eq!(bb_prev.matched, 24);

    let drill_co = pd_stats::PotBucketDrill::Position {
        position: "CO".to_string(),
    };
    let Json(co_prev) = preview_hands_export(
        State(state.clone()),
        Json(ExportHandsFilterRequest {
            source_mode: Some("pot_report".into()),
            pot_report_req: Some(pot_req.clone()),
            pot_drill: Some(drill_co),
            ..Default::default()
        }),
    )
    .await
    .unwrap();
    assert_eq!(co_prev.matched, 0);

    // 4. Subject::All anonymized PokerStars HH export on BB drill MUST preserve real Hero (As Kh), never substituting PotOpp!
    let out_anon = dir.join("bb_anon.txt");
    let Json(started_anon) = start_hands_export(
        State(state.clone()),
        Json(ExportHandsStartRequest {
            query: ExportHandsFilterRequest {
                source_mode: Some("pot_report".into()),
                pot_report_req: Some(pot_req.clone()),
                pot_drill: Some(pd_stats::PotBucketDrill::Position {
                    position: "BB".to_string(),
                }),
                anonymize: true,
                output_mode: Some("single_txt".into()),
                expected_db_uuid: miss_prev.db_uuid.clone(),
                expected_db_snapshot_sig: miss_prev.db_snapshot_sig.clone(),
                ..Default::default()
            },
            output_path: out_anon.display().to_string(),
        }),
    )
    .await
    .unwrap();
    let done_anon = wait_export_job_done(&state, &started_anon.job_id).await;
    assert_eq!(done_anon.status, "done");
    assert_eq!(done_anon.exported, 24);
    let txt_anon = std::fs::read_to_string(&out_anon).unwrap();
    assert_eq!(
        txt_anon.matches("Dealt to Hero [As Kh]").count(),
        24,
        "Subject::All BB drill export must keep real Hero hole cards [As Kh]"
    );

    // 5. Snapshot drift guard rejects stale db_uuid / db_snapshot_sig with 409 Conflict
    assert!(miss_prev.db_uuid.is_some() && miss_prev.db_snapshot_sig.is_some());
    let stale_uuid = preview_hands_export(
        State(state.clone()),
        Json(ExportHandsFilterRequest {
            source_mode: Some("pot_report".into()),
            pot_report_req: Some(pot_req.clone()),
            expected_db_uuid: Some("00000000-0000-0000-0000-000000000000".into()),
            ..Default::default()
        }),
    )
    .await
    .err()
    .expect("stale db_uuid must fail");
    assert_eq!(stale_uuid.status, StatusCode::CONFLICT);

    let stale_sig = preview_hands_export(
        State(state.clone()),
        Json(ExportHandsFilterRequest {
            source_mode: Some("pot_report".into()),
            pot_report_req: Some(pot_req.clone()),
            expected_db_snapshot_sig: Some("stale_sig_123".into()),
            ..Default::default()
        }),
    )
    .await
    .err()
    .expect("stale db_snapshot_sig must fail");
    assert_eq!(stale_sig.status, StatusCode::CONFLICT);

    // 6. Missing pot_report_req fails cleanly with 400
    let err = preview_hands_export(
        State(state.clone()),
        Json(ExportHandsFilterRequest {
            source_mode: Some("pot_report".into()),
            ..Default::default()
        }),
    )
    .await;
    assert!(err.is_err());
}

#[tokio::test]
async fn v5120_pot_report_cache_miss_dedups_across_player_sorted_flushes() {
    let dir = std::env::temp_dir().join(format!("pd_v5120_bitset_dedup_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let _g = Dir(dir.clone());
    let db_dir = dir.join("bitset.pddb");
    let mut db = Database::open_or_create(&db_dir).unwrap();

    // 700 hands * 2 players = 1,400 player recs (> 1,024 pending flush threshold).
    // PlayerHandRecs inside a segment are sorted by player_id (all Hero recs, then all Opp recs),
    // so the same hand_local_idx lands in DIFFERENT pending flushes!
    let mut hands = Vec::with_capacity(700);
    for i in 0..700i64 {
        hands.push(mk_mtt_hand(
            Room::PokerStars,
            &format!("bs_{i}"),
            "AlphaHero",
            "ZetaOpp",
            1100,
            1_767_225_600 + i * 10,
            5,
            "",
        ));
    }
    db.ingest_hands("bitset.txt", hands, vec![]).unwrap();
    let state = new_state_with_db("bitset", db, &db_dir);
    let pot_req: crate::handlers_research::PotsReportRequest =
        serde_json::from_value(serde_json::json!({
            "subject": { "kind": "all" }
        }))
        .unwrap();

    // Cache MISS preview (count_only = true)
    let Json(prev) = preview_hands_export(
        State(state.clone()),
        Json(ExportHandsFilterRequest {
            source_mode: Some("pot_report".into()),
            pot_report_req: Some(pot_req.clone()),
            ..Default::default()
        }),
    )
    .await
    .unwrap();
    assert_eq!(prev.matched, 700, "bitset dedup must return 700 unique hands, not 1400");

    // Cache MISS full streaming export (count_only = false)
    let out = dir.join("bitset.txt");
    let Json(started) = start_hands_export(
        State(state.clone()),
        Json(ExportHandsStartRequest {
            query: ExportHandsFilterRequest {
                source_mode: Some("pot_report".into()),
                pot_report_req: Some(pot_req),
                output_mode: Some("single_txt".into()),
                ..Default::default()
            },
            output_path: out.display().to_string(),
        }),
    )
    .await
    .unwrap();
    let done = wait_export_job_done(&state, &started.job_id).await;
    assert_eq!(done.status, "done");
    assert_eq!(done.exported, 700);
    let txt = std::fs::read_to_string(&out).unwrap();
    assert_eq!(txt.matches("PokerStars Hand #").count(), 700);
}
