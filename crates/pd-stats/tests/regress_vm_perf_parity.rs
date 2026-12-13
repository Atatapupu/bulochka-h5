use pd_equity::classify::enrich_hand;
use pd_model::{
    canonicalize_and_verify, ActionKind, BoardSet, CanonicalHand, Card, Currency, GameFormat,
    GameType, HoleCards, Position, RawEvent, RawParsedHand, RawSeat, Room, Street, UNIT_SCALE,
};
use pd_stats::builtin_pack::{canonical_pack, portrait_cubes_pack};
use pd_stats::decisions_sidecar::{
    debug_classify_sidecar_mode, ensure_decisions_sidecars, ensure_decisions_sidecars_cancellable,
    DECISIONS_EV_FILENAME, DECISIONS_HOT_FILENAME, DECISIONS_LINES_FILENAME,
    DECISIONS_NUM_FILENAME,
};
use pd_stats::query::{AliasMember, AllInMode, QueryFilter, StackBasis, StackFilter, Subject};
use pd_stats::vm::{
    pos_bit, ActionMask, ArithExpr, CmpOp, ExpressionStatDef, LineAction, LineActor, LineAnchor,
    LinePattern, LineStep, MultiSubjectQuery, NumericField, PlainStatDef, Pred, StatEngine,
    StatRegistry, StatResult, StatScope,
};
use pd_storage::Database;
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "pd_ws2_vm_parity_{tag}_{}_{nanos}.pddb",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn seat(no: u8, name: &str, stack: i64, cards: &str) -> RawSeat {
    RawSeat {
        seat_no: no,
        player_name: name.into(),
        starting_stack: stack,
        bounty: 0,
        hole_cards: if cards.is_empty() {
            HoleCards::EMPTY
        } else {
            HoleCards::parse_tokens(cards)
        },
        is_hero: name.starts_with("Hero"),
        is_sitting_out: false,
        showed_hand: !cards.is_empty(),
        mucked_hand: false,
    }
}

fn ev(seat: u8, street: Street, action: ActionKind, amount: i64) -> RawEvent {
    RawEvent {
        actor_seat: seat,
        street,
        action,
        amount,
        is_raise_to: false,
        is_allin_marked: false,
        board_idx: 0,
        time_ms: 500,
        synthesized: false,
    }
}

fn raise_to(seat: u8, street: Street, amount: i64) -> RawEvent {
    RawEvent {
        actor_seat: seat,
        street,
        action: ActionKind::Raise,
        amount,
        is_raise_to: true,
        is_allin_marked: false,
        board_idx: 0,
        time_ms: 700,
        synthesized: false,
    }
}

fn allin_raise_to(seat: u8, street: Street, amount: i64) -> RawEvent {
    RawEvent {
        actor_seat: seat,
        street,
        action: ActionKind::Raise,
        amount,
        is_raise_to: true,
        is_allin_marked: true,
        board_idx: 0,
        time_ms: 900,
        synthesized: false,
    }
}

fn parse_cards(s: &str) -> Vec<Card> {
    s.split_whitespace()
        .map(|c| Card::parse(c).unwrap())
        .collect()
}

fn verify(raw: RawParsedHand) -> CanonicalHand {
    let mut ch = canonicalize_and_verify(raw, 1, 1).expect("test hand must verify");
    enrich_hand(&mut ch);
    ch
}

fn build_hand_srp_cbet(id: u64, ts: i64, room: Room, fmt: GameFormat, bb: i64) -> CanonicalHand {
    let sb = bb / 2;
    let st = bb * 100;
    let raw = RawParsedHand {
        room,
        room_hand_id: format!("SRP_{id}"),
        timestamp_utc: ts,
        game_type: GameType::Nlh,
        format: fmt,
        currency: Currency::Usd,
        table_name: "T1".into(),
        table_max: 6,
        button_seat: 1,
        sb_units: sb,
        bb_units: bb,
        ante_units: 0,
        straddle_units: 0,
        rake_units: bb / 5,
        splash_fee_units: 0,
        splash_dropped_units: 0,
        jackpot_units: 0,
        cashout_fee_units: 0,
        total_pot_reported: None,
        is_rit: false,
        is_two_boards: false,
        fixed_short_bb: false,
        buyin_cents: if fmt.is_tournament() { 1100 } else { 0 },
        buyin_currency: Currency::Usd,
        bounty_pool_cents: if fmt == GameFormat::Pko { 500 } else { 0 },
        tournament_level: if fmt.is_tournament() { 3 } else { 0 },
        tournament_id: if fmt.is_tournament() {
            Some(format!("TOUR_{}", id % 3))
        } else {
            None
        },
        seats: vec![
            seat(1, "HeroA", st, "Ah Kh"),
            seat(2, "VillainSB", st, ""),
            seat(3, "VillainBB", st, "Qd Jd"),
            seat(4, "RegUTG", st, ""),
            seat(5, "RegHJ", st, ""),
            seat(6, "RegCO", st, ""),
        ],
        events: vec![
            ev(2, Street::Preflop, ActionKind::PostSb, sb),
            ev(3, Street::Preflop, ActionKind::PostBb, bb),
            ev(4, Street::Preflop, ActionKind::Fold, 0),
            ev(5, Street::Preflop, ActionKind::Fold, 0),
            ev(6, Street::Preflop, ActionKind::Fold, 0),
            raise_to(1, Street::Preflop, bb * 3),
            ev(2, Street::Preflop, ActionKind::Fold, 0),
            ev(3, Street::Preflop, ActionKind::Call, bb * 2),
            ev(3, Street::Flop, ActionKind::Check, 0),
            ev(1, Street::Flop, ActionKind::Bet, bb * 3),
            ev(3, Street::Flop, ActionKind::Call, bb * 3),
            ev(3, Street::Turn, ActionKind::Check, 0),
            ev(1, Street::Turn, ActionKind::Bet, bb * 8),
            ev(3, Street::Turn, ActionKind::Call, bb * 8),
            ev(3, Street::River, ActionKind::Check, 0),
            ev(1, Street::River, ActionKind::Check, 0),
            ev(1, Street::Showdown, ActionKind::Collect, bb * 28 + sb - bb / 5),
        ],
        boards: {
            let mut bs = BoardSet::EMPTY;
            bs.set_board(0, &parse_cards("As 7h 2d Tc 4s"));
            bs
        },
        raw_text: String::new(),
        is_bomb_pot: false,
        buyin_known: fmt.is_tournament(),
    };
    verify(raw)
}

fn build_hand_3bet_h2n15bb_allin(id: u64, ts: i64, bb: i64) -> CanonicalHand {
    // Villain raises leaving <= 1.5bb behind -> H2n15Bb all-in differs from Strict all-in!
    let sb = bb / 2;
    let raw = RawParsedHand {
        room: Room::PokerStars,
        room_hand_id: format!("3BP15_{id}"),
        timestamp_utc: ts,
        game_type: GameType::Nlh,
        format: GameFormat::Mtt,
        currency: Currency::Chips,
        table_name: "T2".into(),
        table_max: 6,
        button_seat: 1,
        sb_units: sb,
        bb_units: bb,
        ante_units: 0,
        straddle_units: 0,
        rake_units: 0,
        splash_fee_units: 0,
        splash_dropped_units: 0,
        jackpot_units: 0,
        cashout_fee_units: 0,
        total_pot_reported: None,
        is_rit: false,
        is_two_boards: false,
        fixed_short_bb: false,
        buyin_cents: 2200,
        buyin_currency: Currency::Usd,
        bounty_pool_cents: 0,
        tournament_level: 8,
        tournament_id: Some("TOUR_15BB".into()),
        seats: vec![
            seat(1, "HeroB", bb * 20, "As Ks"),
            seat(2, "VillainSB", bb * 10, "Qh Qs"),
            seat(3, "VillainBB", bb * 25, ""),
            seat(4, "RegUTG", bb * 30, ""),
        ],
        events: vec![
            ev(2, Street::Preflop, ActionKind::PostSb, sb),
            ev(3, Street::Preflop, ActionKind::PostBb, bb),
            ev(4, Street::Preflop, ActionKind::Fold, 0),
            raise_to(1, Street::Preflop, bb * 2),
            // SB 3-bets to 9bb out of 10bb stack -> 1bb left (<=1.5bb H2n15Bb allin, NOT strict allin!)
            raise_to(2, Street::Preflop, bb * 9),
            ev(3, Street::Preflop, ActionKind::Fold, 0),
            allin_raise_to(1, Street::Preflop, bb * 20),
            ev(2, Street::Preflop, ActionKind::Call, bb),
            ev(1, Street::Preflop, ActionKind::UncalledReturn, bb * 10),
            ev(1, Street::Showdown, ActionKind::Collect, bb * 21),
        ],
        boards: {
            let mut bs = BoardSet::EMPTY;
            bs.set_board(0, &parse_cards("Ac 9d 4c 2h 7s"));
            bs
        },
        raw_text: String::new(),
        is_bomb_pot: false,
        buyin_known: true,
    };
    verify(raw)
}

fn build_hand_bb_walk(id: u64, ts: i64, bb: i64) -> CanonicalHand {
    let sb = bb / 2;
    let st = bb * 50;
    let raw = RawParsedHand {
        room: Room::GGPoker,
        room_hand_id: format!("WALK_{id}"),
        timestamp_utc: ts,
        game_type: GameType::Nlh,
        format: GameFormat::Cash,
        currency: Currency::Usd,
        table_name: "TW".into(),
        table_max: 6,
        button_seat: 1,
        sb_units: sb,
        bb_units: bb,
        ante_units: 0,
        straddle_units: 0,
        rake_units: 0,
        splash_fee_units: 0,
        splash_dropped_units: 0,
        jackpot_units: 0,
        cashout_fee_units: 0,
        total_pot_reported: None,
        is_rit: false,
        is_two_boards: false,
        fixed_short_bb: false,
        buyin_cents: 0,
        buyin_currency: Currency::Usd,
        bounty_pool_cents: 0,
        tournament_level: 0,
        tournament_id: None,
        seats: vec![
            seat(1, "RegCO", st, ""),
            seat(2, "VillainSB", st, ""),
            seat(3, "HeroA", st, "7c 2d"),
        ],
        events: vec![
            ev(2, Street::Preflop, ActionKind::PostSb, sb),
            ev(3, Street::Preflop, ActionKind::PostBb, bb),
            ev(1, Street::Preflop, ActionKind::Fold, 0),
            ev(2, Street::Preflop, ActionKind::Fold, 0),
            ev(3, Street::Preflop, ActionKind::UncalledReturn, bb - sb),
            ev(3, Street::Showdown, ActionKind::Collect, sb * 2),
        ],
        boards: BoardSet::EMPTY,
        raw_text: String::new(),
        is_bomb_pot: false,
        buyin_known: false,
    };
    verify(raw)
}

fn build_hand_multi_dec_xr(id: u64, ts: i64, bb: i64) -> CanonicalHand {
    // Hero checks flop, Villain bets, Hero check-raises, Villain 3-bets, Hero calls -> 2+ decisions on flop
    // Exercises `!every` vs `every_decision = true` deduplication!
    let sb = bb / 2;
    let st = bb * 120;
    let raw = RawParsedHand {
        room: Room::PokerStars,
        room_hand_id: format!("XR_{id}"),
        timestamp_utc: ts,
        game_type: GameType::Nlh,
        format: GameFormat::Cash,
        currency: Currency::Usd,
        table_name: "TXR".into(),
        table_max: 2,
        button_seat: 1,
        sb_units: sb,
        bb_units: bb,
        ante_units: 0,
        straddle_units: 0,
        rake_units: bb / 2,
        splash_fee_units: 0,
        splash_dropped_units: 0,
        jackpot_units: 0,
        cashout_fee_units: 0,
        total_pot_reported: None,
        is_rit: false,
        is_two_boards: false,
        fixed_short_bb: false,
        buyin_cents: 0,
        buyin_currency: Currency::Usd,
        bounty_pool_cents: 0,
        tournament_level: 0,
        tournament_id: None,
        seats: vec![
            seat(1, "VillainSB", st, "Kc Kd"),
            seat(2, "HeroA", st, "9s 9c"),
        ],
        events: vec![
            ev(1, Street::Preflop, ActionKind::PostSb, sb),
            ev(2, Street::Preflop, ActionKind::PostBb, bb),
            raise_to(1, Street::Preflop, bb * 3),
            ev(2, Street::Preflop, ActionKind::Call, bb * 2),
            ev(2, Street::Flop, ActionKind::Check, 0),
            ev(1, Street::Flop, ActionKind::Bet, bb * 2),
            raise_to(2, Street::Flop, bb * 8),
            raise_to(1, Street::Flop, bb * 20),
            ev(2, Street::Flop, ActionKind::Call, bb * 12),
            ev(2, Street::Turn, ActionKind::Check, 0),
            ev(1, Street::Turn, ActionKind::Check, 0),
            ev(2, Street::River, ActionKind::Bet, bb * 15),
            ev(1, Street::River, ActionKind::Fold, 0),
            ev(2, Street::River, ActionKind::UncalledReturn, bb * 15),
            ev(2, Street::Showdown, ActionKind::Collect, bb * 46 - bb / 2),
        ],
        boards: {
            let mut bs = BoardSet::EMPTY;
            bs.set_board(0, &parse_cards("9h 6h 2s Jd 3c"));
            bs
        },
        raw_text: String::new(),
        is_bomb_pot: false,
        buyin_known: false,
    };
    verify(raw)
}

fn build_hand_straddle_and_br(id: u64, ts: i64, bb: i64) -> CanonicalHand {
    let sb = bb / 2;
    let st = bb * 80;
    let raw = RawParsedHand {
        room: Room::GGPoker,
        room_hand_id: format!("STR_{id}"),
        timestamp_utc: ts,
        game_type: GameType::Nlh,
        format: GameFormat::BattleRoyale,
        currency: Currency::Chips,
        table_name: "TBR".into(),
        table_max: 6,
        button_seat: 1,
        sb_units: sb,
        bb_units: bb,
        ante_units: bb / 10,
        straddle_units: bb * 2,
        rake_units: 0,
        splash_fee_units: 0,
        splash_dropped_units: 0,
        jackpot_units: 0,
        cashout_fee_units: 0,
        total_pot_reported: None,
        is_rit: false,
        is_two_boards: false,
        fixed_short_bb: false,
        buyin_cents: 1000,
        buyin_currency: Currency::Usd,
        bounty_pool_cents: 500,
        tournament_level: 2,
        tournament_id: Some("BR_1".into()),
        seats: vec![
            seat(1, "HeroB", st, "Ah Qh"),
            seat(2, "VillainSB", st, ""),
            seat(3, "VillainBB", st, ""),
            seat(4, "RegUTG", st, "Th Tc"),
        ],
        events: vec![
            ev(1, Street::Preflop, ActionKind::PostAnte, bb / 10),
            ev(2, Street::Preflop, ActionKind::PostAnte, bb / 10),
            ev(3, Street::Preflop, ActionKind::PostAnte, bb / 10),
            ev(4, Street::Preflop, ActionKind::PostAnte, bb / 10),
            ev(2, Street::Preflop, ActionKind::PostSb, sb),
            ev(3, Street::Preflop, ActionKind::PostBb, bb),
            ev(4, Street::Preflop, ActionKind::PostStraddle, bb * 2),
            raise_to(1, Street::Preflop, bb * 5),
            ev(2, Street::Preflop, ActionKind::Fold, 0),
            ev(3, Street::Preflop, ActionKind::Fold, 0),
            ev(4, Street::Preflop, ActionKind::Call, bb * 3),
            ev(4, Street::Flop, ActionKind::Check, 0),
            ev(1, Street::Flop, ActionKind::Bet, bb * 4),
            ev(4, Street::Flop, ActionKind::Fold, 0),
            ev(1, Street::Flop, ActionKind::UncalledReturn, bb * 4),
            ev(1, Street::Showdown, ActionKind::Collect, bb * 11 + sb + (bb / 10) * 4),
        ],
        boards: {
            let mut bs = BoardSet::EMPTY;
            bs.set_board(0, &parse_cards("Kh 8h 3d"));
            bs
        },
        raw_text: String::new(),
        is_bomb_pot: false,
        buyin_known: true,
    };
    verify(raw)
}

fn build_extended_registry() -> StatRegistry {
    let mut reg = canonical_pack();
    // 1. OppGroup family sharing identical exact opp (Fold/Call/Raise/Bet/Check) + NumericBand (stack & SPR)
    let opp_btn_band = Pred::and(vec![
        Pred::HeroPosIn(pos_bit(Position::Btn)),
        Pred::Unopened,
        Pred::cmp_field(NumericField::EffStackAtDecisionBb, CmpOp::Ge, 15.0),
        Pred::cmp_field(NumericField::EffStackAtDecisionBb, CmpOp::Le, 110.0),
    ]);
    reg.register_plain(PlainStatDef::freq(
        "TEST_BTN_BAND_RAISE",
        StatScope::Preflop,
        opp_btn_band.clone(),
        Pred::ActionIs(ActionMask::RAISE),
        "BTN band raise",
    ));
    reg.register_plain(PlainStatDef::freq(
        "TEST_BTN_BAND_FOLD",
        StatScope::Preflop,
        opp_btn_band.clone(),
        Pred::ActionIs(ActionMask::FOLD),
        "BTN band fold",
    ));
    reg.register_plain(PlainStatDef::freq(
        "TEST_BTN_BAND_CALL",
        StatScope::Preflop,
        opp_btn_band,
        Pred::ActionIs(ActionMask::CALL),
        "BTN band call",
    ));

    // 2. FastMulCmp (`EffStackAtDecisionBb >= 2.0 * PotBeforeBb` and `> 5.0 * PotBeforeBb`)
    for (name, op, fac) in [
        ("TEST_MUL_GE2", CmpOp::Ge, 2.0),
        ("TEST_MUL_GT5", CmpOp::Gt, 5.0),
    ] {
        reg.register_plain(PlainStatDef::freq(
            name,
            StatScope::Flop,
            Pred::and(vec![
                Pred::IsPfa,
                Pred::ArithCmp {
                    lhs: ArithExpr::Field(NumericField::EffStackAtDecisionBb),
                    op,
                    rhs: ArithExpr::Mul(
                        Box::new(ArithExpr::Const(fac)),
                        Box::new(ArithExpr::Field(NumericField::PotBeforeBb)),
                    ),
                },
            ]),
            Pred::ActionIs(ActionMask::BET),
            "MulCmp test",
        ));
    }

    // 3. `every_decision = true` vs `false` on flop (multi-decision XR hand)
    reg.register_plain(
        PlainStatDef::freq(
            "TEST_FLOP_EVERY",
            StatScope::Flop,
            Pred::True,
            Pred::ActionIs(ActionMask(ActionMask::RAISE.0 | ActionMask::CALL.0)),
            "Every flop dec",
        )
        .with_every(true),
    );
    reg.register_plain(PlainStatDef::freq(
        "TEST_FLOP_ONCE",
        StatScope::Flop,
        Pred::True,
        Pred::ActionIs(ActionMask(ActionMask::RAISE.0 | ActionMask::CALL.0)),
        "Once per hand flop dec",
    ));

    // 4. Contradictory HeroPosIn (must ALWAYS evaluate to 0 opps!)
    reg.register_plain(PlainStatDef::freq(
        "TEST_CONTRA_POS",
        StatScope::Preflop,
        Pred::and(vec![
            Pred::HeroPosIn(pos_bit(Position::Btn)),
            Pred::HeroPosIn(pos_bit(Position::Sb)),
        ]),
        Pred::ActionIs(ActionMask::RAISE),
        "Contradictory position mask",
    ));

    // 5. H2nFlopBoardMask (tests lazy HandBoardMaskCache across multiple stats & seats!)
    reg.register_plain(PlainStatDef::freq(
        "TEST_FLOP_ACE_HI",
        StatScope::Flop,
        Pred::and(vec![Pred::IsPfa, Pred::H2nFlopBoardMask(1 << 18)]),
        Pred::ActionIs(ActionMask::BET),
        "Ace high flop cbet",
    ));
    reg.register_plain(PlainStatDef::freq(
        "TEST_FLOP_TWO_TONE",
        StatScope::Flop,
        Pred::and(vec![Pred::IsPfa, Pred::H2nFlopBoardMask(1 << 4)]),
        Pred::ActionIs(ActionMask::BET),
        "Two-tone flop cbet",
    ));

    // 6. Current-street LineMatch (`cached_curr_lines`)
    let curr_line = LinePattern::parse_dsl("O.x", Some(Street::Flop), LineAnchor::Exact).unwrap();
    reg.register_plain(PlainStatDef::freq(
        "TEST_FLOP_VS_CHECK",
        StatScope::Flop,
        Pred::and(vec![Pred::IsPfa, Pred::LineMatch(curr_line)]),
        Pred::ActionIs(ActionMask::BET),
        "Current street check line",
    ));

    // 7. Facing all-in stat (diverges between AllInMode::Strict and AllInMode::H2n15Bb!)
    reg.register_plain(PlainStatDef::freq(
        "TEST_FACING_AI_CALL",
        StatScope::Preflop,
        Pred::FacingAllIn,
        Pred::ActionIs(ActionMask(ActionMask::CALL.0 | ActionMask::RAISE.0)),
        "Facing all-in action",
    ));

    // 8. Expression reading street EV + SD cases (triggers automatic upgrade to StatAccumulator)
    reg.register_expression(
        ExpressionStatDef::parse("TEST_EXPR_FLOP_EV", "EVTotalNetBB(CBET_FLOP, flop)").unwrap(),
    );
    reg.register_expression(
        ExpressionStatDef::parse("TEST_EXPR_WSD_SUM", "WonAtSdCases(HANDS) + WentToSdCases(HANDS)")
            .unwrap(),
    );
    reg
}

fn assert_stat_results_exact(
    label: &str,
    a: &HashMap<String, StatResult>,
    b: &HashMap<String, StatResult>,
    check_extended: bool,
) {
    assert_eq!(a.len(), b.len(), "{label}: stat count mismatch");
    for (id, ra) in a {
        let rb = b
            .get(id)
            .unwrap_or_else(|| panic!("{label}: missing stat {id}"));
        assert_eq!(ra.actions, rb.actions, "{label}/{id}: actions mismatch");
        assert_eq!(ra.opps, rb.opps, "{label}/{id}: opps mismatch");
        match (ra.value, rb.value) {
            (None, None) => {}
            (Some(va), Some(vb)) => assert!(
                (va - vb).abs() <= 1e-9,
                "{label}/{id}: value mismatch {va} vs {vb}"
            ),
            (va, vb) => panic!("{label}/{id}: value option mismatch {va:?} vs {vb:?}"),
        }
        assert!(
            (ra.net_bb_total - rb.net_bb_total).abs() <= 1e-9,
            "{label}/{id}: net_bb_total mismatch {} vs {}",
            ra.net_bb_total,
            rb.net_bb_total
        );
        assert!(
            (ra.ev_net_bb_total - rb.ev_net_bb_total).abs() <= 1e-9,
            "{label}/{id}: ev_net_bb_total mismatch {} vs {}",
            ra.ev_net_bb_total,
            rb.ev_net_bb_total
        );
        assert!(
            (ra.ev_from_node_bb_total - rb.ev_from_node_bb_total).abs() <= 1e-9,
            "{label}/{id}: ev_from_node_bb_total mismatch {} vs {}",
            ra.ev_from_node_bb_total,
            rb.ev_from_node_bb_total
        );
        if check_extended {
            assert_eq!(
                ra.won_any_pot_cases, rb.won_any_pot_cases,
                "{label}/{id}: won_any_pot_cases"
            );
            assert_eq!(
                ra.went_to_sd_cases, rb.went_to_sd_cases,
                "{label}/{id}: went_to_sd_cases"
            );
            assert_eq!(
                ra.won_at_sd_cases, rb.won_at_sd_cases,
                "{label}/{id}: won_at_sd_cases"
            );
            assert_eq!(
                ra.lost_at_sd_cases, rb.lost_at_sd_cases,
                "{label}/{id}: lost_at_sd_cases"
            );
            for k in 0..4 {
                assert!(
                    (ra.ev_from_street_bb_total[k] - rb.ev_from_street_bb_total[k]).abs() <= 1e-9,
                    "{label}/{id}: ev_from_street[{k}] mismatch {} vs {}",
                    ra.ev_from_street_bb_total[k],
                    rb.ev_from_street_bb_total[k]
                );
            }
        }
    }
}

#[test]
fn vm2_and_decisions_sidecar_exact_parity_across_modes_and_subjects() {
    let tmp = TempDir::new("full_parity");
    let mut db = Database::open_or_create(&tmp.0).expect("open db");
    let bb = UNIT_SCALE;

    // Ingest across 4 separate segments so multi-segment outer-parallel paths execute
    for seg_i in 0..4u64 {
        let mut batch = Vec::new();
        let base_ts = 1_700_000_000 + (seg_i as i64) * 100_000;
        for k in 0..8u64 {
            let id = seg_i * 100 + k;
            let ts = base_ts + (k as i64) * 100;
            batch.push(build_hand_srp_cbet(
                id,
                ts,
                if k % 2 == 0 { Room::PokerStars } else { Room::GGPoker },
                if k % 3 == 0 { GameFormat::Pko } else { GameFormat::Cash },
                bb,
            ));
            batch.push(build_hand_3bet_h2n15bb_allin(id, ts + 10, bb));
            batch.push(build_hand_bb_walk(id, ts + 20, bb));
            batch.push(build_hand_multi_dec_xr(id, ts + 30, bb));
            batch.push(build_hand_straddle_and_br(id, ts + 40, bb));
        }
        db.ingest_hands(format!("seg_{seg_i}.txt"), batch, vec![])
            .expect("ingest batch");
    }

    let reg = build_extended_registry();
    let all_stat_ids_owned: Vec<String> = reg.all_ids().into_iter().map(String::from).collect();
    let all_stat_ids: Vec<&str> = all_stat_ids_owned.iter().map(String::as_str).collect();

    // Subset eligible for HotDecisionsPlusNumeric sidecar (no LineMatch/H2nBoardMask/Mean)
    let sidecar_stat_ids: Vec<&str> = vec![
        "HANDS",
        "HANDS_NO_WALK",
        "VPIP",
        "PFR",
        "WTSD",
        "WWSF",
        "WSD",
        "BB_PER_100",
        "EV_BB_PER_100",
        "TEST_BTN_BAND_RAISE",
        "TEST_BTN_BAND_FOLD",
        "TEST_BTN_BAND_CALL",
        "TEST_MUL_GE2",
        "TEST_MUL_GT5",
        "TEST_FLOP_EVERY",
        "TEST_FLOP_ONCE",
        "TEST_CONTRA_POS",
        "TEST_FACING_AI_CALL",
    ];
    let core5_ids: Vec<&str> = vec!["HANDS", "VPIP", "PFR", "BB_PER_100", "EV_BB_PER_100"];

    let hero_a = db.resolve_player_id(Room::PokerStars, "HeroA").unwrap().unwrap();
    let hero_b = db.resolve_player_id(Room::PokerStars, "HeroB").unwrap().unwrap();
    let vill_sb = db
        .resolve_player_id(Room::PokerStars, "VillainSB")
        .unwrap()
        .unwrap();

    let alias_subj = Subject::alias(
        "HeroAlias",
        vec![
            AliasMember {
                player_id: hero_a,
                min_timestamp_utc: Some(1_700_000_000),
                max_timestamp_utc: Some(1_700_250_000),
            },
            // Overlapping window for same player_id to verify exact dedup!
            AliasMember {
                player_id: hero_a,
                min_timestamp_utc: Some(1_700_100_000),
                max_timestamp_utc: Some(1_700_350_000),
            },
            AliasMember {
                player_id: hero_b,
                min_timestamp_utc: None,
                max_timestamp_utc: None,
            },
        ],
    );
    let cohort_subj = Subject::cohort(Some("Cohort".into()), vec![hero_a, vill_sb]);

    let subjects = vec![
        ("pool", Subject::AllPlayers),
        ("hero_a", Subject::SinglePlayer(hero_a)),
        ("alias", alias_subj.clone()),
        ("cohort", cohort_subj.clone()),
        ("room_ps", Subject::room(Room::PokerStars)),
    ];

    let filters = vec![
        ("strict", QueryFilter::new().with_allin_mode(AllInMode::Strict)),
        ("h2n15", QueryFilter::new().with_allin_mode(AllInMode::H2n15Bb)),
        (
            "stack_eff_15_90",
            QueryFilter::new().with_stack_filter(StackFilter::between(
                StackBasis::EffStackAtDecision,
                Some(15.0),
                Some(90.0),
            )),
        ),
    ];

    // 1. Capture COLD (no sidecar) baseline results
    let mut cold_all: HashMap<(String, String), HashMap<String, StatResult>> = HashMap::new();
    let mut cold_sidecar_only: HashMap<(String, String), HashMap<String, StatResult>> =
        HashMap::new();
    let mut cold_core5: HashMap<(String, String), HashMap<String, StatResult>> = HashMap::new();

    for (sname, subj) in &subjects {
        for (fname, qf) in &filters {
            let full = StatEngine::compute(&db, &reg, subj, qf, &all_stat_ids).unwrap();
            let popup = StatEngine::compute_popup_cancellable_with_cache(
                &db,
                &reg,
                subj,
                qf,
                &all_stat_ids,
                &|| false,
                None,
            )
            .unwrap();
            // `TEST_EXPR_FLOP_EV` and `TEST_EXPR_WSD_SUM` are in `all_stat_ids`, so popup auto-upgrades to full!
            assert_stat_results_exact(&format!("cold_popup/{sname}/{fname}"), &full, &popup, true);

            // Verify contradictory position stat is ALWAYS 0
            assert_eq!(full["TEST_CONTRA_POS"].opps, 0);
            // Verify `every_decision` counts more opps than `once` on multi-decision XR hands!
            if *sname == "pool" && *fname == "strict" {
                assert!(
                    full["TEST_FLOP_EVERY"].opps > full["TEST_FLOP_ONCE"].opps,
                    "every_decision must fire more than once-per-hand"
                );
            }

            let sc_res = StatEngine::compute(&db, &reg, subj, qf, &sidecar_stat_ids).unwrap();
            let c5_res = StatEngine::compute(&db, &reg, subj, qf, &core5_ids).unwrap();
            cold_all.insert(((*sname).into(), (*fname).into()), full);
            cold_sidecar_only.insert(((*sname).into(), (*fname).into()), sc_res);
            cold_core5.insert(((*sname).into(), (*fname).into()), c5_res);
        }
    }

    // Verify AllInMode::Strict vs H2n15Bb genuinely differs on our 15bb test hand!
    assert_ne!(
        cold_sidecar_only[&("pool".into(), "strict".into())]["TEST_FACING_AI_CALL"].opps,
        cold_sidecar_only[&("pool".into(), "h2n15".into())]["TEST_FACING_AI_CALL"].opps,
        "test corpus must differentiate Strict vs H2n15Bb"
    );

    // 2. Verify cold `compute_per_player` & `compute_per_player_compact_cancellable` vs individual `compute`
    let q_strict = QueryFilter::new();
    let cold_pp =
        StatEngine::compute_per_player(&db, &reg, &q_strict, &sidecar_stat_ids, 0, None).unwrap();
    let mut cold_pp_compact = StatEngine::compute_per_player_compact_cancellable(
        &db,
        &reg,
        &q_strict,
        &["HANDS", "VPIP", "PFR", "TEST_BTN_BAND_RAISE", "TEST_FLOP_EVERY"],
        0,
        None,
        &|| false,
    )
    .unwrap()
    .expect("plain freq/count stats must use compact path");

    let mut cells_buf = Vec::new();
    for (&pid, pmap) in &cold_pp {
        let single =
            StatEngine::compute(&db, &reg, &Subject::SinglePlayer(pid), &q_strict, &sidecar_stat_ids)
                .unwrap();
        assert_stat_results_exact(&format!("cold_pp_vs_single/{pid}"), &single, pmap, true);

        assert!(cold_pp_compact.take_player_cells(pid, &mut cells_buf));
        for (i, sid) in ["HANDS", "VPIP", "PFR", "TEST_BTN_BAND_RAISE", "TEST_FLOP_EVERY"]
            .iter()
            .enumerate()
        {
            assert_eq!(cells_buf[i].actions, single[*sid].actions, "compact/{pid}/{sid}");
            assert_eq!(cells_buf[i].opps, single[*sid].opps, "compact/{pid}/{sid}");
        }
    }

    // 3. Verify cold `compute_multi_subject_cancellable` vs separate `compute` calls
    let ms_queries: Vec<MultiSubjectQuery<'_>> = vec![
        MultiSubjectQuery {
            subject: &subjects[0].1,
            filter: &filters[0].1,
        },
        MultiSubjectQuery {
            subject: &subjects[1].1,
            filter: &filters[0].1,
        },
        MultiSubjectQuery {
            subject: &subjects[2].1,
            filter: &filters[1].1,
        },
        MultiSubjectQuery {
            subject: &subjects[3].1,
            filter: &filters[2].1,
        },
        MultiSubjectQuery {
            subject: &subjects[4].1,
            filter: &filters[0].1,
        },
    ];
    let cold_ms = StatEngine::compute_multi_subject_cancellable(
        &db,
        &reg,
        &ms_queries,
        &all_stat_ids,
        &|| false,
    )
    .unwrap();
    assert_stat_results_exact(
        "cold_ms/pool",
        &cold_all[&("pool".into(), "strict".into())],
        &cold_ms[0],
        true,
    );
    assert_stat_results_exact(
        "cold_ms/hero_a",
        &cold_all[&("hero_a".into(), "strict".into())],
        &cold_ms[1],
        true,
    );
    assert_stat_results_exact(
        "cold_ms/alias_h2n15",
        &cold_all[&("alias".into(), "h2n15".into())],
        &cold_ms[2],
        true,
    );
    assert_stat_results_exact(
        "cold_ms/cohort_stack",
        &cold_all[&("cohort".into(), "stack_eff_15_90".into())],
        &cold_ms[3],
        true,
    );
    assert_stat_results_exact(
        "cold_ms/room_ps",
        &cold_all[&("room_ps".into(), "strict".into())],
        &cold_ms[4],
        true,
    );

    // 4a. Default `ensure_decisions_sidecars` builds lean `decisions_hot.bin` + `decisions_ev.bin` (`num_bytes == 0`)!
    // Verify `HotDecisionsOnly` popup & compact per-player work with ZERO `decisions_num.bin` on disk!
    let lean_stats = ensure_decisions_sidecars(&db).expect("build lean hot+ev+lines sidecars");
    assert_eq!(lean_stats.segments_built, db.segments().len());
    assert!(lean_stats.hot_bytes > 0 && lean_stats.ev_bytes > 0 && lean_stats.lines_bytes > 0);
    assert_eq!(lean_stats.num_bytes, 0, "default build must stay lean without decisions_num.bin");
    assert!(lean_stats.total_decisions > 0);
    for seg in db.segments() {
        assert!(seg.dir().join(DECISIONS_EV_FILENAME).exists());
        assert!(seg.dir().join(DECISIONS_LINES_FILENAME).exists());
        assert!(!seg.dir().join(DECISIONS_NUM_FILENAME).exists());
    }
    let hot_ev_only_ids = [
        "HANDS",
        "VPIP",
        "PFR",
        "BB_PER_100",
        "EV_BB_PER_100",
        "TEST_FLOP_EVERY",
        "TEST_FACING_AI_CALL",
    ];
    for (sname, subj) in &subjects {
        for (fname, qf) in &filters[..2] {
            let cold_ref = StatEngine::compute(&db, &reg, subj, qf, &hot_ev_only_ids).unwrap();
            let lean_popup = StatEngine::compute_popup_cancellable_with_cache(
                &db,
                &reg,
                subj,
                qf,
                &hot_ev_only_ids,
                &|| false,
                None,
            )
            .unwrap();
            assert_stat_results_exact(
                &format!("lean_hot_ev_popup/{sname}/{fname}"),
                &cold_ref,
                &lean_popup,
                false,
            );
        }
    }

    // 4b. Now also build optional `decisions_num.bin` and assert 100% BIT-EXACT parity!
    let sc_stats = ensure_decisions_sidecars_cancellable(&db, true, &|| false)
        .expect("build sidecars with numeric");
    assert_eq!(sc_stats.segments_built, db.segments().len());
    assert!(sc_stats.hot_bytes > 0 && sc_stats.ev_bytes > 0 && sc_stats.num_bytes > 0);
    assert!(sc_stats.total_decisions > 0);

    for (sname, subj) in &subjects {
        for (fname, qf) in &filters {
            let idx_sc = StatEngine::compute(&db, &reg, subj, qf, &sidecar_stat_ids).unwrap();
            assert_stat_results_exact(
                &format!("sidecar_vs_cold/{sname}/{fname}"),
                &cold_sidecar_only[&((*sname).into(), (*fname).into())],
                &idx_sc,
                true,
            );
            let idx_c5 = StatEngine::compute(&db, &reg, subj, qf, &core5_ids).unwrap();
            assert_stat_results_exact(
                &format!("sidecar_core5/{sname}/{fname}"),
                &cold_core5[&((*sname).into(), (*fname).into())],
                &idx_c5,
                true,
            );
            let prepared = StatEngine::prepare_popup_batch(&reg, &sidecar_stat_ids).unwrap();
            let idx_popup = StatEngine::compute_prepared_popup_cancellable_with_cache(
                &db,
                &reg,
                subj,
                qf,
                &prepared,
                &|| false,
                None,
            )
            .unwrap();
            assert_stat_results_exact(
                &format!("sidecar_popup/{sname}/{fname}"),
                &cold_sidecar_only[&((*sname).into(), (*fname).into())],
                &idx_popup,
                false,
            );
        }
    }

    // 5. Verify sidecar-accelerated `compute_per_player` & `compute_multi_subject` match cold bit-for-bit
    let idx_pp =
        StatEngine::compute_per_player(&db, &reg, &q_strict, &sidecar_stat_ids, 0, None).unwrap();
    assert_eq!(cold_pp.len(), idx_pp.len());
    for (pid, cmap) in &cold_pp {
        assert_stat_results_exact(&format!("sidecar_pp/{pid}"), cmap, &idx_pp[pid], true);
    }

    let idx_ms = StatEngine::compute_multi_subject_cancellable(
        &db,
        &reg,
        &ms_queries,
        &sidecar_stat_ids,
        &|| false,
    )
    .unwrap();
    assert_stat_results_exact(
        "sidecar_ms/pool",
        &cold_sidecar_only[&("pool".into(), "strict".into())],
        &idx_ms[0],
        true,
    );
    assert_stat_results_exact(
        "sidecar_ms/alias_h2n15",
        &cold_sidecar_only[&("alias".into(), "h2n15".into())],
        &idx_ms[2],
        true,
    );
    assert_stat_results_exact(
        "sidecar_ms/cohort_stack",
        &cold_sidecar_only[&("cohort".into(), "stack_eff_15_90".into())],
        &idx_ms[3],
        true,
    );

    // 6. Verify read-only DB graceful no-op + corrupted sidecar header rejection & fallback
    {
        let seg0_dir = db.segments()[0].dir().to_path_buf();
        let bad_path = seg0_dir.join(DECISIONS_HOT_FILENAME);
        fs::write(&bad_path, b"CORRUPTED_HEADER_BYTES").unwrap();
        let after_corrupt =
            StatEngine::compute(&db, &reg, &Subject::AllPlayers, &q_strict, &sidecar_stat_ids)
                .unwrap();
        assert_stat_results_exact(
            "corrupted_sidecar_fallback",
            &cold_sidecar_only[&("pool".into(), "strict".into())],
            &after_corrupt,
            true,
        );
        // Remove num file from seg 1 too -> clean fallback
        let _ = fs::remove_file(db.segments()[1].dir().join(DECISIONS_NUM_FILENAME));
        let after_missing_num =
            StatEngine::compute(&db, &reg, &Subject::AllPlayers, &q_strict, &sidecar_stat_ids)
                .unwrap();
        assert_stat_results_exact(
            "missing_num_fallback",
            &cold_sidecar_only[&("pool".into(), "strict".into())],
            &after_missing_num,
            true,
        );
    }
    drop(db);

    let ro_db = Database::open_read_only(&tmp.0).expect("open read-only");
    let ro_stats = ensure_decisions_sidecars(&ro_db).expect("ro sidecar no-op");
    assert_eq!(ro_stats.segments_built, 0);
    assert!(ro_stats.segments_skipped_readonly >= 1);
    let ro_res =
        StatEngine::compute(&ro_db, &reg, &Subject::AllPlayers, &q_strict, &sidecar_stat_ids)
            .unwrap();
    assert_stat_results_exact(
        "readonly_mixed_sidecar",
        &cold_sidecar_only[&("pool".into(), "strict".into())],
        &ro_res,
        true,
    );
}

#[test]
fn vm2_sidecar_tombstone_and_only_with_hole_cards_parity() {
    let tmp = TempDir::new("tombstone_overlay");
    let mut db = Database::open_or_create(&tmp.0).expect("open db");
    let bb = UNIT_SCALE;

    let mut seg0 = Vec::new();
    let mut seg1 = Vec::new();
    for k in 0..6u64 {
        seg0.push(build_hand_srp_cbet(k, 1_700_000_000 + (k as i64) * 50, Room::PokerStars, GameFormat::Cash, bb));
        seg0.push(build_hand_3bet_h2n15bb_allin(k, 1_700_000_010 + (k as i64) * 50, bb));
        seg1.push(build_hand_srp_cbet(100 + k, 1_700_100_000 + (k as i64) * 50, Room::GGPoker, GameFormat::Cash, bb));
        seg1.push(build_hand_bb_walk(100 + k, 1_700_100_010 + (k as i64) * 50, bb));
    }
    let up0 = db.ingest_hands("u0.txt", seg0, vec![]).expect("ingest 0").upload_id;
    let _up1 = db.ingest_hands("u1.txt", seg1, vec![]).expect("ingest 1").upload_id;

    let reg = build_extended_registry();
    let ids = ["HANDS", "VPIP", "PFR", "WTSD", "WWSF", "WSD", "TEST_BTN_BAND_RAISE", "TEST_FACING_AI_CALL"];
    let q_all = QueryFilter::new();
    let mut q_hole = QueryFilter::new();
    q_hole.only_with_hole_cards = true;

    // Roll back upload 0 BEFORE building sidecars -> tombstone parity!
    db.rollback_upload(up0).expect("rollback");
    let cold_all = StatEngine::compute(&db, &reg, &Subject::AllPlayers, &q_all, &ids).unwrap();
    let cold_hole = StatEngine::compute(&db, &reg, &Subject::AllPlayers, &q_hole, &ids).unwrap();
    let cold_pp = StatEngine::compute_per_player(&db, &reg, &q_all, &ids, 0, None).unwrap();

    // Now build sidecars (including numeric) and verify identical results with tombstones + only_with_hole_cards!
    let sc_stats =
        ensure_decisions_sidecars_cancellable(&db, true, &|| false).expect("build sidecars");
    assert!(sc_stats.segments_built >= 1);
    let idx_all = StatEngine::compute(&db, &reg, &Subject::AllPlayers, &q_all, &ids).unwrap();
    let idx_hole = StatEngine::compute(&db, &reg, &Subject::AllPlayers, &q_hole, &ids).unwrap();
    let idx_pp = StatEngine::compute_per_player(&db, &reg, &q_all, &ids, 0, None).unwrap();

    assert_stat_results_exact("tombstone_all", &cold_all, &idx_all, true);
    assert_stat_results_exact("tombstone_hole", &cold_hole, &idx_hole, true);
    assert_eq!(cold_pp.len(), idx_pp.len());
    for (pid, cmap) in &cold_pp {
        assert_stat_results_exact(&format!("tombstone_pp/{pid}"), cmap, &idx_pp[pid], true);
    }
}

#[test]
fn ws2_bughunt_regressions_nonraising_raise_synthesized_fold_and_mixed_multi_subject() {
    let tmp = TempDir::new("ws2_bughunt_regs");
    let mut db = Database::open_or_create(&tmp.0).expect("open db");
    let bb = UNIT_SCALE;
    let sb = bb / 2;

    // Hand A: non-raising preflop `ActionKind::Raise` (short raise below current bet -> VPIP=1, pf_flags::PFR=0, VM PFR=1!)
    let mut non_raising_raise = verify(RawParsedHand {
        room: Room::PokerStars,
        room_hand_id: "NR_RAISE_1".into(),
        timestamp_utc: 1_700_500_000,
        game_type: GameType::Nlh,
        format: GameFormat::Cash,
        currency: Currency::Usd,
        table_name: "TNR".into(),
        table_max: 6,
        button_seat: 1,
        sb_units: sb,
        bb_units: bb,
        ante_units: 0,
        straddle_units: 0,
        rake_units: 0,
        splash_fee_units: 0,
        splash_dropped_units: 0,
        jackpot_units: 0,
        cashout_fee_units: 0,
        total_pot_reported: None,
        is_rit: false,
        is_two_boards: false,
        fixed_short_bb: false,
        buyin_cents: 0,
        buyin_currency: Currency::Usd,
        bounty_pool_cents: 0,
        tournament_level: 0,
        tournament_id: None,
        seats: vec![
            seat(1, "HeroNR", bb * 100, "As Ks"),
            seat(2, "ShortRaiser", bb * 2, "Qd Qh"),
            seat(3, "BigBlind", bb * 100, "7c 7d"),
        ],
        events: vec![
            ev(2, Street::Preflop, ActionKind::PostSb, sb),
            ev(3, Street::Preflop, ActionKind::PostBb, bb),
            raise_to(1, Street::Preflop, bb * 3),
            // ShortRaiser raises to 2bb (< 3bb current bet) -> non-raising ActionKind::Raise!
            RawEvent {
                actor_seat: 2,
                street: Street::Preflop,
                action: ActionKind::Raise,
                amount: bb * 2,
                is_raise_to: true,
                is_allin_marked: false,
                board_idx: 0,
                time_ms: 500,
                synthesized: false,
            },
            ev(3, Street::Preflop, ActionKind::Fold, 0),
            ev(1, Street::Preflop, ActionKind::UncalledReturn, bb),
            ev(1, Street::Showdown, ActionKind::Collect, bb * 5),
        ],
        boards: {
            let mut bs = BoardSet::EMPTY;
            bs.set_board(0, &parse_cards("Ah 9c 2d 5s 8h"));
            bs
        },
        raw_text: String::new(),
        is_bomb_pot: false,
        buyin_known: false,
    });
    // Ensure a hand with `SYNTHESIZED_FOLD` on 0-stack forced all-in BB post + board runout
    let synth_fold_hand = verify(RawParsedHand {
        room: Room::PokerStars,
        room_hand_id: "SYNTH_FOLD_1".into(),
        timestamp_utc: 1_700_500_100,
        game_type: GameType::Nlh,
        format: GameFormat::Mtt,
        currency: Currency::Chips,
        table_name: "TSF".into(),
        table_max: 6,
        button_seat: 1,
        sb_units: sb,
        bb_units: bb,
        ante_units: 0,
        straddle_units: 0,
        rake_units: 0,
        splash_fee_units: 0,
        splash_dropped_units: 0,
        jackpot_units: 0,
        cashout_fee_units: 0,
        total_pot_reported: None,
        is_rit: false,
        is_two_boards: false,
        fixed_short_bb: false,
        buyin_cents: 1100,
        buyin_currency: Currency::Usd,
        bounty_pool_cents: 0,
        tournament_level: 4,
        tournament_id: Some("SF_T1".into()),
        seats: vec![
            seat(1, "HeroNR", bb * 50, "Ac Kc"),
            seat(2, "ShortRaiser", bb * 50, "Jd Js"),
            seat(3, "AllInBB", bb, "8s 7s"),
        ],
        events: vec![
            ev(2, Street::Preflop, ActionKind::PostSb, sb),
            ev(3, Street::Preflop, ActionKind::PostBb, bb),
            raise_to(1, Street::Preflop, bb * 3),
            ev(2, Street::Preflop, ActionKind::Call, bb * 5 / 2),
            RawEvent {
                actor_seat: 3,
                street: Street::Preflop,
                action: ActionKind::Fold,
                amount: 0,
                is_raise_to: false,
                is_allin_marked: false,
                board_idx: 0,
                time_ms: 0,
                synthesized: true,
            },
            ev(2, Street::Flop, ActionKind::Check, 0),
            ev(1, Street::Flop, ActionKind::Bet, bb * 4),
            ev(2, Street::Flop, ActionKind::Fold, 0),
            ev(1, Street::Flop, ActionKind::UncalledReturn, bb * 4),
            ev(1, Street::Showdown, ActionKind::Collect, bb * 7),
        ],
        boards: {
            let mut bs = BoardSet::EMPTY;
            bs.set_board(0, &parse_cards("Ad 6c 2h Ts 4d"));
            bs
        },
        raw_text: String::new(),
        is_bomb_pot: false,
        buyin_known: true,
    });
    // Also a normal SRP hand + preflop all-in runout hand for mixed multi-subject test
    let h_srp = build_hand_srp_cbet(901, 1_700_500_200, Room::PokerStars, GameFormat::Cash, bb);
    let h_ai = build_hand_3bet_h2n15bb_allin(902, 1_700_500_300, bb);
    // Keep clippy/compiler happy if mut not needed
    let _ = &mut non_raising_raise;

    db.ingest_hands(
        "regs.txt",
        vec![non_raising_raise, synth_fold_hand, h_srp, h_ai],
        vec![],
    )
    .expect("ingest");

    let reg = canonical_pack();
    let short_pid = db
        .resolve_player_id(Room::PokerStars, "ShortRaiser")
        .unwrap()
        .unwrap();
    let q_plain = QueryFilter::new();
    let q_start_eff = QueryFilter::new().with_stack_filter(StackFilter::between(
        StackBasis::StartingEffStack,
        Some(1.0),
        Some(200.0),
    ));

    // 1. Non-raising preflop Raise: `CoreStatAcc` (popup) & `CompactFreqAcc` MUST match full `StatEngine::compute` on PFR!
    let pfr_ids = ["HANDS", "VPIP", "PFR"];
    let full_short =
        StatEngine::compute(&db, &reg, &Subject::SinglePlayer(short_pid), &q_plain, &pfr_ids)
            .unwrap();
    let popup_short = StatEngine::compute_popup_cancellable_with_cache(
        &db,
        &reg,
        &Subject::SinglePlayer(short_pid),
        &q_plain,
        &pfr_ids,
        &|| false,
        None,
    )
    .unwrap();
    assert_stat_results_exact("non_raising_raise_popup", &full_short, &popup_short, false);
    let mut compact_pp = StatEngine::compute_per_player_compact_cancellable(
        &db,
        &reg,
        &q_plain,
        &pfr_ids,
        0,
        None,
        &|| false,
    )
    .unwrap()
    .expect("compact");
    let mut cbuf = Vec::new();
    assert!(compact_pp.take_player_cells(short_pid, &mut cbuf));
    assert_eq!(cbuf[2].actions, full_short["PFR"].actions, "compact PFR must match VM");
    assert_eq!(cbuf[2].opps, full_short["PFR"].opps, "compact PFR opps must match VM");

    // 2. Mixed `compute_multi_subject_cancellable`: Query 0 (no stack filter) + Query 1 (`StartingEffStack`)
    // Test BOTH `HANDS`-only (`batch.needs_replay == false`) AND `HANDS + VPIP + PFR` (`max_street == 0`)!
    for stat_set in [&["HANDS"][..], &["HANDS", "VPIP", "PFR"][..]] {
        let ref0 = StatEngine::compute(&db, &reg, &Subject::AllPlayers, &q_plain, stat_set).unwrap();
        let ref1 =
            StatEngine::compute(&db, &reg, &Subject::AllPlayers, &q_start_eff, stat_set).unwrap();
        let ms = StatEngine::compute_multi_subject_cancellable(
            &db,
            &reg,
            &[
                MultiSubjectQuery {
                    subject: &Subject::AllPlayers,
                    filter: &q_plain,
                },
                MultiSubjectQuery {
                    subject: &Subject::AllPlayers,
                    filter: &q_start_eff,
                },
            ],
            stat_set,
            &|| false,
        )
        .unwrap();
        assert_stat_results_exact(&format!("mixed_ms_q0/{stat_set:?}"), &ref0, &ms[0], true);
        assert_stat_results_exact(&format!("mixed_ms_q1/{stat_set:?}"), &ref1, &ms[1], true);
    }

    // 3. `SYNTHESIZED_FOLD` + sidecar (`decisions_hot.bin + decisions_num.bin`) exact `ev_from_street[0..4]` parity!
    let sf_ids = ["HANDS", "VPIP", "PFR", "WTSD", "WWSF"];
    let cold_sf = StatEngine::compute(&db, &reg, &Subject::AllPlayers, &q_plain, &sf_ids).unwrap();
    ensure_decisions_sidecars_cancellable(&db, true, &|| false).expect("build sidecar");
    let idx_sf = StatEngine::compute(&db, &reg, &Subject::AllPlayers, &q_plain, &sf_ids).unwrap();
    assert_stat_results_exact("synthesized_fold_sidecar_parity", &cold_sf, &idx_sf, true);
}

#[test]
fn wave25_lean_ev_v2_and_lines_sidecar_exact_parity_and_mode_classification() {
    let mut reg = portrait_cubes_pack().registry;
    reg.merge_from(&canonical_pack());

    // Add expression stats exercising `EVTotalNetBB(..., Flop/Turn/River)` (min_max_street > 0)
    reg.register_expression(
        ExpressionStatDef::parse("W25_EV_FROM_FLOP", "EVTotalNetBB(HANDS, Flop)").unwrap(),
    );
    reg.register_expression(
        ExpressionStatDef::parse("W25_EV_FROM_TURN", "EVTotalNetBB(VPIP, Turn)").unwrap(),
    );
    reg.register_expression(
        ExpressionStatDef::parse("W25_EV_FROM_RIVER", "EVTotalNetBB(WTSD, River)").unwrap(),
    );

    // Add F01-style `SizeToPotBp` sizing bins (must run on Lean `reconstruct_from_lines`!)
    reg.register_plain(PlainStatDef::count(
        "W25_FLOP_SZ_SMALL",
        StatScope::Flop,
        Pred::and(vec![
            Pred::ActionIs(ActionMask::BET),
            Pred::cmp_field(NumericField::SizeToPotBp, CmpOp::Ge, 0.0),
            Pred::cmp_field(NumericField::SizeToPotBp, CmpOp::Lt, 4000.0),
        ]),
        "flop bet <40% pot",
    ));
    reg.register_plain(PlainStatDef::count(
        "W25_FLOP_SZ_BIG",
        StatScope::Flop,
        Pred::and(vec![
            Pred::ActionIs(ActionMask::BET),
            Pred::cmp_field(NumericField::SizeToPotBp, CmpOp::Ge, 4000.0),
        ]),
        "flop bet >=40% pot",
    ));
    reg.register_plain(PlainStatDef::count(
        "W25_CALL_SZ_BP",
        StatScope::Flop,
        Pred::and(vec![
            Pred::ActionIs(ActionMask::CALL),
            Pred::cmp_field(NumericField::SizeToPotBp, CmpOp::Ge, 2000.0),
        ]),
        "flop call size_to_pot_bp >= 2000",
    ));

    // Add H2N board texture masks + DecisionFullLine + Fold line step + Opener/Aggr/Opp pos (Lean!)
    reg.register_plain(PlainStatDef::freq(
        "W25_H2N_BOARD_CBET",
        StatScope::Flop,
        Pred::and(vec![
            Pred::IsPfa,
            Pred::H2nFlopBoardMask(0xFFFF_FFFF_FFFF_FFFF),
            Pred::cmp_field(NumericField::ToCallBb, CmpOp::Eq, 0.0),
        ]),
        Pred::ActionIs(ActionMask::BET),
        "H2N flop board mask cbet",
    ));
    reg.register_plain(PlainStatDef::freq(
        "W25_H2N_TURN_RIVER_BOARD",
        StatScope::River,
        Pred::and(vec![
            Pred::H2nTurnBoardMask(0xFFFF_FFFF_FFFF_FFFF),
            Pred::H2nRiverBoardMask(0xFFFF_FFFF_FFFF_FFFF),
        ]),
        Pred::ActionIs(ActionMask(
            ActionMask::BET.0 | ActionMask::CHECK.0 | ActionMask::CALL.0,
        )),
        "H2N turn+river board mask",
    ));
    reg.register_plain(PlainStatDef::freq(
        "W25_DECISION_FULL_LINE",
        StatScope::Flop,
        Pred::LineMatch(LinePattern {
            street: Some(Street::Flop),
            cross_street: false,
            anchor: LineAnchor::DecisionFullLine { hero_step_idx: 1 },
            steps: vec![
                LineStep::simple(LineActor::AnyOpp, LineAction::Check),
                LineStep::simple(LineActor::Hero, LineAction::Bet),
            ],
        }),
        Pred::ActionIs(ActionMask::BET),
        "DecisionFullLine flop X-B",
    ));
    reg.register_plain(PlainStatDef::freq(
        "W25_FOLD_LINE_STEP",
        StatScope::Preflop,
        Pred::LineMatch(LinePattern {
            street: Some(Street::Preflop),
            cross_street: false,
            anchor: LineAnchor::Contains,
            steps: vec![
                LineStep::simple(LineActor::AnyOpp, LineAction::Fold),
                LineStep::simple(LineActor::AnyOpp, LineAction::Raise),
            ],
        }),
        Pred::ActionIs(ActionMask(ActionMask::CALL.0 | ActionMask::RAISE.0)),
        "Preflop fold-then-raise line token",
    ));
    reg.register_plain(PlainStatDef::freq(
        "W25_POS_AND_HERO_NICK",
        StatScope::Flop,
        Pred::and(vec![
            Pred::OpenerPosIn(pos_bit(Position::Co) | pos_bit(Position::Btn) | pos_bit(Position::Hj)),
            Pred::or(vec![
                Pred::AggrPosIn(pos_bit(Position::Co) | pos_bit(Position::Btn)),
                Pred::OppPosIn(pos_bit(Position::Bb) | pos_bit(Position::Sb)),
            ]),
            Pred::IsHeroByNickname,
        ]),
        Pred::ActionIs(ActionMask(ActionMask::BET.0 | ActionMask::CALL.0)),
        "OpenerPos + Aggr/OppPos + IsHeroByNickname",
    ));

    // Add Full-numeric H2N3 stats (must run on `reconstruct_from_lines_plus_num`!)
    reg.register_plain(PlainStatDef::freq(
        "W25_FULL_H2N_NUM",
        StatScope::Flop,
        Pred::and(vec![
            Pred::cmp_field(NumericField::OpenToBb, CmpOp::Ge, 2.0),
            Pred::cmp_field(NumericField::FlopInitialPotBb, CmpOp::Ge, 4.0),
            Pred::cmp_field(NumericField::MinRaiseToBb, CmpOp::Ge, 1.0),
            Pred::or(vec![
                Pred::cmp_field(NumericField::FacingSizeToPotBp, CmpOp::Ge, 0.0),
                Pred::cmp_field(NumericField::SizePlPotPctBp, CmpOp::Ge, 0.0),
            ]),
            Pred::cmp_field(NumericField::RemainingAfterActionBb, CmpOp::Ge, 0.0),
        ]),
        Pred::ActionIs(ActionMask(
            ActionMask::BET.0 | ActionMask::CALL.0 | ActionMask::RAISE.0,
        )),
        "Full H2N3 numeric fields",
    ));
    reg.register_plain(PlainStatDef::freq(
        "W25_HOLE_CARD_ONLY",
        StatScope::Flop,
        Pred::H2nHandMask {
            street: Street::Flop,
            mask: 0xFFFF_FFFF_FFFF_FFFF,
        },
        Pred::ActionIs(ActionMask::BET),
        "Hole-card predicate -> FullReplay",
    ));

    // 1. Assert exact sidecar mode classification (proves ZERO silent fallback to FullReplay!)
    let q_empty = QueryFilter::default();
    let core5 = ["HANDS", "VPIP", "PFR", "BB_PER_100", "EV_BB_PER_100"];
    assert_eq!(
        debug_classify_sidecar_mode(&reg, &q_empty, &core5, 0, true),
        "hand_tags_only",
        "Wave 2.5: core5 with StatAccumulator (extended=true) must use Lean hand_tags_only!"
    );
    assert_eq!(
        debug_classify_sidecar_mode(&reg, &q_empty, &["HANDS"], 1, true),
        "hand_tags_only",
        "Wave 2.5: EvFromFlop(HANDS) with min_max_street=1 must use Lean hand_tags_only!"
    );

    let canon_reg = canonical_pack();
    let canon_ids_owned: Vec<String> = canon_reg.all_ids().into_iter().map(String::from).collect();
    let canon_ids: Vec<&str> = canon_ids_owned.iter().map(String::as_str).collect();
    assert_eq!(
        debug_classify_sidecar_mode(&reg, &q_empty, &canon_ids, 0, true),
        "reconstruct_from_lines",
        "Wave 2.5: ALL 145 canonical_pack() stats must run on Lean reconstruct_from_lines!"
    );

    let portrait_reg = portrait_cubes_pack().registry;
    let portrait_ids_owned: Vec<String> = portrait_reg
        .all_ids()
        .into_iter()
        .map(String::from)
        .collect();
    let portrait_ids: Vec<&str> = portrait_ids_owned.iter().map(String::as_str).collect();
    assert_eq!(
        debug_classify_sidecar_mode(&reg, &q_empty, &portrait_ids, 0, true),
        "reconstruct_from_lines",
        "Wave 2.5: ALL 94 portrait_cubes_pack() stats must run on Lean reconstruct_from_lines!"
    );

    let b18_ids = [
        "HANDS",
        "VPIP",
        "PFR",
        "THREEBET",
        "FOLD_TO_3BET",
        "CBET_FLOP",
        "FOLD_TO_CBET_FLOP",
        "CBET_TURN",
        "WTSD",
        "WWSF",
        "WSD",
        "BB_PER_100",
        "EV_BB_PER_100",
        "RFI_BTN",
        "RFI_CO",
        "RFI_SB",
        "AFQ",
        "CHECK_RAISE_FLOP",
        "DONK_FLOP",
        "SQUEEZE",
    ];
    assert_eq!(
        debug_classify_sidecar_mode(&reg, &q_empty, &b18_ids, 0, true),
        "reconstruct_from_lines",
        "Wave 2.5: B18 20 per-player stats must run on Lean reconstruct_from_lines!"
    );

    let lean_custom_ids = [
        "W25_EV_FROM_FLOP",
        "W25_EV_FROM_TURN",
        "W25_EV_FROM_RIVER",
        "W25_FLOP_SZ_SMALL",
        "W25_FLOP_SZ_BIG",
        "W25_CALL_SZ_BP",
        "W25_H2N_BOARD_CBET",
        "W25_H2N_TURN_RIVER_BOARD",
        "W25_DECISION_FULL_LINE",
        "W25_FOLD_LINE_STEP",
        "W25_POS_AND_HERO_NICK",
    ];
    assert_eq!(
        debug_classify_sidecar_mode(&reg, &q_empty, &lean_custom_ids, 3, true),
        "reconstruct_from_lines",
        "Wave 2.5: SizeToPotBp + H2nBoardMask + LineMatch + EvFromStreet must run on Lean reconstruct_from_lines!"
    );
    assert_eq!(
        debug_classify_sidecar_mode(&reg, &q_empty, &["W25_FULL_H2N_NUM"], 0, true),
        "reconstruct_from_lines_plus_num",
        "Wave 2.5: Full H2N3 numeric stats must use reconstruct_from_lines_plus_num!"
    );
    assert_eq!(
        debug_classify_sidecar_mode(&reg, &q_empty, &["W25_HOLE_CARD_ONLY"], 0, true),
        "full_replay",
        "Hole-card predicates must fall back to full_replay!"
    );

    // 2. Build rich 2-segment DB covering Cash, MTT, PKO, straddle, 3bet H2N15bb all-ins, BB walks, multi-dec XR
    let tmp = TempDir::new("wave25_lean_lines");
    let mut db = Database::open_or_create(&tmp.0).expect("open db");
    let bb = UNIT_SCALE;
    for seg_i in 0..2u64 {
        let mut batch = Vec::new();
        let base_ts = 1_710_000_000 + (seg_i as i64) * 100_000;
        for k in 0..10u64 {
            let id = seg_i * 100 + k;
            let ts = base_ts + (k as i64) * 100;
            let room = if k % 2 == 0 {
                Room::PokerStars
            } else {
                Room::GGPoker
            };
            let fmt = match k % 3 {
                0 => GameFormat::Cash,
                1 => GameFormat::Mtt,
                _ => GameFormat::Pko,
            };
            batch.push(build_hand_srp_cbet(id, ts, room, fmt, bb));
            batch.push(build_hand_3bet_h2n15bb_allin(id, ts + 10, bb));
            batch.push(build_hand_bb_walk(id, ts + 20, bb));
            batch.push(build_hand_multi_dec_xr(id, ts + 30, bb));
            batch.push(build_hand_straddle_and_br(id, ts + 40, bb));
        }
        db.ingest_hands(format!("w25_seg{seg_i}.txt"), batch, vec![])
            .unwrap();
    }

    let hero_ps = db
        .resolve_player_id(Room::PokerStars, "HeroA")
        .unwrap()
        .unwrap();
    let hero_gg = db
        .resolve_player_id(Room::GGPoker, "HeroA")
        .unwrap()
        .unwrap();
    let vil_ps = db
        .resolve_player_id(Room::PokerStars, "VillainSB")
        .unwrap()
        .unwrap();

    let cohort_subj = Subject::cohort(Some("W25Cohort".into()), vec![hero_ps, vil_ps]);
    let subjects: Vec<(&str, Subject)> = vec![
        ("pool", Subject::AllPlayers),
        ("hero", Subject::SinglePlayer(hero_ps)),
        (
            "alias",
            Subject::alias(
                "HeroAlias",
                vec![
                    AliasMember::unbounded(hero_ps),
                    AliasMember::unbounded(hero_gg),
                ],
            ),
        ),
        ("cohort", cohort_subj.clone()),
    ];
    let q_strict = QueryFilter::default();
    let q_h2n15 = QueryFilter::default().with_allin_mode(AllInMode::H2n15Bb);
    let q_start_eff = QueryFilter::default().with_stack_filter(StackFilter::between(
        StackBasis::StartingEffStack,
        Some(15.0),
        Some(100.0),
    ));
    let q_dec_eff = QueryFilter::default().with_stack_filter(StackFilter::between(
        StackBasis::EffStackAtDecision,
        Some(15.0),
        Some(90.0),
    ));

    let mut all_lean_ids: Vec<&str> = Vec::new();
    all_lean_ids.extend_from_slice(&canon_ids);
    all_lean_ids.extend_from_slice(&portrait_ids);
    all_lean_ids.extend_from_slice(&lean_custom_ids);

    // 3. Phase A: Cold ground-truth baselines (ZERO sidecars!)
    let mut cold_core5 = HashMap::new();
    let mut cold_lean_all = HashMap::new();
    let mut cold_full_num = HashMap::new();
    for (sname, subj) in &subjects {
        for (fname, qf) in [
            ("strict", &q_strict),
            ("h2n15", &q_h2n15),
            ("start_eff", &q_start_eff),
        ] {
            cold_core5.insert(
                ((*sname).to_string(), fname.to_string()),
                StatEngine::compute(&db, &reg, subj, qf, &core5).unwrap(),
            );
            cold_lean_all.insert(
                ((*sname).to_string(), fname.to_string()),
                StatEngine::compute(&db, &reg, subj, qf, &all_lean_ids).unwrap(),
            );
        }
        cold_full_num.insert(
            (*sname).to_string(),
            StatEngine::compute(&db, &reg, subj, &q_dec_eff, &["W25_FULL_H2N_NUM", "CBET_FLOP"])
                .unwrap(),
        );
    }
    let cold_b18_pp =
        StatEngine::compute_per_player(&db, &reg, &q_strict, &b18_ids, 0, None).unwrap();
    let cold_ms = StatEngine::compute_multi_subject_cancellable(
        &db,
        &reg,
        &[
            MultiSubjectQuery {
                subject: &Subject::AllPlayers,
                filter: &q_strict,
            },
            MultiSubjectQuery {
                subject: &Subject::SinglePlayer(hero_ps),
                filter: &q_h2n15,
            },
            MultiSubjectQuery {
                subject: &cohort_subj,
                filter: &q_start_eff,
            },
        ],
        &all_lean_ids,
        &|| false,
    )
    .unwrap();

    // 4. Phase B: Build LEAN sidecars ONLY (NO decisions_num.bin!) and prove 0-diff bit-exact parity!
    let lean = ensure_decisions_sidecars(&db).expect("build wave 2.5 lean sidecars");
    assert_eq!(lean.segments_built, 2);
    assert!(lean.hot_bytes > 0 && lean.ev_bytes > 0 && lean.lines_bytes > 0);
    assert_eq!(lean.num_bytes, 0);
    for seg in db.segments() {
        assert!(seg.dir().join(DECISIONS_HOT_FILENAME).exists());
        assert!(seg.dir().join(DECISIONS_EV_FILENAME).exists());
        assert!(seg.dir().join(DECISIONS_LINES_FILENAME).exists());
        assert!(!seg.dir().join(DECISIONS_NUM_FILENAME).exists());
    }

    for (sname, subj) in &subjects {
        for (fname, qf) in [
            ("strict", &q_strict),
            ("h2n15", &q_h2n15),
            ("start_eff", &q_start_eff),
        ] {
            let key = ((*sname).to_string(), fname.to_string());
            let got_c5 = StatEngine::compute(&db, &reg, subj, qf, &core5).unwrap();
            assert_stat_results_exact(
                &format!("w25_lean_core5/{sname}/{fname}"),
                &cold_core5[&key],
                &got_c5,
                true,
            );
            let got_all = StatEngine::compute(&db, &reg, subj, qf, &all_lean_ids).unwrap();
            assert_stat_results_exact(
                &format!("w25_lean_250stats/{sname}/{fname}"),
                &cold_lean_all[&key],
                &got_all,
                true,
            );
            let got_popup = StatEngine::compute_popup_cancellable_with_cache(
                &db,
                &reg,
                subj,
                qf,
                &all_lean_ids,
                &|| false,
                None,
            )
            .unwrap();
            assert_stat_results_exact(
                &format!("w25_lean_popup/{sname}/{fname}"),
                &cold_lean_all[&key],
                &got_popup,
                false,
            );
        }
    }
    // Verify per-player (extended & compact) and multi-subject on Lean sidecars!
    let lean_b18_pp =
        StatEngine::compute_per_player(&db, &reg, &q_strict, &b18_ids, 0, None).unwrap();
    assert_eq!(cold_b18_pp.len(), lean_b18_pp.len());
    for (pid, cmap) in &cold_b18_pp {
        assert_stat_results_exact(&format!("w25_lean_b18_pp/{pid}"), cmap, &lean_b18_pp[pid], true);
    }
    let compact_ids = ["HANDS", "VPIP", "PFR", "CBET_FLOP", "FOLD_TO_CBET_FLOP", "CHECK_RAISE_FLOP"];
    let mut compact_pp = StatEngine::compute_per_player_compact_cancellable(
        &db,
        &reg,
        &q_strict,
        &compact_ids,
        0,
        None,
        &|| false,
    )
    .unwrap()
    .expect("compact per-player");
    let mut cbuf = Vec::new();
    for (pid, cmap) in &cold_b18_pp {
        assert!(compact_pp.take_player_cells(*pid, &mut cbuf));
        for (i, sid) in compact_ids.iter().enumerate() {
            assert_eq!(cbuf[i].opps, cmap[*sid].opps, "compact opps mismatch {pid}/{sid}");
            assert_eq!(cbuf[i].actions, cmap[*sid].actions, "compact actions mismatch {pid}/{sid}");
        }
    }
    let lean_ms = StatEngine::compute_multi_subject_cancellable(
        &db,
        &reg,
        &[
            MultiSubjectQuery {
                subject: &Subject::AllPlayers,
                filter: &q_strict,
            },
            MultiSubjectQuery {
                subject: &Subject::SinglePlayer(hero_ps),
                filter: &q_h2n15,
            },
            MultiSubjectQuery {
                subject: &cohort_subj,
                filter: &q_start_eff,
            },
        ],
        &all_lean_ids,
        &|| false,
    )
    .unwrap();
    for qi in 0..3 {
        assert_stat_results_exact(&format!("w25_lean_ms/q{qi}"), &cold_ms[qi], &lean_ms[qi], true);
    }

    // 5. Phase C: Build FULL sidecar (+ decisions_num.bin v2) and assert 0-diff parity on H2N3 full numeric stats!
    let full = ensure_decisions_sidecars_cancellable(&db, true, &|| false)
        .expect("build wave 2.5 full sidecar");
    assert!(full.num_bytes > 0);
    for (sname, subj) in &subjects {
        let got_num = StatEngine::compute(
            &db,
            &reg,
            subj,
            &q_dec_eff,
            &["W25_FULL_H2N_NUM", "CBET_FLOP"],
        )
        .unwrap();
        assert_stat_results_exact(
            &format!("w25_full_h2n_num/{sname}"),
            &cold_full_num[*sname],
            &got_num,
            true,
        );
    }

    // 6. Phase D: Corrupt `decisions_lines.bin` on seg0 and `decisions_ev.bin` on seg1 -> clean exact fallback!
    fs::write(
        db.segments()[0].dir().join(DECISIONS_LINES_FILENAME),
        b"TRUNCATED_BAD_LINES",
    )
    .unwrap();
    fs::write(
        db.segments()[1].dir().join(DECISIONS_EV_FILENAME),
        b"TRUNCATED_BAD_EV",
    )
    .unwrap();
    drop(db);
    let reopened = Database::open_read_only(&tmp.0).expect("reopen after corruption");
    let after_corrupt =
        StatEngine::compute(&reopened, &reg, &Subject::AllPlayers, &q_strict, &all_lean_ids)
            .unwrap();
    assert_stat_results_exact(
        "w25_corrupt_lines_ev_fallback",
        &cold_lean_all[&("pool".into(), "strict".into())],
        &after_corrupt,
        true,
    );
}

#[test]
fn wave4_zero_event_segment_synth_fold_non_allin_and_lean_upgrade_parity() {
    let mut reg = portrait_cubes_pack().registry;
    reg.merge_from(&canonical_pack());

    let tmp = TempDir::new("w4_regressions");
    let mut db = Database::open_or_create(&tmp.0).expect("open db");
    let bb = UNIT_SCALE;
    let sb = bb / 2;

    // Helper: 0-event hand (no events in events.zst -> tests 0-event-block & trailing-0-event-hand v2 segments!).
    let make_empty_event_hand = |id: u64, ts: i64| -> CanonicalHand {
        let mut h = build_hand_srp_cbet(id, ts, Room::PokerStars, GameFormat::Cash, bb);
        h.events.clear();
        h
    };

    // Segment 0: ONLY 0-event hands (0 event blocks in events.zst — #96 #2 regression!).
    db.ingest_hands(
        "w4_seg0_zero_events.txt",
        vec![
            make_empty_event_hand(1, 1_700_600_000),
            make_empty_event_hand(2, 1_700_600_100),
        ],
        vec![],
    )
    .expect("ingest zero-event seg0");

    // Hand with SYNTHESIZED_FOLD on a NON-all-in stack (#96 #4 regression!):
    // Seat 1 (HeroSF) raises preflop with 100bb, calls flop bet, gets a synthesized Fold on flop
    // while still having chips behind (not all-in!), and Seats 2 & 3 continue to turn/river!
    let synth_fold_non_allin = verify(RawParsedHand {
        room: Room::PokerStars,
        room_hand_id: "W4_SF_NON_ALLIN".into(),
        timestamp_utc: 1_700_600_200,
        game_type: GameType::Nlh,
        format: GameFormat::Cash,
        currency: Currency::Usd,
        table_name: "TW4".into(),
        table_max: 6,
        button_seat: 1,
        sb_units: sb,
        bb_units: bb,
        ante_units: 0,
        straddle_units: 0,
        rake_units: 0,
        splash_fee_units: 0,
        splash_dropped_units: 0,
        jackpot_units: 0,
        cashout_fee_units: 0,
        total_pot_reported: None,
        is_rit: false,
        is_two_boards: false,
        fixed_short_bb: false,
        buyin_cents: 0,
        buyin_currency: Currency::Usd,
        bounty_pool_cents: 0,
        tournament_level: 0,
        tournament_id: None,
        seats: vec![
            seat(1, "HeroA", bb * 100, "Ac Kc"),
            seat(2, "VillainSB", bb * 100, "Qd Qc"),
            seat(3, "VillainBB", bb * 100, "Jd Td"),
        ],
        events: vec![
            ev(2, Street::Preflop, ActionKind::PostSb, sb),
            ev(3, Street::Preflop, ActionKind::PostBb, bb),
            raise_to(1, Street::Preflop, bb * 3),
            ev(2, Street::Preflop, ActionKind::Call, bb * 5 / 2),
            ev(3, Street::Preflop, ActionKind::Call, bb * 2),
            ev(2, Street::Flop, ActionKind::Bet, bb * 5),
            ev(3, Street::Flop, ActionKind::Call, bb * 5),
            RawEvent {
                actor_seat: 1,
                street: Street::Flop,
                action: ActionKind::Fold,
                amount: 0,
                is_raise_to: false,
                is_allin_marked: false,
                board_idx: 0,
                time_ms: 0,
                synthesized: true,
            },
            ev(2, Street::Turn, ActionKind::Bet, bb * 10),
            ev(3, Street::Turn, ActionKind::Call, bb * 10),
            ev(2, Street::River, ActionKind::Check, 0),
            ev(3, Street::River, ActionKind::Check, 0),
            ev(2, Street::Showdown, ActionKind::Collect, bb * 39),
        ],
        boards: {
            let mut bs = BoardSet::EMPTY;
            bs.set_board(0, &parse_cards("Qh 7s 2d 5c 9s"));
            bs
        },
        raw_text: String::new(),
        is_bomb_pot: false,
        buyin_known: false,
    });

    // Segment 1: Mixed normal hands + SYNTHESIZED_FOLD non-all-in + trailing 0-event hand!
    db.ingest_hands(
        "w4_seg1_mixed_and_trailing_zero.txt",
        vec![
            build_hand_srp_cbet(10, 1_700_600_150, Room::PokerStars, GameFormat::Cash, bb),
            synth_fold_non_allin,
            build_hand_multi_dec_xr(11, 1_700_600_250, bb),
            build_hand_3bet_h2n15bb_allin(12, 1_700_600_300, bb),
            make_empty_event_hand(13, 1_700_600_350),
        ],
        vec![],
    )
    .expect("ingest mixed seg1");

    let hero_a = db.resolve_player_id(Room::PokerStars, "HeroA").unwrap().unwrap();
    let canon_ids_owned: Vec<String> = canonical_pack().all_ids().into_iter().map(String::from).collect();
    let canon_ids: Vec<&str> = canon_ids_owned.iter().map(String::as_str).collect();
    let q_strict = QueryFilter::new().with_allin_mode(AllInMode::Strict);
    let q_h2n15 = QueryFilter::new().with_allin_mode(AllInMode::H2n15Bb);
    let q_dec_eff = QueryFilter::new().with_stack_filter(StackFilter::between(
        StackBasis::EffStackAtDecision,
        Some(10.0),
        Some(120.0),
    ));

    // Cold baselines before any sidecar exists
    let cold_pool = StatEngine::compute(&db, &reg, &Subject::AllPlayers, &q_strict, &canon_ids).unwrap();
    let cold_pool_h2n = StatEngine::compute(&db, &reg, &Subject::AllPlayers, &q_h2n15, &canon_ids).unwrap();
    let cold_hero = StatEngine::compute(&db, &reg, &Subject::SinglePlayer(hero_a), &q_strict, &canon_ids).unwrap();
    let cold_hero_eff = StatEngine::compute(&db, &reg, &Subject::SinglePlayer(hero_a), &q_dec_eff, &canon_ids).unwrap();
    let cold_pp = StatEngine::compute_per_player(&db, &reg, &q_strict, &canon_ids, 0, None).unwrap();

    // 1. Build Lean sidecars — MUST succeed on BOTH 0-event-block seg0 AND trailing-0-event seg1!
    let lean = ensure_decisions_sidecars(&db).expect("build wave4 lean sidecar");
    assert_eq!(lean.segments_built, 2, "both seg0 (0-event) and seg1 (mixed+trailing 0-event) must build");
    for seg in db.segments() {
        assert!(seg.dir().join(DECISIONS_HOT_FILENAME).exists());
        assert!(seg.dir().join(DECISIONS_EV_FILENAME).exists());
        assert!(seg.dir().join(DECISIONS_LINES_FILENAME).exists());
        assert!(!seg.dir().join(DECISIONS_NUM_FILENAME).exists());
    }

    // 2. Run Lean queries (populates SegmentReader cached sidecar mmaps AND tests zero-copy lazy reconstructor!)
    let lean_pool = StatEngine::compute(&db, &reg, &Subject::AllPlayers, &q_strict, &canon_ids).unwrap();
    let lean_pool_h2n = StatEngine::compute(&db, &reg, &Subject::AllPlayers, &q_h2n15, &canon_ids).unwrap();
    let lean_hero = StatEngine::compute(&db, &reg, &Subject::SinglePlayer(hero_a), &q_strict, &canon_ids).unwrap();
    let lean_pp = StatEngine::compute_per_player(&db, &reg, &q_strict, &canon_ids, 0, None).unwrap();

    assert_stat_results_exact("w4_lean_pool_strict", &cold_pool, &lean_pool, true);
    assert_stat_results_exact("w4_lean_pool_h2n15", &cold_pool_h2n, &lean_pool_h2n, true);
    assert_stat_results_exact("w4_lean_hero_strict", &cold_hero, &lean_hero, true);
    assert_eq!(cold_pp.len(), lean_pp.len());
    for (pid, cmap) in &cold_pp {
        assert_stat_results_exact(&format!("w4_lean_pp/{pid}"), cmap, &lean_pp[pid], true);
    }

    // 3. Upgrade Lean -> Full while Lean mmaps are ALREADY open in SegmentReader (#96 #1 regression!):
    // Existing valid lean files (`hot`/`ev`/`lines`) must be reused without destructive overwrite, and `num` added!
    let lean_mtimes: Vec<_> = db
        .segments()
        .iter()
        .map(|seg| {
            (
                fs::metadata(seg.dir().join(DECISIONS_HOT_FILENAME)).unwrap().modified().unwrap(),
                fs::metadata(seg.dir().join(DECISIONS_EV_FILENAME)).unwrap().modified().unwrap(),
                fs::metadata(seg.dir().join(DECISIONS_LINES_FILENAME)).unwrap().modified().unwrap(),
            )
        })
        .collect();

    let full = ensure_decisions_sidecars_cancellable(&db, true, &|| false)
        .expect("upgrade lean -> full while lean mmaps open");
    assert_eq!(full.segments_built, 2);
    assert!(full.num_bytes > 0);
    for (i, seg) in db.segments().iter().enumerate() {
        assert!(seg.dir().join(DECISIONS_NUM_FILENAME).exists());
        assert_eq!(
            fs::metadata(seg.dir().join(DECISIONS_HOT_FILENAME)).unwrap().modified().unwrap(),
            lean_mtimes[i].0,
            "decisions_hot.bin should not be rewritten on Lean->Full upgrade"
        );
        assert_eq!(
            fs::metadata(seg.dir().join(DECISIONS_EV_FILENAME)).unwrap().modified().unwrap(),
            lean_mtimes[i].1,
            "decisions_ev.bin should not be rewritten on Lean->Full upgrade"
        );
        assert_eq!(
            fs::metadata(seg.dir().join(DECISIONS_LINES_FILENAME)).unwrap().modified().unwrap(),
            lean_mtimes[i].2,
            "decisions_lines.bin should not be rewritten on Lean->Full upgrade"
        );
    }

    // 4. Verify Full Tier 5 (`ReconstructFromLinesPlusNum`) parity on `q_dec_eff` AND strict pool!
    let full_hero_eff = StatEngine::compute(&db, &reg, &Subject::SinglePlayer(hero_a), &q_dec_eff, &canon_ids).unwrap();
    let full_pool = StatEngine::compute(&db, &reg, &Subject::AllPlayers, &q_strict, &canon_ids).unwrap();
    assert_stat_results_exact("w4_full_hero_eff", &cold_hero_eff, &full_hero_eff, true);
    assert_stat_results_exact("w4_full_pool_strict", &cold_pool, &full_pool, true);
}
