use pd_model::{
    canonicalize_and_verify, ActionKind, BoardSet, Currency, GameFormat, GameType, HandRec,
    HoleCards, RawEvent, RawParsedHand, RawSeat, Room, Street,
};
use pd_storage::{BulochkaCabinetStore, BulochkaGlobalEvalRecord, Database, IngestOptions};
use std::fs;
use std::path::PathBuf;

struct Tmp(PathBuf);
impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn sample_ipoker_hand(id: &str) -> pd_model::CanonicalHand {
    let raw = RawParsedHand {
        room: Room::IPoker,
        room_hand_id: id.into(),
        tournament_id: None,
        table_name: "T".into(),
        game_type: GameType::Nlh,
        format: GameFormat::Mtt,
        currency: Currency::Chips,
        table_max: 2,
        button_seat: 1,
        timestamp_utc: 1_700_000_000,
        sb_units: 500,
        bb_units: 1_000,
        ante_units: 0,
        straddle_units: 0,
        buyin_cents: 0,
        bounty_pool_cents: 0,
        buyin_currency: Currency::Chips,
        buyin_known: false,
        tournament_level: 1,
        rake_units: 0,
        splash_fee_units: 0,
        splash_dropped_units: 0,
        jackpot_units: 0,
        cashout_fee_units: 0,
        total_pot_reported: Some(1_500),
        is_rit: false,
        is_two_boards: false,
        is_bomb_pot: false,
        fixed_short_bb: false,
        seats: vec![
            RawSeat {
                seat_no: 1,
                player_name: "Hero".into(),
                starting_stack: 10_000,
                bounty: 0,
                is_hero: true,
                is_sitting_out: false,
                hole_cards: HoleCards::EMPTY,
                showed_hand: false,
                mucked_hand: false,
            },
            RawSeat {
                seat_no: 2,
                player_name: "V1".into(),
                starting_stack: 10_000,
                bounty: 0,
                is_hero: false,
                is_sitting_out: false,
                hole_cards: HoleCards::EMPTY,
                showed_hand: false,
                mucked_hand: false,
            },
        ],
        events: vec![
            RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, 500),
            RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, 1_000),
            RawEvent::simple(1, Street::Preflop, ActionKind::Fold, 0),
            RawEvent::simple(2, Street::Preflop, ActionKind::UncalledReturn, 500),
            RawEvent::simple(2, Street::Showdown, ActionKind::Collect, 1_000),
        ],
        boards: BoardSet::EMPTY,
        raw_text: "<game gamecode=\"1\"><general><startdate>2026-01-01</startdate></general></game>".into(),
    };
    canonicalize_and_verify(raw, 1, 1).unwrap()
}

#[test]
fn v5078_k08_compact_aborts_when_player_blocks_idx_zeroed() {
    let dir = std::env::temp_dir().join(format!("pd_v5078_k08_{}.pddb", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let _g = Tmp(dir.clone());
    let mut db = Database::open_or_create(&dir).unwrap();
    db.ingest_hands_with_options(
        "test.txt",
        vec![sample_ipoker_hand("1")],
        vec![],
        IngestOptions { store_raw_text: true },
    )
    .unwrap();
    let seg0_idx = db.segments()[0].dir().join("player_blocks.idx");
    drop(db);

    // Zero-fill player_blocks.idx inside segment 0
    let len = fs::metadata(&seg0_idx).unwrap().len() as usize;
    fs::write(&seg0_idx, vec![0u8; len]).unwrap();

    let mut db = Database::open_or_create(&dir).unwrap();
    let err = db.compact_segments().expect_err("compact_segments must abort rather than drop all player rows");
    assert!(err.to_string().contains("player-hand rows"), "unexpected err: {err}");
}

#[test]
fn v5078_k12b_ipoker_lacking_session_header_reported_not_reclassifiable() {
    let dir = std::env::temp_dir().join(format!("pd_v5078_k12b_{}.pddb", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let _g = Tmp(dir.clone());
    let mut db = Database::open_or_create(&dir).unwrap();
    db.ingest_hands("ipoker_xml.xml", vec![sample_ipoker_hand("2")], vec![])
        .unwrap();
    let rep = db
        .backfill_hand_headers_with_source(|_room, _src, _raw, _h: &HandRec| None)
        .unwrap();
    assert_eq!(rep.hands_not_reclassifiable, 1);
}

#[test]
fn v5078_k36_cabinet_lists_evaluate_rows_before_other_sources() {
    let dir = std::env::temp_dir().join(format!("pd_v5078_k36_{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let _g = Tmp(dir.clone());
    let store = BulochkaCabinetStore::open_or_create(&dir.join("cab.sqlite")).unwrap();
    let dk = 42_000_001u64;
    let mk_row = |key: &str, nick: &str, src: &str, updated: i64| BulochkaGlobalEvalRecord {
        eval_key: key.into(),
        dedup_key: dk,
        room_hand_id: "h1".into(),
        room: "pokerstars".into(),
        hero_nick: nick.into(),
        position: "BTN".into(),
        hole_cards: "AhKd".into(),
        board_cards: "".into(),
        timestamp_utc: 100,
        net_bb: 1.0,
        source: src.into(),
        worst_zone: "<10%".into(),
        primary_topic: "Open".into(),
        primary_street: "Preflop".into(),
        hero_dec_index: 0,
        min_hero_prob: 0.05,
        reviewed: false,
        starred: false,
        payload_json: "{}".into(),
        raw_text: String::new(),
        source_db_path: String::new(),
        source_hand_uid: 1,
        source_hero_pid: 1,
        updated_at: updated,
    };
    store
        .upsert_global_hand_eval(&mk_row("k_vych", "Hero", "vychitka", 500))
        .unwrap();
    store
        .upsert_global_hand_eval(&mk_row("k_eval", "Hero", "evaluate", 200))
        .unwrap();

    let rows = store.list_global_hand_evals_by_dedup(dk).unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].source, "evaluate", "evaluate row must rank first regardless of updated_at");
}
