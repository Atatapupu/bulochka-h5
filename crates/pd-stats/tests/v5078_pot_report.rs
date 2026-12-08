use pd_model::{
    canonicalize_and_verify, ActionKind, BoardSet, Currency, GameFormat, GameType, HoleCards,
    RawEvent, RawParsedHand, RawSeat, Room, Street, UNIT_SCALE,
};
use pd_stats::{
    compute_pot_report_with_index_cancellable, PotReportSpec, QueryFilter, StackBasis, StackFilter,
    Subject,
};
use pd_storage::Database;
use std::fs;
use std::path::PathBuf;

struct Tmp(PathBuf);
impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn tourney_hand(
    uid_hint: &str,
    tid: &str,
    ts: i64,
    level: i16,
    bb: i64,
    hero_stack: i64,
    vill_stack: i64,
) -> pd_model::CanonicalHand {
    let sb = bb / 2;
    let raw = RawParsedHand {
        room: Room::PokerStars,
        room_hand_id: uid_hint.into(),
        tournament_id: Some(tid.into()),
        table_name: "T1".into(),
        game_type: GameType::Nlh,
        format: GameFormat::Mtt,
        currency: Currency::Chips,
        table_max: 2,
        button_seat: 2,
        timestamp_utc: ts,
        sb_units: sb,
        bb_units: bb,
        ante_units: 0,
        straddle_units: 0,
        buyin_cents: 1000,
        bounty_pool_cents: 0,
        buyin_currency: Currency::Usd,
        buyin_known: true,
        tournament_level: level,
        rake_units: 0,
        splash_fee_units: 0,
        splash_dropped_units: 0,
        jackpot_units: 0,
        cashout_fee_units: 0,
        total_pot_reported: Some(sb + bb),
        is_rit: false,
        is_two_boards: false,
        is_bomb_pot: false,
        fixed_short_bb: false,
        seats: vec![
            RawSeat {
                seat_no: 1,
                player_name: "VillainA".into(),
                starting_stack: vill_stack,
                bounty: 0,
                is_hero: false,
                is_sitting_out: false,
                hole_cards: HoleCards::EMPTY,
                showed_hand: false,
                mucked_hand: false,
            },
            RawSeat {
                seat_no: 2,
                player_name: "HeroPlayer".into(),
                starting_stack: hero_stack,
                bounty: 0,
                is_hero: true,
                is_sitting_out: false,
                hole_cards: HoleCards::EMPTY,
                showed_hand: false,
                mucked_hand: false,
            },
        ],
        events: vec![
            RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, sb),
            RawEvent::simple(1, Street::Preflop, ActionKind::PostBb, bb),
            RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
            RawEvent::simple(1, Street::Preflop, ActionKind::UncalledReturn, bb - sb),
            RawEvent::simple(1, Street::Showdown, ActionKind::Collect, bb),
        ],
        boards: BoardSet::EMPTY,
        raw_text: String::new(),
    };
    canonicalize_and_verify(raw, 1, 1).unwrap()
}

#[test]
fn v5078_k23_mtt_entries_filters_level_stage_decision_stacks_and_hero_s0() {
    let dir = std::env::temp_dir().join(format!("pd_v5078_k23_{}.pddb", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let _g = Tmp(dir.clone());
    let mut db = Database::open_or_create(&dir).unwrap();

    // Tournament #901: Hero starts at S0 = 5_000 (seat 2, while seat 1 Villain starts 25_000!)
    // Hand 1 (lvl 1, bb 100): Hero=5_000 (50bb), Villain=25_000 -> avg = 15_000 -> 3.0x Hero S0 (0.6x if Villain seat 1!)
    // Hand 2 (lvl 12, bb 500): Hero=10_000 (20bb), Villain=10_000 -> avg = 10_000 -> 2.0x Hero S0
    let hands = vec![
        tourney_hand("m1", "901", 1_700_001_000, 1, 100 * UNIT_SCALE, 5_000 * UNIT_SCALE, 25_000 * UNIT_SCALE),
        tourney_hand("m2", "901", 1_700_002_000, 12, 500 * UNIT_SCALE, 10_000 * UNIT_SCALE, 10_000 * UNIT_SCALE),
    ];
    db.ingest_hands("mtt.txt", hands, vec![]).unwrap();
    let hero_pid = db.resolve_player_id(Room::PokerStars, "HeroPlayer").unwrap().unwrap();
    let subj = Subject::player(hero_pid);

    // 1. Level filter [10, 20] -> mtt_entries must count ONLY Hand 2 (1 hand, not 2!)
    let mut spec_lvl = PotReportSpec::default();
    spec_lvl.filter.min_tournament_level = Some(10);
    spec_lvl.filter.max_tournament_level = Some(20);
    let (rep_lvl, _) =
        compute_pot_report_with_index_cancellable(&db, &subj, "HeroPlayer", &spec_lvl, None, &|| false)
            .unwrap();
    assert_eq!(rep_lvl.mtt_entries.unwrap().all_entries.hands, 1);

    // 2. Stage x [2.5, 4.0] -> Hand 1 is 3.0x ONLY if S0 uses Hero seat (5_000) instead of lowest seat 1 (25_000)!
    let mut spec_stage = PotReportSpec::default();
    spec_stage.min_stage_x = Some(2.5);
    spec_stage.max_stage_x = Some(4.0);
    let (rep_stage, _) = compute_pot_report_with_index_cancellable(
        &db,
        &subj,
        "HeroPlayer",
        &spec_stage,
        None,
        &|| false,
    )
    .unwrap();
    assert_eq!(rep_stage.mtt_entries.unwrap().all_entries.hands, 1);

    // Also test AllPlayers subject matches Hero S0 = 5_000 (2 player-hands for Hand 1 vs 0 if Villain seat 1 25k picked)!
    let (rep_all_stage, _) = compute_pot_report_with_index_cancellable(
        &db,
        &Subject::AllPlayers,
        "All",
        &spec_stage,
        None,
        &|| false,
    )
    .unwrap();
    assert_eq!(rep_all_stage.summary.hands, 2);

    // 3. v5.0.77 decision_stack_filters applied in mtt_entries too: min 30bb -> Hand 1 (50bb) ONLY (not Hand 2 20bb!)
    let mut spec_dec = PotReportSpec::default();
    spec_dec.filter = QueryFilter {
        stack_filters: vec![StackFilter::between(
            StackBasis::EffStackAtDecision,
            Some(30.0),
            None,
        )],
        ..QueryFilter::default()
    };
    let (rep_dec, _) =
        compute_pot_report_with_index_cancellable(&db, &subj, "HeroPlayer", &spec_dec, None, &|| false)
            .unwrap();
    assert_eq!(rep_dec.summary.hands, 1);
    assert_eq!(rep_dec.mtt_entries.unwrap().all_entries.hands, 1);
}
