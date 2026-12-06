use pd_antifraud::{
    evaluate_dynamic_cohort, parse_cohort_rule_expr, CohortMetric, CohortRule, LayerOp,
};
use pd_model::{
    canonicalize_and_verify, ActionKind, BoardSet, Currency, GameFormat, GameType, HoleCards,
    RawEvent, RawParsedHand, RawSeat, Room, Street, UNIT_SCALE,
};
use pd_stats::{build_plain_stat_from_spec, default_registry, PlainBuilderSpec, QueryFilter};
use pd_storage::Database;
use std::path::PathBuf;

struct TempDir(PathBuf);
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn make_raw_seat(seat_no: u8, name: &str) -> RawSeat {
    RawSeat {
        seat_no,
        player_name: name.to_string(),
        starting_stack: 100 * UNIT_SCALE,
        bounty: 0,
        hole_cards: HoleCards::EMPTY,
        is_hero: false,
        is_sitting_out: false,
        showed_hand: false,
        mucked_hand: false,
    }
}

fn make_hu_test_hand(hand_num: u64, alpha_opens_from_sb: bool) -> pd_model::CanonicalHand {
    let (sb_seat, bb_seat) = if alpha_opens_from_sb { (1u8, 2u8) } else { (2u8, 1u8) };
    let events = if alpha_opens_from_sb {
        vec![
            RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, UNIT_SCALE / 2),
            RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, UNIT_SCALE),
            RawEvent {
                is_raise_to: true,
                ..RawEvent::simple(1, Street::Preflop, ActionKind::Raise, 25_000)
            },
            RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
            RawEvent::simple(1, Street::Preflop, ActionKind::UncalledReturn, 15_000),
            RawEvent::simple(1, Street::Preflop, ActionKind::Collect, 2 * UNIT_SCALE),
        ]
    } else {
        vec![
            RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, UNIT_SCALE / 2),
            RawEvent::simple(1, Street::Preflop, ActionKind::PostBb, UNIT_SCALE),
            RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
            RawEvent::simple(1, Street::Preflop, ActionKind::UncalledReturn, UNIT_SCALE / 2),
            RawEvent::simple(1, Street::Preflop, ActionKind::Collect, UNIT_SCALE),
        ]
    };
    let raw = RawParsedHand {
        room: Room::PokerStars,
        room_hand_id: format!("ps_{hand_num}"),
        tournament_id: None,
        table_name: "T1".to_string(),
        game_type: GameType::Nlh,
        format: GameFormat::Cash,
        currency: Currency::Usd,
        table_max: 6,
        button_seat: sb_seat,
        timestamp_utc: 1_764_583_200 + (hand_num as i64) * 60,
        sb_units: UNIT_SCALE / 2,
        bb_units: UNIT_SCALE,
        ante_units: 0,
        straddle_units: 0,
        buyin_cents: 0,
        bounty_pool_cents: 0,
        tournament_level: 0,
        rake_units: 0,
        splash_fee_units: 0,
        splash_dropped_units: 0,
        jackpot_units: 0,
        cashout_fee_units: 0,
        total_pot_reported: Some(if alpha_opens_from_sb {
            2 * UNIT_SCALE
        } else {
            UNIT_SCALE
        }),
        is_rit: false,
        is_two_boards: false,
        is_bomb_pot: false,
        buyin_currency: pd_model::Currency::Chips,
        buyin_known: false,
        fixed_short_bb: false,
        seats: vec![make_raw_seat(1, "Alpha"), make_raw_seat(2, "Bravo")],
        events,
        boards: BoardSet::EMPTY,
        raw_text: format!("Synthetic Hand #{hand_num} (sb={sb_seat} bb={bb_seat})"),
    };
    canonicalize_and_verify(raw, hand_num, 1).unwrap()
}

#[test]
fn dynamic_cohort_single_pass_supports_filtered_queries_and_custom_registry_stats() {
    let dir = std::env::temp_dir().join(format!(
        "pd_af_regress_wave1_cohorts_{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let mut db = Database::open_or_create(&dir).unwrap();
    let _guard = TempDir(dir);

    let hands = vec![make_hu_test_hand(1, true), make_hu_test_hand(2, false)];
    db.ingest_hands("sample.txt", hands, vec![]).unwrap();

    // Custom stat in registry override
    let mut reg = default_registry();
    let spec: PlainBuilderSpec = serde_json::from_value(serde_json::json!({
        "id": "CUSTOM_SB_RAISE",
        "scope": "Preflop",
        "positions": ["SB"],
        "unopened": true,
        "action_kinds": ["raise"]
    }))
    .unwrap();
    reg.register_plain(build_plain_stat_from_spec(&spec).unwrap());

    let rule = CohortRule::All {
        rules: vec![
            CohortRule::Hands { op: LayerOp::Ge, value: 1 },
            CohortRule::Stat {
                stat_id: "CUSTOM_SB_RAISE".to_string(),
                metric: CohortMetric::Value,
                op: LayerOp::Ge,
                value: 90.0,
                min_opps: 1,
            },
        ],
    };
    let rep = evaluate_dynamic_cohort(&db, "c1", &rule, &QueryFilter::new(), Some(&reg)).unwrap();
    assert_eq!(rep.players_matched, 1);
    assert_eq!(rep.members[0].player_name, "Alpha");
    assert_eq!(rep.members[0].hands, 2);

    // Filtered query with hands-only rule must return 0 players for PLO4 on NLH-only DB.
    let rule_hands = parse_cohort_rule_expr("hands >= 1").unwrap();
    let rep_plo = evaluate_dynamic_cohort(
        &db,
        "c2",
        &rule_hands,
        &QueryFilter::new().with_game_type(GameType::Plo4),
        Some(&reg),
    )
    .unwrap();
    assert_eq!(rep_plo.players_matched, 0);
}
