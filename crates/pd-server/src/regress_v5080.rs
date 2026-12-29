use crate::dto::{build_query_filter, FilterSpec};
use crate::handlers_bulochka::{
    cabinet_scope_key, format_hand_as_ps_tournament_utc, sync_cloud_evals_and_study_sets,
    sync_single_upload_inner, sync_vychitka_cabinet, SyncCabinetRequest, UPLOAD_SCOPE_STATE_KEY,
};
use crate::handlers_hands::{
    create_starred_folder, delete_starred_hand, list_starred_folders, list_starred_hand_ids,
    list_starred_hands, upsert_starred_hand, CreateStarredFolderRequest, DeleteStarredHandQuery,
    StarredHandsQuery, UpsertStarredHandRequest,
};
use crate::importer::{
    finalize_import_summaries, stream_process_paths_with_dedup_in_dir, ImportJobManager,
    SummaryCollector,
};
use crate::{AppState, ServerConfig};
use axum::extract::{Path as AxumPath, Query, State};
use axum::Json;
use pd_model::{
    canonicalize_and_verify, ActionKind, BoardSet, Currency, GameFormat, GameType, HoleCards,
    Position, RawEvent, RawParsedHand, RawSeat, Room, Street,
};
use pd_parsers::parse_hand_auto;
use pd_stats::canonical_table_position;
use pd_storage::{
    BulochkaCabinetMistakeRecord, BulochkaHandEvalRecord, BulochkaStudySetRecord, Database,
    SETTING_BULOCHKA_API_KEY, SETTING_BULOCHKA_BASE_URL,
};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

struct Dir(PathBuf);
impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn temp_test_dir(tag: &str) -> (Dir, PathBuf) {
    let dir = std::env::temp_dir().join(format!("pd_v5080_{tag}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    (Dir(dir.clone()), dir)
}

fn new_state(dir: &std::path::Path, db_dir: Option<&PathBuf>) -> Arc<AppState> {
    let cfg = ServerConfig {
        host: "127.0.0.1".into(),
        port: 0,
        initial_db: None,
        ui_dist_dir: None,
        ..Default::default()
    };
    let state = AppState::new_with_config_path(cfg, dir.join("cfg.sqlite")).unwrap();
    if let Some(p) = db_dir {
        state.set_active_db(p).unwrap();
    }
    state
}

fn mk_ps_mtt_hand_text(hand_id: u64, hero_name: &str, tourney_id: u64, hole: &str) -> String {
    format!(
        "PokerStars Hand #{hand_id}: Tournament #{tourney_id}, $10+$1 USD Hold'em No Limit - Level I (50/100) - 2026/11/01 12:00:00 UTC\n\
         Table '{tourney_id} 1' 6-max Seat #1 is the button\n\
         Seat 1: {hero_name} (5000 in chips)\n\
         Seat 2: Villain (5000 in chips)\n\
         {hero_name}: posts small blind 50\n\
         Villain: posts big blind 100\n\
         *** HOLE CARDS ***\n\
         Dealt to {hero_name} [{hole}]\n\
         {hero_name}: raises 150 to 250\n\
         Villain: folds\n\
         Uncalled bet (150) returned to {hero_name}\n\
         {hero_name} collected 200 from pot\n\
         *** SUMMARY ***\n\
         Total pot 200 | Rake 0\n"
    )
}

fn mk_canonical_mtt(
    room: Room,
    hid: &str,
    tid: Option<&str>,
    buyin_cents: i32,
    bounty_pool_cents: i32,
    buyin_currency: Currency,
    buyin_known: bool,
    format: GameFormat,
) -> pd_model::CanonicalHand {
    let raw = RawParsedHand {
        room,
        room_hand_id: hid.into(),
        tournament_id: tid.map(str::to_string),
        table_name: "T1".into(),
        game_type: GameType::Nlh,
        format,
        currency: Currency::Chips,
        table_max: 6,
        button_seat: 1,
        timestamp_utc: 1_767_225_600,
        sb_units: 50_000,
        bb_units: 100_000,
        ante_units: 0,
        straddle_units: 0,
        buyin_cents,
        bounty_pool_cents,
        buyin_currency,
        buyin_known,
        tournament_level: 3,
        rake_units: 0,
        splash_fee_units: 0,
        splash_dropped_units: 0,
        jackpot_units: 0,
        cashout_fee_units: 0,
        total_pot_reported: Some(250_000),
        is_rit: false,
        is_two_boards: false,
        is_bomb_pot: false,
        fixed_short_bb: false,
        seats: vec![
            RawSeat {
                seat_no: 1,
                player_name: "Hero".into(),
                starting_stack: 5_000_000,
                hole_cards: HoleCards::parse_tokens("As Kh"),
                is_hero: true,
                is_sitting_out: false,
                bounty: if format == GameFormat::Pko { 50_000 } else { 0 },
                showed_hand: false,
                mucked_hand: false,
            },
            RawSeat {
                seat_no: 2,
                player_name: "Villain".into(),
                starting_stack: 5_000_000,
                hole_cards: HoleCards::EMPTY,
                is_hero: false,
                is_sitting_out: false,
                bounty: if format == GameFormat::Pko { 50_000 } else { 0 },
                showed_hand: false,
                mucked_hand: false,
            },
        ],
        events: vec![
            RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, 50_000),
            RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, 100_000),
            RawEvent {
                actor_seat: 1,
                street: Street::Preflop,
                action: ActionKind::Raise,
                amount: 250_000,
                is_raise_to: true,
                is_allin_marked: false,
                board_idx: 0,
                time_ms: 0,
                synthesized: false,
            },
            RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
            RawEvent::simple(1, Street::Preflop, ActionKind::UncalledReturn, 150_000),
            RawEvent::simple(1, Street::Showdown, ActionKind::Collect, 200_000),
        ],
        boards: BoardSet::default(),
        raw_text: String::new(),
    };
    canonicalize_and_verify(raw, 1, 1).unwrap()
}

fn make_pos_labels_for_n_players(n: u8) -> Vec<&'static str> {
    let mut seats = Vec::with_capacity(n as usize);
    for s in 1..=n {
        seats.push(RawSeat {
            seat_no: s,
            player_name: format!("P{s}"),
            starting_stack: 10_000_000,
            hole_cards: if s == 1 {
                HoleCards::parse_tokens("As Ah")
            } else {
                HoleCards::EMPTY
            },
            is_hero: s == 1,
            is_sitting_out: false,
            bounty: 0,
            showed_hand: false,
            mucked_hand: false,
        });
    }
    let sb_seat = if n == 2 { 1 } else { 2 };
    let bb_seat = if n == 2 { 2 } else { 3 };
    let mut events = vec![
        RawEvent::simple(sb_seat, Street::Preflop, ActionKind::PostSb, 50_000),
        RawEvent::simple(bb_seat, Street::Preflop, ActionKind::PostBb, 100_000),
    ];
    let first_act = if n == 2 { 1 } else if n == 3 { 1 } else { 4 };
    let order: Vec<u8> = (0..n).map(|k| ((first_act - 1 + k) % n) + 1).collect();
    for (idx, &seat_no) in order.iter().enumerate() {
        if idx + 1 < order.len() {
            events.push(RawEvent::simple(seat_no, Street::Preflop, ActionKind::Fold, 0));
        }
    }
    let last_seat = *order.last().unwrap();
    events.push(RawEvent::simple(last_seat, Street::Showdown, ActionKind::Collect, 150_000));
    let raw = RawParsedHand {
        room: Room::PokerStars,
        room_hand_id: format!("pos_{n}"),
        tournament_id: None,
        table_name: "T".into(),
        game_type: GameType::Nlh,
        format: GameFormat::Cash,
        currency: Currency::Usd,
        table_max: n.max(6),
        button_seat: 1,
        timestamp_utc: 1_767_225_600,
        sb_units: 50_000,
        bb_units: 100_000,
        ante_units: 0,
        straddle_units: 0,
        buyin_cents: 0,
        bounty_pool_cents: 0,
        buyin_currency: Currency::Usd,
        buyin_known: false,
        tournament_level: 0,
        rake_units: 0,
        splash_fee_units: 0,
        splash_dropped_units: 0,
        jackpot_units: 0,
        cashout_fee_units: 0,
        total_pot_reported: Some(150_000),
        is_rit: false,
        is_two_boards: false,
        is_bomb_pot: false,
        fixed_short_bb: false,
        seats,
        events,
        boards: BoardSet::default(),
        raw_text: String::new(),
    };
    let ch = canonicalize_and_verify(raw, 1, 1).unwrap();
    let start_pos = match n {
        2 => 0usize,
        3 => 0usize,
        _ => 3usize, // first preflop actor (leftmost active seat)
    };
    let mut out = Vec::with_capacity(n as usize);
    for k in 0..n {
        let s = ((start_pos as u8 + k) % n) + 1;
        let p = ch.players.iter().find(|p| p.rec.seat_no == s).unwrap();
        out.push(Position::from_u8(canonical_table_position(&ch.hand_rec, &p.rec)).as_str());
    }
    out
}

#[test]
fn v5080_positions_cut_from_left_sta101_and_hidden_aliases() {
    assert_eq!(
        make_pos_labels_for_n_players(10),
        vec!["EP", "EP1", "EP2", "MP", "LJ", "HJ", "CO", "BTN", "SB", "BB"]
    );
    assert_eq!(
        make_pos_labels_for_n_players(9),
        vec!["EP1", "EP2", "MP", "LJ", "HJ", "CO", "BTN", "SB", "BB"]
    );
    assert_eq!(
        make_pos_labels_for_n_players(8),
        vec!["EP2", "MP", "LJ", "HJ", "CO", "BTN", "SB", "BB"]
    );
    assert_eq!(
        make_pos_labels_for_n_players(7),
        vec!["MP", "LJ", "HJ", "CO", "BTN", "SB", "BB"]
    );

    // STA-101: server FilterSpec "MP" must map cleanly to Position::Utg2 (MP), NOT Position::Lj
    let f_mp = build_query_filter(Some(&FilterSpec {
        positions: vec!["MP".into()],
        ..Default::default()
    }))
    .unwrap();
    assert_eq!(f_mp.positions, vec![Position::Utg2]);
    assert!(!f_mp.positions.contains(&Position::Lj));

    // Canonical names + hidden legacy aliases
    let f_ep = build_query_filter(Some(&FilterSpec {
        positions: vec!["EP".into()],
        ..Default::default()
    }))
    .unwrap();
    assert_eq!(f_ep.positions, vec![Position::Ep]);

    let f_ep1_alias = build_query_filter(Some(&FilterSpec {
        positions: vec!["UTG".into()],
        ..Default::default()
    }))
    .unwrap();
    assert_eq!(f_ep1_alias.positions, vec![Position::Utg]);

    let f_ep2_alias = build_query_filter(Some(&FilterSpec {
        positions: vec!["UTG+1".into()],
        ..Default::default()
    }))
    .unwrap();
    assert_eq!(f_ep2_alias.positions, vec![Position::Utg1]);

    let f_mp_alias = build_query_filter(Some(&FilterSpec {
        positions: vec!["UTG+2".into()],
        ..Default::default()
    }))
    .unwrap();
    assert_eq!(f_mp_alias.positions, vec![Position::Utg2]);
}

#[test]
fn v5080_vya102_export_distinct_tour_id_eur_pko_freeroll_unknown() {
    let (_g, dir) = temp_test_dir("vya102");
    let db_dir = dir.join("t.pddb");
    let mut db = Database::open_or_create(&db_dir).unwrap();

    // Two different tournaments with identical buyin_cents in the SAME upload must get distinct `Tournament #`!
    let h_eur_1 = mk_canonical_mtt(
        Room::PokerStars,
        "10001",
        Some("111222333"),
        1000,
        0,
        Currency::Eur,
        true,
        GameFormat::Mtt,
    );
    let h_eur_2 = mk_canonical_mtt(
        Room::PokerStars,
        "10002",
        Some("444555666"),
        1000,
        0,
        Currency::Eur,
        true,
        GameFormat::Mtt,
    );
    let h_pko = mk_canonical_mtt(
        Room::PokerStars,
        "10003",
        Some("777888999"),
        1100,
        500,
        Currency::Usd,
        true,
        GameFormat::Pko,
    );
    let h_free = mk_canonical_mtt(
        Room::PokerStars,
        "10004",
        Some("121212121"),
        0,
        0,
        Currency::Usd,
        true,
        GameFormat::Mtt,
    );
    let h_unk = mk_canonical_mtt(
        Room::PokerStars,
        "10005",
        Some("343434343"),
        0,
        0,
        Currency::Chips,
        false,
        GameFormat::Mtt,
    );
    db.ingest_hands("mtt.txt", vec![h_eur_1, h_eur_2, h_pko, h_free, h_unk], vec![])
        .unwrap();
    let pid = db.resolve_player_id(Room::PokerStars, "Hero").unwrap().unwrap();

    let (_, _, hh1) = format_hand_as_ps_tournament_utc(&db, &db.get_hand_by_uid(1).unwrap().unwrap(), pid).unwrap();
    let (_, _, hh2) = format_hand_as_ps_tournament_utc(&db, &db.get_hand_by_uid(2).unwrap().unwrap(), pid).unwrap();
    let (_, _, hh3) = format_hand_as_ps_tournament_utc(&db, &db.get_hand_by_uid(3).unwrap().unwrap(), pid).unwrap();
    let (_, _, hh4) = format_hand_as_ps_tournament_utc(&db, &db.get_hand_by_uid(4).unwrap().unwrap(), pid).unwrap();
    let (_, _, hh5) = format_hand_as_ps_tournament_utc(&db, &db.get_hand_by_uid(5).unwrap().unwrap(), pid).unwrap();

    let extract_tid = |hh: &str| -> String {
        let first = hh.lines().next().unwrap();
        let after = first.split("Tournament #").nth(1).unwrap();
        after.split(',').next().unwrap().to_string()
    };
    assert_ne!(
        extract_tid(&hh1),
        extract_tid(&hh2),
        "distinct tournaments in same upload/buyin must have distinct Tournament # headers"
    );
    assert!(hh1.lines().next().unwrap().contains("€9.00+€1.00 EUR Hold'em No Limit"), "got: {}", hh1.lines().next().unwrap());
    assert!(!hh1.lines().next().unwrap().contains("USD"));
    assert!(hh3.lines().next().unwrap().contains("$4.90+$5.00+$1.10 USD Hold'em No Limit"), "got: {}", hh3.lines().next().unwrap());
    assert!(hh4.lines().next().unwrap().contains(", Freeroll Hold'em No Limit"), "got: {}", hh4.lines().next().unwrap());
    assert!(!hh4.lines().next().unwrap().contains("$1.00"));
    assert!(hh5.lines().next().unwrap().contains(", Hold'em No Limit"), "got: {}", hh5.lines().next().unwrap());
    assert!(!hh5.lines().next().unwrap().contains("$1.00"));
}

#[tokio::test]
async fn v5080_vya103_student_scope_isolation_in_upload_sync() {
    let (_g, dir) = temp_test_dir("vya103");
    let db_dir = dir.join("t.pddb");
    let _ = Database::open_or_create(&db_dir).unwrap();
    let state = new_state(&dir, Some(&db_dir));
    let db_arc = state.active_db().unwrap().1;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");

    let srv = tokio::spawn(async move {
        for _ in 0..8 {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let mut buf = [0u8; 4096];
            let n = sock.read(&mut buf).await.unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]);
            let first_line = req.lines().next().unwrap_or("");
            let body = if first_line.contains("/mistakes") {
                r#"{"mistakes":[{"hand_id":"stu_h1","zone":"<10%","hero_action":"fold","models_consensus":"call","nick":"StudentAlpha","spot":{"street":"flop","pot_bb":6.0,"to_call_bb":2.0}}],"has_more":false,"total":1}"#.to_string()
            } else {
                r#"{"status":"done","hands":1,"mistakes":1,"player":"StudentAlpha"}"#.to_string()
            };
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        }
    });

    // Persist coach->student scope for upload `up_persisted`, and call without explicit arg!
    {
        let cab = state.bulochka_cabinet.lock().unwrap();
        cab.set_cloud_sync_value(UPLOAD_SCOPE_STATE_KEY, "up_persisted", "StudentAlpha")
            .unwrap();
    }
    sync_single_upload_inner(&state, &db_arc, &base_url, "k_coach", "up_persisted", None)
        .await
        .expect("upload sync must succeed");

    let student_scope = cabinet_scope_key(&base_url, "k_coach", Some("StudentAlpha"));
    let default_scope = cabinet_scope_key(&base_url, "k_coach", None);
    let cab = state.bulochka_cabinet.lock().unwrap();
    assert_eq!(cab.count_cabinet_mistakes(&student_scope).unwrap(), 1);
    assert_eq!(cab.count_cabinet_mistakes(&default_scope).unwrap(), 0);
    drop(cab);
    srv.abort();
}

#[tokio::test]
async fn v5080_vyb101_vyb102_cabinet_prunes_and_syncs_unstar_preserving_local_evaluate() {
    let (_g, dir) = temp_test_dir("vyb101_102");
    let db_dir = dir.join("cab.pddb");
    let mut db = Database::open_or_create(&db_dir).unwrap();
    let h_keep = parse_hand_auto(&mk_ps_mtt_hand_text(508001, "CabHero", 99101, "As Kh")).unwrap();
    let h_eval_local = parse_hand_auto(&mk_ps_mtt_hand_text(508002, "CabHero", 99102, "Qd Qc")).unwrap();
    db.ingest_hands(
        "cab.txt",
        vec![
            canonicalize_and_verify(h_keep, 1, 1).unwrap(),
            canonicalize_and_verify(h_eval_local, 2, 1).unwrap(),
        ],
        vec![],
    )
    .unwrap();
    let hero_pid = db.resolve_player_id(Room::PokerStars, "CabHero").unwrap().unwrap();
    // Seed local `.pddb`: uid 1 is `vychitka`/`cabinet` (reviewed=true, starred=true), uid 2 is `evaluate` (reviewed=true, starred=true)
    db.upsert_bulochka_hand_eval(&BulochkaHandEvalRecord {
        hand_uid: 1,
        hero_player_id: hero_pid,
        source: "vychitka".into(),
        worst_zone: "<10%".into(),
        primary_topic: "Cbet".into(),
        primary_street: "preflop".into(),
        hero_dec_index: 0,
        min_hero_prob: 0.05,
        reviewed: true,
        starred: true,
        payload_json: "{\"decisions\":[]}".into(),
        updated_at: 100,
    })
    .unwrap();
    db.upsert_bulochka_hand_eval(&BulochkaHandEvalRecord {
        hand_uid: 2,
        hero_player_id: hero_pid,
        source: "evaluate".into(),
        worst_zone: "<10%".into(),
        primary_topic: "3Bet".into(),
        primary_street: "preflop".into(),
        hero_dec_index: 0,
        min_hero_prob: 0.04,
        reviewed: true,
        starred: true,
        payload_json: "{\"decisions\":[]}".into(),
        updated_at: 100,
    })
    .unwrap();
    drop(db);

    let state = new_state(&dir, Some(&db_dir));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");
    {
        let mut cfg = state.global_config.lock().unwrap();
        cfg.set_setting(SETTING_BULOCHKA_API_KEY, "cab_test_key").unwrap();
        cfg.set_setting(SETTING_BULOCHKA_BASE_URL, &base_url).unwrap();
    }

    let scope_key = cabinet_scope_key(&base_url, "cab_test_key", None);
    // Pre-seed cabinet store with 3 mistakes: keep (reviewed/starred=true), deleted (2026-11), old_month (2026-10)
    {
        let mut cab = state.bulochka_cabinet.lock().unwrap();
        let mk_cab = |rid: &str, m: &str, ts: i64| BulochkaCabinetMistakeRecord {
            scope_key: scope_key.clone(),
            remote_hand_id: rid.into(),
            room_hand_id: rid.into(),
            room: "PokerStars".into(),
            hero_nick: "CabHero".into(),
            position: "SB".into(),
            hole_cards: "As Kh".into(),
            board_cards: "".into(),
            timestamp_utc: ts,
            net_bb: -2.0,
            worst_zone: "<10%".into(),
            primary_topic: "Cbet".into(),
            primary_street: "preflop".into(),
            hero_dec_index: 0,
            min_hero_prob: 0.05,
            reviewed: true,
            starred: true,
            payload_json: format!("{{\"hand_id\":\"{rid}\",\"month\":\"{m}\",\"decisions\":[]}}"),
            raw_text: "".into(),
            dedup_key: 0,
            updated_at: 100,
        };
        cab.upsert_cabinet_mistakes(&[
            mk_cab("508001", "2026-11", 1_794_000_000),
            mk_cab("999_deleted", "2026-11", 1_794_000_100),
            mk_cab("888_emptied_oct", "2026-10", 1_760_000_000),
        ])
        .unwrap();
    }

    let srv = tokio::spawn(async move {
        for _ in 0..10 {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let mut buf = [0u8; 4096];
            let n = sock.read(&mut buf).await.unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]);
            let first = req.lines().next().unwrap_or("");
            let body = if first.contains("/api/v1/cabinet/mistakes") {
                // Server now has ONLY 508001 (un-reviewed + un-starred!) and 508002 (un-starred)
                r#"{"mistakes":[{"hand_id":"508001","room":"PokerStars","nick":"CabHero","month":"2026-11","zone":"<10%","hero_action":"fold","models_consensus":"call","done":false,"starred":false,"spot":{"street":"preflop","pot_bb":1.5,"to_call_bb":1.0}},{"hand_id":"508002","room":"PokerStars","nick":"CabHero","month":"2026-11","zone":"<10%","hero_action":"fold","models_consensus":"call","done":false,"starred":false,"spot":{"street":"preflop","pot_bb":1.5,"to_call_bb":1.0}}],"has_more":false,"total":2}"#.to_string()
            } else if first.contains("/api/v1/cabinet/evals") || first.contains("/api/v1/cabinet/study-sets") {
                r#"{"evals":[],"study_sets":[],"deleted_ids":[],"has_more":false}"#.to_string()
            } else {
                // `/api/v1/cabinet` reports 2026-11 active (2 mistakes) and 2026-10 emptied (0/0)!
                r#"{"role":"student","target":"CabHero","label":"CabHero","total_hands":10,"months":[{"month":"2026-11","count_10":2,"count_20":2,"version_10":"v2","version_20":"v2"},{"month":"2026-10","count_10":0,"count_20":0,"version_10":"v0","version_20":"v0"}]}"#.to_string()
            };
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        }
    });

    let Json(res) = sync_vychitka_cabinet(
        State(state.clone()),
        Json(SyncCabinetRequest {
            force: false,
            player: None,
            import_missing_hands: Some(false),
        }),
    )
    .await
    .unwrap();
    assert!(res.ok);

    let cab = state.bulochka_cabinet.lock().unwrap();
    assert!(cab.get_cabinet_mistake(&scope_key, "999_deleted").unwrap().is_none(), "deleted mistake must be pruned");
    assert!(cab.get_cabinet_mistake(&scope_key, "888_emptied_oct").unwrap().is_none(), "emptied month must be pruned");
    let m1 = cab.get_cabinet_mistake(&scope_key, "508001").unwrap().unwrap();
    assert!(!m1.reviewed && !m1.starred, "1->0 unreview/unstar must propagate into cabinet_mistakes");
    assert_eq!(cab.count_cabinet_mistakes(&scope_key).unwrap(), 2);
    drop(cab);

    let db_arc = state.active_db().unwrap().1;
    let db_r = db_arc.read().unwrap();
    let e1 = db_r.get_bulochka_hand_eval(1, Some(hero_pid)).unwrap().unwrap();
    assert!(!e1.reviewed && !e1.starred, "cabinet/vychitka row in .pddb must reflect 1->0 unstar/unreview");
    let e2 = db_r.get_bulochka_hand_eval(2, Some(hero_pid)).unwrap().unwrap();
    assert!(e2.reviewed && e2.starred, "local 'evaluate' row in .pddb must keep its reviewed/starred flags untouched");

    srv.abort();
}

#[tokio::test]
async fn v5080_vyb103_study_sets_unlimited_list_and_repeating_cursor_guard() {
    let (_g, dir) = temp_test_dir("vyb103");
    let state = new_state(&dir, None);

    // 1. Insert 510 study sets -> list_global_study_sets(0) returns all 510 (no 500 silent truncation)
    {
        let cab = state.bulochka_cabinet.lock().unwrap();
        for i in 0..510 {
            cab.upsert_global_study_set(
                &BulochkaStudySetRecord {
                    set_id: format!("set_{i:04}"),
                    name: format!("Set {i}"),
                    mode: "sample".into(),
                    subject_label: "Hero".into(),
                    hero_player_id: 1,
                    alias_id: None,
                    focus_street: "flop".into(),
                    stat_id: "CBET".into(),
                    remote_upload_id: String::new(),
                    status: "done".into(),
                    total_hands: 1,
                    done_hands: 1,
                    cached_hands: 0,
                    failed_hands: 0,
                    charged_hands: 1,
                    error_text: String::new(),
                    created_at: i as i64 + 1,
                    updated_at: i as i64 + 1,
                },
                "a.pddb",
            )
            .unwrap();
            cab.set_study_set_remote_updated_at(&format!("set_{i:04}"), (i as i64 + 1) * 1000)
                .unwrap();
        }
        assert_eq!(cab.list_global_study_sets(0).unwrap().len(), 510);
    }

    // 2. Repeating next_cursor in pull loop must halt cleanly AND NOT advance study_sets_since_ms
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");
    let srv = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let mut buf = [0u8; 4096];
            let n = sock.read(&mut buf).await.unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]);
            let first = req.lines().next().unwrap_or("");
            let body = if first.contains("/study-sets") {
                // First request gives cursor="stuck", second request repeats cursor="stuck" -> must stop!
                r#"{"study_sets":[],"deleted_ids":[],"has_more":true,"next_cursor":"stuck","max_updated_at_ms":999999999}"#.to_string()
            } else {
                r#"{"evals":[],"has_more":false}"#.to_string()
            };
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        }
    });

    let res = sync_cloud_evals_and_study_sets(&state, &base_url, "k_vyb", None, false, None)
        .await
        .unwrap();
    assert!(!res.ok, "stuck cursor must mark cloud sync incomplete");
    let scope = cabinet_scope_key(&base_url, "k_vyb", None);
    let cab = state.bulochka_cabinet.lock().unwrap();
    assert!(
        cab.get_cloud_sync_value(&scope, "study_sets_since_ms").unwrap().is_none(),
        "study_sets_since_ms must NOT advance past truncated/stuck cursor pages"
    );
    srv.abort();
}

#[tokio::test]
async fn player_list_during_import_keeps_committed_hands_on_cancel_and_retry() {
    use crate::handlers_players::{list_players, ListPlayersQuery};

    let (_g, dir) = temp_test_dir("player_list_import");
    let path = dir.join("import.pddb");
    drop(Database::open_or_create(&path).unwrap());
    let state = new_state(&dir, Some(&path));
    let db = state.active_db().unwrap().1;
    let hand = |id| {
        let text = mk_ps_mtt_hand_text(id, "Hero", id, "As Ah");
        canonicalize_and_verify(parse_hand_auto(&text).unwrap(), id, 1).unwrap()
    };
    let list = |player_id| {
        list_players(
            State(state.clone()),
            Query(ListPlayersQuery {
                player_id,
                q: None,
                room: None,
                limit: Some(1),
                offset: None,
                sort: Some("hands".into()),
            }),
        )
    };
    let upload = {
        let mut w = db.write().unwrap();
        let u = w.begin_streaming_upload("mtt.txt", Default::default()).unwrap();
        w.append_upload_chunk(u, vec![hand(1)], vec![]).unwrap();
        u
    };
    let first = list(None).await.unwrap().0.players.remove(0);
    assert_eq!(first.hands, 1);
    {
        let mut w = db.write().unwrap();
        w.append_upload_chunk(upload, vec![hand(2)], vec![]).unwrap();
        assert!(w.is_summary_dirty());
    }
    assert_eq!(list(None).await.err().unwrap().status, 409);
    assert_eq!(list(Some(first.player_id)).await.unwrap().0.players[0].hands, 2);
    {
        let mut w = db.try_write().unwrap();
        w.cancel_streaming_upload(upload, false).unwrap();
        assert_eq!(w.fast_live_hand_count(), 2);
    }
    assert_eq!(list(None).await.unwrap().0.players[0].hands, 2);
    drop(db);
    drop(state);
    let mut reopened = Database::open_or_create(&path).unwrap();
    let retry = reopened.ingest_hands("mtt.txt", vec![hand(1), hand(2), hand(3)], vec![]).unwrap();
    assert_eq!((retry.hands_deduped, retry.hands_inserted), (2, 1));
    assert_eq!(reopened.fast_live_hand_count(), 3);

    // Simulate interruption after writing the next segment but before publishing it.
    let u = reopened.begin_streaming_upload("next.txt", Default::default()).unwrap();
    reopened.append_upload_chunk(u, vec![hand(4)], vec![]).unwrap();
    reopened.append_upload_chunk(u, vec![hand(5)], vec![]).unwrap();
    let prep = reopened.prepare_upload_chunk(u, vec![hand(6)], vec![]).unwrap();
    drop(prep.build_segment().unwrap());
    drop(reopened);
    let mut recovered = Database::open_or_create(&path).unwrap();
    assert_eq!(recovered.fast_live_hand_count(), 5);
    let retry = recovered.ingest_hands("next.txt", vec![hand(4), hand(5), hand(6)], vec![]).unwrap();
    assert_eq!((retry.hands_deduped, retry.hands_inserted), (2, 1));
    assert_eq!(recovered.fast_live_hand_count(), 6);
}

#[tokio::test]
async fn v5080_uiv101_bookmark_rollback_stale_exclusion_and_reimport_rebind() {
    let (_g, dir) = temp_test_dir("uiv101");
    let db_dir = dir.join("star.pddb");
    let mut db = Database::open_or_create(&db_dir).unwrap();
    let h1 = parse_hand_auto(&mk_ps_mtt_hand_text(7001, "StarHero", 111, "As Ah")).unwrap();
    let h2 = parse_hand_auto(&mk_ps_mtt_hand_text(7002, "StarHero", 112, "Kd Ks")).unwrap();
    db.ingest_hands("u1.txt", vec![canonicalize_and_verify(h1, 1, 1).unwrap()], vec![])
        .unwrap();
    let r2 = db
        .ingest_hands("u2.txt", vec![canonicalize_and_verify(h2, 2, 2).unwrap()], vec![])
        .unwrap();
    let old_uid2 = r2.first_hand_uid.unwrap();
    assert_eq!(old_uid2, 2);
    drop(db);

    let state = new_state(&dir, Some(&db_dir));
    let Json(folder_res) = create_starred_folder(
        State(state.clone()),
        Json(CreateStarredFolderRequest {
            name: "River Spots".into(),
            color: None,
            expected_db_uuid: None,
        }),
    )
    .await
    .unwrap();
    let fid = folder_res.folder.folder_id;

    let Json(ups) = upsert_starred_hand(
        State(state.clone()),
        AxumPath(old_uid2),
        Json(UpsertStarredHandRequest {
            target_player_id: None,
            note: Some("River bluff check".into()),
            folder_id: Some(Some(fid)),
            expected_db_uuid: None,
        }),
    )
    .await
    .unwrap();
    assert_eq!(ups.bookmark.hand_uid, old_uid2);
    {
        let db_arc = state.active_db().unwrap().1;
        let db_r = db_arc.read().unwrap();
        let saved = db_r.get_hand_bookmark(old_uid2).unwrap().unwrap();
        assert_ne!(saved.dedup_key, 0);
    }

    // Rollback upload 2 -> bookmark must NOT inflate live totals/folder counts, while stale_count = 1
    {
        let db_arc = state.active_db().unwrap().1;
        let mut db_w = db_arc.write().unwrap();
        assert!(db_w.rollback_upload(r2.upload_id).unwrap());
    }
    let Json(ids_stale) = list_starred_hand_ids(State(state.clone())).await.unwrap();
    assert_eq!(ids_stale.count, 0);
    assert_eq!(ids_stale.total_all, 0);
    let Json(folders_stale) = list_starred_folders(State(state.clone())).await.unwrap();
    assert_eq!(folders_stale.total_all, 0);
    assert_eq!(folders_stale.folders[0].count, 0);
    let Json(list_stale) = list_starred_hands(
        State(state.clone()),
        Query(StarredHandsQuery {
            limit: Some(50),
            offset: Some(0),
            folder_id: None,
            unfiled: None,
        }),
    )
    .await
    .unwrap();
    assert_eq!(list_stale.total, 0);
    assert_eq!(list_stale.total_all, 0);
    assert_eq!(list_stale.stale_count, 1);
    assert!(list_stale.items.is_empty());

    // Re-import the exact same hand 7002 (gets new hand_uid = 3) -> bookmark MUST rebind automatically!
    let new_uid2 = {
        let db_arc = state.active_db().unwrap().1;
        let mut db_w = db_arc.write().unwrap();
        let h2_again = parse_hand_auto(&mk_ps_mtt_hand_text(7002, "StarHero", 112, "Kd Ks")).unwrap();
        let upload_id = db_w
            .begin_streaming_upload("u3_reimport.txt", Default::default())
            .unwrap();
        let prep = db_w
            .prepare_upload_chunk(
                upload_id,
                vec![canonicalize_and_verify(h2_again, 3, 3).unwrap()],
                vec![],
            )
            .unwrap();
        let built = prep.build_segment().unwrap();
        let rec = db_w.commit_prepared_chunk(built).unwrap();
        db_w.finish_streaming_upload(rec.upload_id).unwrap();
        rec.first_hand_uid.unwrap()
    };
    assert_eq!(new_uid2, 3);

    let Json(list_rebound) = list_starred_hands(
        State(state.clone()),
        Query(StarredHandsQuery {
            limit: Some(50),
            offset: Some(0),
            folder_id: Some(fid),
            unfiled: None,
        }),
    )
    .await
    .unwrap();
    assert_eq!(list_rebound.stale_count, 0);
    assert_eq!(list_rebound.total, 1);
    assert_eq!(list_rebound.total_all, 1);
    assert_eq!(list_rebound.items.len(), 1);
    assert_eq!(list_rebound.items[0].hand_uid, new_uid2);
    assert_eq!(list_rebound.items[0].note, "River bluff check");
    assert_eq!(list_rebound.items[0].folder_id, Some(fid));
    assert_eq!(list_rebound.folders[0].count, 1);
}

#[test]
fn v5080_sv2101_monotonic_progress_and_im2104_summary_only_no_false_warning() {
    let (_g, dir) = temp_test_dir("sv2_im2");
    let sum_dir = dir.join("summary_only");
    let mix_dir = dir.join("mixed_q");
    std::fs::create_dir_all(&sum_dir).unwrap();
    std::fs::create_dir_all(&mix_dir).unwrap();

    // 1. IM2-104: summary-only import must record summary AND emit NO false "no hands recognised" warning
    let gg_sum = "\
Tournament #326025542, Spin&Gold #326025542, $50 No Limit Hold'em
Buy-in: $46.50+$3.50
3 Players
Total Prize Pool: $150.00
Tournament started 2026/11/09 18:00:00
1st : Hero, $150.00
You finished in 1st place and won $150.00.
";
    std::fs::write(sum_dir.join("GG20261109 - Tournament #326025542.txt"), gg_sum).unwrap();

    let db_sum_dir = dir.join("sum.pddb");
    let mut db_sum = Database::open_or_create(&db_sum_dir).unwrap();
    let mgr = ImportJobManager::new();
    let job_sum = mgr.create_job(sum_dir.display().to_string(), true, 0);
    let collector = SummaryCollector::new(job_sum.as_ref());
    let uid_sum = db_sum.begin_streaming_upload("sum", Default::default()).unwrap();
    stream_process_paths_with_dedup_in_dir(
        std::slice::from_ref(&sum_dir),
        true,
        2,
        None,
        job_sum.cancel.clone(),
        job_sum.bytes_read.clone(),
        Some(job_sum.live_hands.clone()),
        Some(job_sum.fast_deduped.clone()),
        None,
        &collector,
        |p| job_sum.update_file_progress(p),
        |hands, q, _| {
            let prep = db_sum.prepare_upload_chunk(uid_sum, hands, q)?;
            let built = prep.build_segment()?;
            db_sum.commit_prepared_chunk(built)?;
            Ok(())
        },
    )
    .unwrap();
    let sums = collector.take_summaries();
    let (saved, _) = finalize_import_summaries(&mut db_sum, sums).unwrap();
    db_sum.finish_streaming_upload(uid_sum).unwrap();
    job_sum.set_summaries_imported(saved);
    job_sum.finish("done", 1024, None);
    let snap_sum = job_sum.snapshot();
    assert_eq!(snap_sum.summaries_imported, 1);
    assert!(
        snap_sum.warnings.is_empty(),
        "summary-only import must emit zero false warnings, got: {:?}",
        snap_sum.warnings
    );

    // 2. SV2-101: mixed valid + quarantined hands keep `hands_parsed` strictly monotonic before/after chunk flush
    let valid1 = mk_ps_mtt_hand_text(8001, "MonoHero", 201, "As Kd");
    let valid2 = mk_ps_mtt_hand_text(8002, "MonoHero", 201, "Qh Qc");
    let bad_wpn1 = "Game started at: not-a-date\nGame ID: 111 1/2 Hold'em (No Limit)\nSeat 1: A (100)\nSeat 2: B (100)\n";
    let bad_wpn2 = "Game started at: also-bad\nGame ID: 222 1/2 Hold'em (No Limit)\nSeat 1: A (100)\nSeat 2: B (100)\n";
    std::fs::write(
        mix_dir.join("mixed.txt"),
        format!("{valid1}\n{bad_wpn1}\n{valid2}\n{bad_wpn2}\n"),
    )
    .unwrap();

    let db_mix_dir = dir.join("mix.pddb");
    let mut db_mix = Database::open_or_create(&db_mix_dir).unwrap();
    let job_mix = mgr.create_job(mix_dir.display().to_string(), true, 0);
    let uid_mix = db_mix.begin_streaming_upload("mix", Default::default()).unwrap();
    let observed_snapshots: Arc<Mutex<Vec<u64>>> = Arc::new(Mutex::new(Vec::new()));
    let obs_snaps_cl = observed_snapshots.clone();
    let job_ref = job_mix.clone();
    stream_process_paths_with_dedup_in_dir(
        std::slice::from_ref(&mix_dir),
        true,
        1,
        None,
        job_mix.cancel.clone(),
        job_mix.bytes_read.clone(),
        Some(job_mix.live_hands.clone()),
        Some(job_mix.fast_deduped.clone()),
        None,
        job_mix.as_ref(),
        |p| {
            job_ref.update_file_progress(p);
            obs_snaps_cl.lock().unwrap().push(job_ref.snapshot().hands_parsed);
        },
        |hands, q, _| {
            obs_snaps_cl.lock().unwrap().push(job_ref.snapshot().hands_parsed);
            let prep = db_mix.prepare_upload_chunk(uid_mix, hands, q)?;
            let built = prep.build_segment()?;
            let r = db_mix.commit_prepared_chunk(built)?;
            job_ref.add_chunk_stats(&crate::importer::ChunkFlushStats {
                hands_parsed: r.hands_parsed,
                hands_inserted: r.hands_inserted,
                hands_deduped: r.hands_deduped,
                cards_merged: r.cards_merged,
                hands_quarantined: r.hands_quarantined,
                db_size_bytes: 1024,
            });
            obs_snaps_cl.lock().unwrap().push(job_ref.snapshot().hands_parsed);
            Ok(())
        },
    )
    .unwrap();
    db_mix.finish_streaming_upload(uid_mix).unwrap();
    job_mix.finish("done", 1024, None);
    let mut snaps = observed_snapshots.lock().unwrap().clone();
    snaps.push(job_mix.snapshot().hands_parsed);
    for w in snaps.windows(2) {
        assert!(
            w[1] >= w[0],
            "hands_parsed dropped backwards from {} to {} across snapshots: {snaps:?}",
            w[0],
            w[1]
        );
    }
    assert_eq!(*snaps.last().unwrap(), 2);
}

#[tokio::test]
async fn v5111_detached_bookmark_expected_db_uuid_rejects_stale_db_with_409() {
    let (_g, dir) = temp_test_dir("v5111_bookmark_db_uuid");
    let db_a_dir = dir.join("db_a.pddb");
    let db_b_dir = dir.join("db_b.pddb");

    let uuid_a = {
        let mut db_a = Database::open_or_create(&db_a_dir).unwrap();
        let h = parse_hand_auto(&mk_ps_mtt_hand_text(9101, "AlphaHero", 1, "As Ah")).unwrap();
        db_a.ingest_hands("a.txt", vec![canonicalize_and_verify(h, 1, 1).unwrap()], vec![])
            .unwrap();
        db_a.db_uuid().to_string()
    };
    let (uuid_b, uid_b) = {
        let mut db_b = Database::open_or_create(&db_b_dir).unwrap();
        let h = parse_hand_auto(&mk_ps_mtt_hand_text(9201, "BetaHero", 2, "Kc Kd")).unwrap();
        let r = db_b
            .ingest_hands("b.txt", vec![canonicalize_and_verify(h, 1, 1).unwrap()], vec![])
            .unwrap();
        let uid = r.first_hand_uid.unwrap();
        db_b.upsert_hand_bookmark(uid, None, Some("Keep DB B note"), None)
            .unwrap();
        (db_b.db_uuid().to_string(), uid)
    };
    assert_ne!(uuid_a, uuid_b);

    let state = new_state(&dir, Some(&db_b_dir));

    // Stale window still pointing at DB A attempts to delete DB B's bookmark for same hand_uid -> 409 Conflict!
    let del_err = delete_starred_hand(
        State(state.clone()),
        AxumPath(uid_b),
        Query(DeleteStarredHandQuery {
            expected_db_uuid: Some(uuid_a.clone()),
        }),
    )
    .await
    .err()
    .expect("stale expected_db_uuid on delete must fail");
    assert_eq!(del_err.status, axum::http::StatusCode::CONFLICT);

    // Stale window attempts to overwrite DB B's bookmark -> 409 Conflict!
    let put_err = upsert_starred_hand(
        State(state.clone()),
        AxumPath(uid_b),
        Json(UpsertStarredHandRequest {
            target_player_id: None,
            note: Some("Clobbered from A".into()),
            folder_id: None,
            expected_db_uuid: Some(uuid_a.clone()),
        }),
    )
    .await
    .err()
    .expect("stale expected_db_uuid on upsert must fail");
    assert_eq!(put_err.status, axum::http::StatusCode::CONFLICT);

    // Stale window attempts to create a folder in DB B -> 409 Conflict and 0 orphan folders!
    let folder_err = create_starred_folder(
        State(state.clone()),
        Json(CreateStarredFolderRequest {
            name: "Orphan From A".into(),
            color: None,
            expected_db_uuid: Some(uuid_a),
        }),
    )
    .await
    .err()
    .expect("stale expected_db_uuid on create_starred_folder must fail");
    assert_eq!(folder_err.status, axum::http::StatusCode::CONFLICT);

    // DB B's bookmark, note, and folder list must remain completely intact
    {
        let db_arc = state.active_db().unwrap().1;
        let db_r = db_arc.read().unwrap();
        let saved = db_r.get_hand_bookmark(uid_b).unwrap().unwrap();
        assert_eq!(saved.note, "Keep DB B note");
    }
    let Json(folders_after_reject) = list_starred_folders(State(state.clone())).await.unwrap();
    assert!(
        folders_after_reject.folders.is_empty(),
        "rejected create_starred_folder must leave zero folders in DB B"
    );

    // Matching expected_db_uuid succeeds cleanly
    let Json(ok_del) = delete_starred_hand(
        State(state),
        AxumPath(uid_b),
        Query(DeleteStarredHandQuery {
            expected_db_uuid: Some(uuid_b),
        }),
    )
    .await
    .unwrap();
    assert!(ok_del.removed);
}
