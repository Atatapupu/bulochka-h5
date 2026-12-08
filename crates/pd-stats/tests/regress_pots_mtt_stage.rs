//! Regression tests: Blinds-level / x-Start stage filters in the pots report must reach the
//! MTT entries block, and the x-Start base must not depend on the subject mode.

use pd_model::{
    canonicalize_and_verify, ActionKind, BoardSet, Currency, GameFormat, GameType, HoleCards,
    RawEvent, RawParsedHand, RawSeat, Room, Street, Units,
};
use pd_stats::{compute_pot_report_with_index, PotReportSpec, QueryFilter, Subject};
use pd_storage::Database;
use std::time::{SystemTime, UNIX_EPOCH};

const UNIT: Units = 10_000;

fn temp_db(tag: &str) -> (Database, std::path::PathBuf) {
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
    let dir = std::env::temp_dir().join(format!("pd_regress_{tag}_{}_{nanos}", std::process::id()));
    (Database::open_or_create(&dir).unwrap(), dir)
}

fn seat(no: u8, name: &str, stack: Units, hero: bool) -> RawSeat {
    RawSeat {
        seat_no: no,
        player_name: name.into(),
        starting_stack: stack,
        bounty: 0,
        is_hero: hero,
        is_sitting_out: false,
        hole_cards: if hero { HoleCards::parse_tokens("As Kd") } else { HoleCards::EMPTY },
        showed_hand: false,
        mucked_hand: false,
    }
}

/// Three-handed MTT hand: seat 1 on the button folds, seat 2 posts SB and folds, seat 3 posts BB
/// and collects. Every seat acts, so none is dropped by the parsers.
fn mtt_hand(hid: &str, tid: &str, ts: i64, level: i16, bb_chips: i64, seats: [(&str, i64, bool); 3]) -> pd_model::CanonicalHand {
    let bb_u = bb_chips * UNIT;
    let seats: Vec<RawSeat> = seats
        .iter()
        .enumerate()
        .map(|(i, (n, s, h))| seat(i as u8 + 1, n, s * UNIT, *h))
        .collect();
    let raw = RawParsedHand {
        room: Room::PokerStars,
        room_hand_id: hid.to_string(),
        tournament_id: Some(tid.to_string()),
        table_name: format!("T-{tid}"),
        game_type: GameType::Nlh,
        format: GameFormat::Mtt,
        currency: Currency::Chips,
        table_max: 6,
        button_seat: 1,
        timestamp_utc: ts,
        sb_units: bb_u / 2,
        bb_units: bb_u,
        ante_units: 0,
        straddle_units: 0,
        buyin_cents: 2200,
        bounty_pool_cents: 0,
        buyin_currency: Currency::Usd,
        buyin_known: true,
        tournament_level: level,
        rake_units: 0,
        splash_fee_units: 0,
        splash_dropped_units: 0,
        jackpot_units: 0,
        cashout_fee_units: 0,
        total_pot_reported: Some(bb_u + bb_u / 2),
        is_rit: false,
        is_two_boards: false,
        is_bomb_pot: false,
        fixed_short_bb: false,
        seats,
        events: vec![
            RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, bb_u / 2),
            RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, bb_u),
            RawEvent::simple(1, Street::Preflop, ActionKind::Fold, 0),
            RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
            RawEvent::simple(3, Street::Preflop, ActionKind::UncalledReturn, bb_u / 2),
            RawEvent::simple(3, Street::Showdown, ActionKind::Collect, bb_u),
        ],
        boards: BoardSet::EMPTY,
        raw_text: format!("Poker Hand #{hid}"),
    };
    canonicalize_and_verify(raw, 1, 1).unwrap()
}

// RE2-101: the MTT block must cover only the hands that pass the Blinds-level filter.
#[test]
fn mtt_entries_follow_blinds_level_filter() {
    let (mut db, dir) = temp_db("lvl");
    let h = |hid: &str, tid: &str, ts: i64, lvl: i16| {
        mtt_hand(hid, tid, ts, lvl, 100, [("Hero", 5_000, true), ("Opp1", 5_000, false), ("Opp2", 5_000, false)])
    };
    let hands = vec![
        h("a1", "7001", 1_700_001_000, 1),
        h("a2", "7001", 1_700_001_600, 10),
        h("b1", "7002", 1_700_002_000, 1),
        h("b2", "7002", 1_700_002_600, 2),
    ];
    db.ingest_hands("lvl.txt", hands, vec![]).unwrap();
    let hero = db.resolve_player_id(Room::PokerStars, "Hero").unwrap().unwrap();
    let spec = PotReportSpec {
        filter: QueryFilter::new().with_tournament_level_range(Some(5), None),
        ..PotReportSpec::default()
    };
    let (rep, _) = compute_pot_report_with_index(&db, &Subject::player(hero), "Hero", &spec, None).unwrap();
    assert_eq!(rep.matched_hands, 1);
    let mtt = rep.mtt_entries.expect("MTT block expected");
    assert_eq!(mtt.all_entries.hands, 1, "entries block must count only level>=5 hands");
    assert_eq!(mtt.unique_tournaments, 1, "tournament 7002 has no level>=5 hand");
    let _ = std::fs::remove_dir_all(&dir);
}

// RE2-101: the MTT block must cover only the hands that pass the x-Start stage filter.
#[test]
fn mtt_entries_follow_stage_x_filter() {
    let (mut db, dir) = temp_db("stg");
    // Hero starts with 5000 (S0). Table average is 5000 (1.0x) in the first hand, 10000 (2.0x) later.
    let h = |hid: &str, tid: &str, ts: i64, stacks: [i64; 3]| {
        mtt_hand(hid, tid, ts, 1, 100, [("Hero", stacks[0], true), ("Opp1", stacks[1], false), ("Opp2", stacks[2], false)])
    };
    let hands = vec![
        h("a1", "7101", 1_700_001_000, [5_000, 5_000, 5_000]),
        h("a2", "7101", 1_700_001_600, [10_000, 10_000, 10_000]),
        h("b1", "7102", 1_700_002_000, [5_000, 5_000, 5_000]),
        h("b2", "7102", 1_700_002_600, [5_000, 5_000, 5_000]),
    ];
    db.ingest_hands("stg.txt", hands, vec![]).unwrap();
    let hero = db.resolve_player_id(Room::PokerStars, "Hero").unwrap().unwrap();
    let spec = PotReportSpec {
        min_stage_x: Some(1.5),
        max_stage_x: Some(3.0),
        ..PotReportSpec::default()
    };
    let (rep, _) = compute_pot_report_with_index(&db, &Subject::player(hero), "Hero", &spec, None).unwrap();
    assert_eq!(rep.matched_hands, 1);
    let mtt = rep.mtt_entries.expect("MTT block expected");
    assert_eq!(mtt.all_entries.hands, 1, "entries block must count only 1.5x..3x hands");
    assert_eq!(mtt.unique_tournaments, 1, "tournament 7102 never leaves 1.0x");
    let _ = std::fs::remove_dir_all(&dir);
}

// RE2-103: a late-registered hero is on seat 2 behind a short villain on seat 1; the same hand
// must get the same x-Start under the player and the All subject.
#[test]
fn all_subject_stage_base_uses_hero_seat_like_player_view() {
    let (mut db, dir) = temp_db("base");
    // Hero S0 = 10000; table average (3000 + 10000 + 5000) / 3 = 6000 -> 0.6x for the hero.
    let hands = vec![mtt_hand(
        "c1",
        "7201",
        1_700_001_000,
        1,
        100,
        [("Vil", 3_000, false), ("Hero", 10_000, true), ("Opp", 5_000, false)],
    )];
    db.ingest_hands("base.txt", hands, vec![]).unwrap();
    let hero = db.resolve_player_id(Room::PokerStars, "Hero").unwrap().unwrap();
    let spec = PotReportSpec {
        min_stage_x: Some(0.5),
        max_stage_x: Some(0.8),
        ..PotReportSpec::default()
    };
    let (p, _) = compute_pot_report_with_index(&db, &Subject::player(hero), "Hero", &spec, None).unwrap();
    assert_eq!(p.matched_hands, 1, "player view: 6000/10000 = 0.6x");
    let (a, _) = compute_pot_report_with_index(&db, &Subject::AllPlayers, "All", &spec, None).unwrap();
    assert_eq!(a.matched_hands, 3, "All view must use the hero seat S0 too: all 3 records at 0.6x");
    let _ = std::fs::remove_dir_all(&dir);
}
