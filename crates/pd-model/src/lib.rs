pub mod binary;
pub mod canonicalize;
pub mod card;
pub mod event;
pub mod hand;
pub mod pot_layers;
pub mod room;

pub use binary::{
    EventV2Rec, HandRec, PlayerCsrEntry, PlayerHandRec, RawIndexEntry, SegmentHeader,
    SEGMENT_MAGIC, SEGMENT_VERSION,
};
pub use canonicalize::{canonicalize_and_verify, CanonicalHand, CanonicalPlayer};
pub use card::{BoardSet, Card, HoleCards, NO_CARD};
pub use event::{ev_flags, ratio_bp, ActionKind, RawEvent, SizingBases, Street};
pub use hand::{
    compute_tournament_hash, hand_flags, is_gg_hidden_id, line_has_bounty_elim_award, pf_flags,
    raw_text_has_bounty_elim_award, winamax_tournament_id, EV_NET_UNITS_PENDING, HandAccounting,
    Position, QuarantineReason, RawParsedHand, RawSeat,
};
pub use room::{
    compute_hand_dedup_key, is_currency_symbol, is_known_iso_currency_code,
    is_listed_currency_symbol, is_standalone_currency_prefix, is_unlisted_iso_currency_upper,
    parse_units, strip_leading_currency, strip_trailing_currency, units_from_f64, units_to_f64,
    BattleRoyaleStage, Currency, GameFormat, GameType, MysteryBountyPhase, Room, Units, UNIT_SCALE,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn card_parse_and_w7_roundtrip() {
        for r in 0..13u8 {
            for s in 0..4u8 {
                let c = Card::from_r4s(r, s).unwrap();
                let w7 = c.to_w7();
                assert_eq!(Card::from_w7(w7), c);
                let parsed = Card::parse(&c.to_string()).unwrap();
                assert_eq!(parsed, c);
            }
        }
        // iPoker XML style
        assert_eq!(Card::parse("H9"), Card::parse("9h"));
        assert_eq!(Card::parse("C10"), Card::parse("Tc"));
        assert_eq!(Card::parse("SA"), Card::parse("As"));
        // 13x13 matrix
        let ah = Card::parse("Ah").unwrap();
        let as_ = Card::parse("As").unwrap();
        let kh = Card::parse("Kh").unwrap();
        let ks = Card::parse("Ks").unwrap();
        assert_eq!(Card::matrix_169_index(ah, as_), Some(0)); // AA
        assert_eq!(Card::matrix_169_index(ah, kh), Some(1)); // AKs
        assert_eq!(Card::matrix_169_index(ah, ks), Some(13)); // AKo
    }

    #[test]
    fn exact_units_and_ratio_bp_no_float_drift() {
        assert_eq!(parse_units("$1,234.50"), Some(12_345_000));
        assert_eq!(parse_units("₮0.05"), Some(500));
        // Classic PokerLens float bug: 594 / 1080 = 55.00000000000001%
        assert_eq!(ratio_bp(594 * UNIT_SCALE, 1080 * UNIT_SCALE), Some(5500));
    }

    #[test]
    fn canonicalize_validates_accounting_and_ev_from_node() {
        let raw = RawParsedHand {
            room: Room::PokerStars,
            room_hand_id: "1001".into(),
            tournament_id: None,
            table_name: "T1".into(),
            game_type: GameType::Nlh,
            format: GameFormat::Cash,
            currency: Currency::Usd,
            table_max: 6,
            button_seat: 1,
            timestamp_utc: 1_700_000_000,
            sb_units: 5_000,  // $0.50
            bb_units: 10_000, // $1.00
            ante_units: 0,
            straddle_units: 0,
            buyin_cents: 0,
            bounty_pool_cents: 0,
            tournament_level: 0,
            rake_units: 5_000, // $0.50
            splash_fee_units: 0,
            splash_dropped_units: 0,
            jackpot_units: 0,
            cashout_fee_units: 0,
            total_pot_reported: Some(100_000),
            is_rit: false,
            is_two_boards: false,
            is_bomb_pot: false,
            buyin_currency: Currency::Chips,
            buyin_known: false,
            fixed_short_bb: false,
            seats: vec![
                RawSeat {
                    seat_no: 1,
                    player_name: "BtnHero".into(),
                    starting_stack: 1_000_000, // $100
                    bounty: 0,
                    hole_cards: HoleCards::parse_tokens("Ah Kh"),
                    is_hero: true,
                    is_sitting_out: false,
                    showed_hand: false,
                    mucked_hand: false,
                },
                RawSeat {
                    seat_no: 2,
                    player_name: "SbVillain".into(),
                    starting_stack: 500_000, // $50
                    bounty: 0,
                    hole_cards: HoleCards::EMPTY,
                    is_hero: false,
                    is_sitting_out: false,
                    showed_hand: false,
                    mucked_hand: false,
                },
                RawSeat {
                    seat_no: 3,
                    player_name: "BbVillain".into(),
                    starting_stack: 800_000, // $80
                    bounty: 0,
                    hole_cards: HoleCards::EMPTY,
                    is_hero: false,
                    is_sitting_out: false,
                    showed_hand: false,
                    mucked_hand: false,
                },
            ],
            events: vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 5_000),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, 10_000),
                RawEvent {
                    actor_seat: 1,
                    street: Street::Preflop,
                    action: ActionKind::Raise,
                    amount: 25_000,
                    is_raise_to: true,
                    is_allin_marked: false,
                    board_idx: 0,
                    time_ms: 0,
                    synthesized: false,
                },
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Preflop, ActionKind::Call, 15_000),
                // Flop pot = 55_000 ($5.50). BB checks, BTN cbets 25_000 ($2.50), BB raises to 70_000 ($7.00), BTN folds!
                RawEvent::simple(3, Street::Flop, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Flop, ActionKind::Bet, 25_000),
                RawEvent {
                    actor_seat: 3,
                    street: Street::Flop,
                    action: ActionKind::Raise,
                    amount: 70_000,
                    is_raise_to: true,
                    is_allin_marked: false,
                    board_idx: 0,
                    time_ms: 0,
                    synthesized: false,
                },
                RawEvent::simple(1, Street::Flop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Flop, ActionKind::UncalledReturn, 45_000),
                RawEvent::simple(3, Street::Flop, ActionKind::Collect, 100_000),
            ],
            boards: {
                let mut bs = BoardSet::EMPTY;
                bs.set_board(
                    0,
                    &[
                        Card::parse("7c").unwrap(),
                        Card::parse("6d").unwrap(),
                        Card::parse("2s").unwrap(),
                    ],
                );
                bs
            },
            raw_text: "sample".into(),
        };

        let ch = canonicalize_and_verify(raw, 1, 1).expect("hand must verify");
        assert_eq!(ch.accounting.imbalance_units, 0);
        // BTN Hero net = -25_000 (pre) - 25_000 (flop cbet) = -50_000 (-5bb)
        assert_eq!(ch.players[0].rec.net_units, -50_000);
        // Check mid-street EV from node on BTN's fold facing check-raise:
        // actor_invested_before = 50_000, net_units = -50_000 => ev_from_node = net + invested_before = 0!
        let btn_fold = ch.events.iter().find(|e| e.actor_seat == 0 && e.action == ActionKind::Fold as u8).unwrap();
        assert_eq!(btn_fold.actor_invested_before, 50_000);
        assert_eq!(ch.players[0].rec.net_units + btn_fold.actor_invested_before, 0);
    }

    #[test]
    fn canonicalize_opportunity_guards_donk_cbet_and_allin_3bet() {
        // 1) BTN donk-bet guard: BTN opens PF, BB calls; on Flop BB donks, BTN folds -> NOT FOLD_TO_CBET_FLOP[_OPP]!
        let raw_donk = RawParsedHand {
            room: Room::PokerStars,
            room_hand_id: "donk_1".into(),
            tournament_id: None,
            table_name: "Escape Room 6".into(), // contains "cap" substring, must NOT trigger cap!
            game_type: GameType::Nlh,
            format: GameFormat::Cash,
            currency: Currency::Usd,
            table_max: 6,
            button_seat: 1,
            timestamp_utc: 1_700_000_000,
            sb_units: 5_000,
            bb_units: 10_000,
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
            total_pot_reported: None,
            is_rit: false,
            is_two_boards: false,
            is_bomb_pot: false,
            buyin_currency: Currency::Chips,
            buyin_known: false,
            fixed_short_bb: false,
            seats: vec![
                RawSeat {
                    seat_no: 1,
                    player_name: "Btn".into(),
                    starting_stack: 1_000_000,
                    bounty: 0,
                    hole_cards: HoleCards::EMPTY,
                    is_hero: false,
                    is_sitting_out: false,
                    showed_hand: false,
                    mucked_hand: false,
                },
                RawSeat {
                    seat_no: 2,
                    player_name: "Sb".into(),
                    starting_stack: 1_000_000,
                    bounty: 0,
                    hole_cards: HoleCards::EMPTY,
                    is_hero: false,
                    is_sitting_out: false,
                    showed_hand: false,
                    mucked_hand: false,
                },
                RawSeat {
                    seat_no: 3,
                    player_name: "Bb".into(),
                    starting_stack: 1_000_000,
                    bounty: 0,
                    hole_cards: HoleCards::EMPTY,
                    is_hero: false,
                    is_sitting_out: false,
                    showed_hand: false,
                    mucked_hand: false,
                },
            ],
            events: vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 5_000),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, 10_000),
                RawEvent {
                    actor_seat: 1,
                    street: Street::Preflop,
                    action: ActionKind::Raise,
                    amount: 25_000,
                    is_raise_to: true,
                    is_allin_marked: false,
                    board_idx: 0,
                    time_ms: 0,
                    synthesized: false,
                },
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Preflop, ActionKind::Call, 15_000),
                RawEvent::simple(3, Street::Flop, ActionKind::Bet, 20_000),
                RawEvent::simple(1, Street::Flop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Flop, ActionKind::UncalledReturn, 20_000),
                RawEvent::simple(3, Street::Flop, ActionKind::Collect, 55_000),
            ],
            boards: {
                let mut bs = BoardSet::EMPTY;
                bs.set_board(
                    0,
                    &[
                        Card::parse("7c").unwrap(),
                        Card::parse("6d").unwrap(),
                        Card::parse("2s").unwrap(),
                    ],
                );
                bs
            },
            raw_text: "donk".into(),
        };
        let ch_donk = canonicalize_and_verify(raw_donk, 1, 1).unwrap();
        let btn_pf = ch_donk.players[0].rec.preflop_flags;
        assert_eq!(btn_pf & pf_flags::FOLD_TO_CBET_FLOP_OPP, 0);
        assert_eq!(btn_pf & pf_flags::FOLD_TO_CBET_FLOP, 0);

        // 2) HU All-in open PF by BTN (stack 200_000): BB cannot re-raise (only Call/Fold) -> NO THREE_BET_OPP!
        let raw_ai_open = RawParsedHand {
            room: Room::PokerStars,
            room_hand_id: "ai_open".into(),
            tournament_id: None,
            table_name: "T".into(),
            game_type: GameType::Nlh,
            format: GameFormat::Cash,
            currency: Currency::Usd,
            table_max: 2,
            button_seat: 1,
            timestamp_utc: 1_700_000_000,
            sb_units: 5_000,
            bb_units: 10_000,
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
            total_pot_reported: None,
            is_rit: false,
            is_two_boards: false,
            is_bomb_pot: false,
            buyin_currency: Currency::Chips,
            buyin_known: false,
            fixed_short_bb: false,
            seats: vec![
                RawSeat {
                    seat_no: 1,
                    player_name: "Btn".into(),
                    starting_stack: 200_000,
                    bounty: 0,
                    hole_cards: HoleCards::EMPTY,
                    is_hero: false,
                    is_sitting_out: false,
                    showed_hand: false,
                    mucked_hand: false,
                },
                RawSeat {
                    seat_no: 2,
                    player_name: "Bb".into(),
                    starting_stack: 200_000,
                    bounty: 0,
                    hole_cards: HoleCards::EMPTY,
                    is_hero: false,
                    is_sitting_out: false,
                    showed_hand: false,
                    mucked_hand: false,
                },
            ],
            events: vec![
                RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, 5_000),
                RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, 10_000),
                RawEvent {
                    actor_seat: 1,
                    street: Street::Preflop,
                    action: ActionKind::AllIn,
                    amount: 195_000,
                    is_raise_to: false,
                    is_allin_marked: true,
                    board_idx: 0,
                    time_ms: 0,
                    synthesized: false,
                },
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(1, Street::Preflop, ActionKind::UncalledReturn, 190_000),
                RawEvent::simple(1, Street::Preflop, ActionKind::Collect, 20_000),
            ],
            boards: BoardSet::EMPTY,
            raw_text: "ai_open".into(),
        };
        let ch_ai = canonicalize_and_verify(raw_ai_open, 2, 1).unwrap();
        assert_eq!(ch_ai.players[1].rec.preflop_flags & pf_flags::THREE_BET_OPP, 0);
    }

    #[test]
    fn canonicalize_vpip_is_strictly_preflop_only() {
        // 3-handed limped pot: UTG/BTN fold, SB completes to 1 BB, BB checks preflop.
        // Flop: SB bets 10_000, BB calls 10_000; Turn: BB bets 20_000, SB folds.
        // BB never voluntarily put money in preflop -> pf_flags::VPIP MUST stay 0!
        let mut bs = BoardSet::EMPTY;
        bs.set_board(
            0,
            &[
                Card::parse("As").unwrap(),
                Card::parse("7d").unwrap(),
                Card::parse("2c").unwrap(),
                Card::parse("9h").unwrap(),
            ],
        );
        let raw = RawParsedHand {
            room: Room::PokerStars,
            room_hand_id: "limp_bb_postflop".into(),
            tournament_id: None,
            table_name: "T".into(),
            game_type: GameType::Nlh,
            format: GameFormat::Cash,
            currency: Currency::Usd,
            table_max: 6,
            button_seat: 1,
            timestamp_utc: 1_700_000_000,
            sb_units: 5_000,
            bb_units: 10_000,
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
            total_pot_reported: None,
            is_rit: false,
            is_two_boards: false,
            is_bomb_pot: false,
            buyin_currency: Currency::Chips,
            buyin_known: false,
            fixed_short_bb: false,
            seats: vec![
                RawSeat {
                    seat_no: 1,
                    player_name: "Btn".into(),
                    starting_stack: 1_000_000,
                    bounty: 0,
                    hole_cards: HoleCards::EMPTY,
                    is_hero: false,
                    is_sitting_out: false,
                    showed_hand: false,
                    mucked_hand: false,
                },
                RawSeat {
                    seat_no: 2,
                    player_name: "Sb".into(),
                    starting_stack: 1_000_000,
                    bounty: 0,
                    hole_cards: HoleCards::EMPTY,
                    is_hero: false,
                    is_sitting_out: false,
                    showed_hand: false,
                    mucked_hand: false,
                },
                RawSeat {
                    seat_no: 3,
                    player_name: "Bb".into(),
                    starting_stack: 500_000,
                    bounty: 0,
                    hole_cards: HoleCards::EMPTY,
                    is_hero: false,
                    is_sitting_out: false,
                    showed_hand: false,
                    mucked_hand: false,
                },
            ],
            events: vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 5_000),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, 10_000),
                RawEvent::simple(1, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(2, Street::Preflop, ActionKind::Call, 5_000),
                RawEvent::simple(3, Street::Preflop, ActionKind::Check, 0),
                RawEvent::simple(2, Street::Flop, ActionKind::Bet, 10_000),
                RawEvent::simple(3, Street::Flop, ActionKind::Call, 10_000),
                RawEvent::simple(2, Street::Turn, ActionKind::Check, 0),
                RawEvent::simple(3, Street::Turn, ActionKind::Bet, 20_000),
                RawEvent::simple(2, Street::Turn, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Turn, ActionKind::UncalledReturn, 20_000),
                RawEvent::simple(3, Street::Turn, ActionKind::Collect, 40_000),
            ],
            boards: bs,
            raw_text: "limp_bb_postflop".into(),
        };
        let ch = canonicalize_and_verify(raw, 3, 1).unwrap();
        let sb_pf = ch.players[1].rec.preflop_flags;
        let bb_pf = ch.players[2].rec.preflop_flags;
        assert_ne!(sb_pf & pf_flags::VPIP, 0, "SB limped preflop -> VPIP");
        assert_eq!(
            bb_pf & pf_flags::VPIP,
            0,
            "BB checked preflop and called/bet only postflop -> must NOT set pf_flags::VPIP"
        );
    }

    #[test]
    fn canonicalize_quarantines_out_of_order_turn_before_flop() {
        let mut bs = BoardSet::EMPTY;
        bs.set_board(
            0,
            &[
                Card::parse("As").unwrap(),
                Card::parse("7d").unwrap(),
                Card::parse("2c").unwrap(),
                Card::parse("9h").unwrap(),
            ],
        );
        let raw = RawParsedHand {
            room: Room::PokerStars,
            room_hand_id: "turn_before_flop_raw".into(),
            tournament_id: None,
            table_name: "T".into(),
            game_type: GameType::Nlh,
            format: GameFormat::Cash,
            currency: Currency::Usd,
            table_max: 6,
            button_seat: 1,
            timestamp_utc: 1_700_000_000,
            sb_units: 5_000,
            bb_units: 10_000,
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
            total_pot_reported: None,
            is_rit: false,
            is_two_boards: false,
            is_bomb_pot: false,
            buyin_currency: Currency::Chips,
            buyin_known: false,
            fixed_short_bb: false,
            seats: vec![
                RawSeat {
                    seat_no: 1,
                    player_name: "Btn".into(),
                    starting_stack: 1_000_000,
                    bounty: 0,
                    hole_cards: HoleCards::EMPTY,
                    is_hero: false,
                    is_sitting_out: false,
                    showed_hand: false,
                    mucked_hand: false,
                },
                RawSeat {
                    seat_no: 2,
                    player_name: "Bb".into(),
                    starting_stack: 1_000_000,
                    bounty: 0,
                    hole_cards: HoleCards::EMPTY,
                    is_hero: false,
                    is_sitting_out: false,
                    showed_hand: false,
                    mucked_hand: false,
                },
            ],
            events: vec![
                RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, 5_000),
                RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, 10_000),
                RawEvent::simple(1, Street::Preflop, ActionKind::Raise, 20_000),
                RawEvent::simple(2, Street::Preflop, ActionKind::Call, 15_000),
                RawEvent::simple(2, Street::Turn, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Flop, ActionKind::Bet, 20_000),
                RawEvent::simple(2, Street::Flop, ActionKind::Fold, 0),
                RawEvent::simple(1, Street::Flop, ActionKind::UncalledReturn, 20_000),
                RawEvent::simple(1, Street::Flop, ActionKind::Collect, 50_000),
            ],
            boards: bs,
            raw_text: "turn_before_flop_raw".into(),
        };
        let err = canonicalize_and_verify(raw, 4, 1)
            .expect_err("Turn event preceding Flop event must quarantine");
        assert!(matches!(err, QuarantineReason::InvalidAction(_)));
    }

    #[test]
    fn v5057_fold_to_cbet_flop_guards_donk_incomplete_ai_and_3bet() {
        let mut bs = BoardSet::EMPTY;
        bs.set_board(
            0,
            &[
                Card::parse("As").unwrap(),
                Card::parse("7d").unwrap(),
                Card::parse("2c").unwrap(),
            ],
        );
        let mk_raw = |id: &str, stacks: [i64; 4], events: Vec<RawEvent>| RawParsedHand {
            room: Room::PokerStars,
            room_hand_id: id.into(),
            tournament_id: None,
            table_name: "CbetGuard".into(),
            game_type: GameType::Nlh,
            format: GameFormat::Mtt,
            currency: Currency::Usd,
            table_max: 6,
            button_seat: 1,
            timestamp_utc: 1_745_000_000,
            sb_units: 5_000,
            bb_units: 10_000,
            ante_units: 0,
            straddle_units: 0,
            buyin_cents: 10_900,
            bounty_pool_cents: 0,
            tournament_level: 0,
            rake_units: 0,
            splash_fee_units: 0,
            splash_dropped_units: 0,
            jackpot_units: 0,
            cashout_fee_units: 0,
            total_pot_reported: None,
            is_rit: false,
            is_two_boards: false,
            is_bomb_pot: false,
            buyin_currency: Currency::Chips,
            buyin_known: false,
            fixed_short_bb: false,
            seats: vec![
                RawSeat {
                    seat_no: 1,
                    player_name: "BtnPfa".into(),
                    starting_stack: stacks[0],
                    bounty: 0,
                    hole_cards: HoleCards::EMPTY,
                    is_hero: false,
                    is_sitting_out: false,
                    showed_hand: false,
                    mucked_hand: false,
                },
                RawSeat {
                    seat_no: 2,
                    player_name: "SbObs".into(),
                    starting_stack: stacks[1],
                    bounty: 0,
                    hole_cards: HoleCards::EMPTY,
                    is_hero: false,
                    is_sitting_out: false,
                    showed_hand: false,
                    mucked_hand: false,
                },
                RawSeat {
                    seat_no: 3,
                    player_name: "BbDonk".into(),
                    starting_stack: stacks[2],
                    bounty: 0,
                    hole_cards: HoleCards::EMPTY,
                    is_hero: false,
                    is_sitting_out: false,
                    showed_hand: false,
                    mucked_hand: false,
                },
                RawSeat {
                    seat_no: 4,
                    player_name: "UtgLimp".into(),
                    starting_stack: stacks[3],
                    bounty: 0,
                    hole_cards: HoleCards::EMPTY,
                    is_hero: false,
                    is_sitting_out: false,
                    showed_hand: false,
                    mucked_hand: false,
                },
            ],
            events,
            boards: bs,
            raw_text: format!("Hand #{id}"),
        };

        // 1) BB donk-bets flop, PFA (BTN, 25k remaining) goes incomplete all-in (< full raise), SB folds
        let h_donk_inc = canonicalize_and_verify(
            mk_raw(
                "donk_inc_ai",
                [50_000, 1_000_000, 1_000_000, 1_000_000],
                vec![
                    RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 5_000),
                    RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, 10_000),
                    RawEvent::simple(4, Street::Preflop, ActionKind::Fold, 0),
                    RawEvent {
                        actor_seat: 1,
                        street: Street::Preflop,
                        action: ActionKind::Raise,
                        amount: 25_000,
                        is_raise_to: true,
                        is_allin_marked: false,
                        board_idx: 0,
                        time_ms: 0,
                        synthesized: false,
                    },
                    RawEvent::simple(2, Street::Preflop, ActionKind::Call, 20_000),
                    RawEvent::simple(3, Street::Preflop, ActionKind::Call, 15_000),
                    RawEvent::simple(2, Street::Flop, ActionKind::Check, 0),
                    RawEvent::simple(3, Street::Flop, ActionKind::Bet, 20_000),
                    RawEvent::simple(1, Street::Flop, ActionKind::AllIn, 25_000),
                    RawEvent::simple(2, Street::Flop, ActionKind::Fold, 0),
                    RawEvent::simple(3, Street::Flop, ActionKind::Call, 5_000),
                    RawEvent::simple(3, Street::Flop, ActionKind::Collect, 125_000),
                ],
            ),
            1,
            1,
        )
        .unwrap();
        let sb_pf = h_donk_inc.players[1].rec.preflop_flags;
        assert_eq!(sb_pf & pf_flags::FOLD_TO_CBET_FLOP_OPP, 0);
        assert_eq!(sb_pf & pf_flags::FOLD_TO_CBET_FLOP, 0);
        assert_eq!(h_donk_inc.players[0].rec.preflop_flags & pf_flags::CBET_FLOP, 0);

        // 2) BB donk-bets flop 20k, PFA BTN full-raises to 60k, SB folds -> NOT FOLD_TO_CBET_FLOP_OPP
        let h_donk_full = canonicalize_and_verify(
            mk_raw(
                "donk_full_raise",
                [1_000_000, 1_000_000, 1_000_000, 1_000_000],
                vec![
                    RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 5_000),
                    RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, 10_000),
                    RawEvent::simple(4, Street::Preflop, ActionKind::Fold, 0),
                    RawEvent {
                        actor_seat: 1,
                        street: Street::Preflop,
                        action: ActionKind::Raise,
                        amount: 25_000,
                        is_raise_to: true,
                        is_allin_marked: false,
                        board_idx: 0,
                        time_ms: 0,
                        synthesized: false,
                    },
                    RawEvent::simple(2, Street::Preflop, ActionKind::Call, 20_000),
                    RawEvent::simple(3, Street::Preflop, ActionKind::Call, 15_000),
                    RawEvent::simple(2, Street::Flop, ActionKind::Check, 0),
                    RawEvent::simple(3, Street::Flop, ActionKind::Bet, 20_000),
                    RawEvent {
                        actor_seat: 1,
                        street: Street::Flop,
                        action: ActionKind::Raise,
                        amount: 60_000,
                        is_raise_to: true,
                        is_allin_marked: false,
                        board_idx: 0,
                        time_ms: 0,
                        synthesized: false,
                    },
                    RawEvent::simple(2, Street::Flop, ActionKind::Fold, 0),
                    RawEvent::simple(3, Street::Flop, ActionKind::Fold, 0),
                    RawEvent::simple(1, Street::Flop, ActionKind::UncalledReturn, 40_000),
                    RawEvent::simple(1, Street::Flop, ActionKind::Collect, 115_000),
                ],
            ),
            1,
            2,
        )
        .unwrap();
        assert_eq!(
            h_donk_full.players[1].rec.preflop_flags & pf_flags::FOLD_TO_CBET_FLOP_OPP,
            0
        );

        // 3) PFA CBets flop, BB raises, PFA 3-bets, UTG (who checked flop) folds -> NOT FOLD_TO_CBET_FLOP_OPP
        let h_3bet_flop = canonicalize_and_verify(
            mk_raw(
                "flop_3bet_guard",
                [1_000_000, 1_000_000, 1_000_000, 1_000_000],
                vec![
                    RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 5_000),
                    RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, 10_000),
                    RawEvent::simple(4, Street::Preflop, ActionKind::Call, 10_000),
                    RawEvent {
                        actor_seat: 1,
                        street: Street::Preflop,
                        action: ActionKind::Raise,
                        amount: 30_000,
                        is_raise_to: true,
                        is_allin_marked: false,
                        board_idx: 0,
                        time_ms: 0,
                        synthesized: false,
                    },
                    RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                    RawEvent::simple(3, Street::Preflop, ActionKind::Call, 20_000),
                    RawEvent::simple(4, Street::Preflop, ActionKind::Call, 20_000),
                    RawEvent::simple(3, Street::Flop, ActionKind::Check, 0),
                    RawEvent::simple(4, Street::Flop, ActionKind::Check, 0),
                    RawEvent::simple(1, Street::Flop, ActionKind::Bet, 20_000),
                    RawEvent {
                        actor_seat: 3,
                        street: Street::Flop,
                        action: ActionKind::Raise,
                        amount: 60_000,
                        is_raise_to: true,
                        is_allin_marked: false,
                        board_idx: 0,
                        time_ms: 0,
                        synthesized: false,
                    },
                    RawEvent::simple(4, Street::Flop, ActionKind::Call, 60_000),
                    RawEvent {
                        actor_seat: 1,
                        street: Street::Flop,
                        action: ActionKind::Raise,
                        amount: 140_000,
                        is_raise_to: true,
                        is_allin_marked: false,
                        board_idx: 0,
                        time_ms: 0,
                        synthesized: false,
                    },
                    RawEvent::simple(3, Street::Flop, ActionKind::Fold, 0),
                    RawEvent::simple(4, Street::Flop, ActionKind::Fold, 0),
                    RawEvent::simple(1, Street::Flop, ActionKind::UncalledReturn, 80_000),
                    RawEvent::simple(1, Street::Flop, ActionKind::Collect, 275_000),
                ],
            ),
            1,
            3,
        )
        .unwrap();
        assert_ne!(h_3bet_flop.players[0].rec.preflop_flags & pf_flags::CBET_FLOP, 0);
        // BB (players[2]) checked before CBet, then faced PFA's CBet and Raised -> FOLD_TO_CBET_FLOP_OPP != 0, FOLD_TO_CBET_FLOP == 0;
        // Later BB folded vs PFA 3-bet -> must NOT flip FOLD_TO_CBET_FLOP.
        let bb_pf = h_3bet_flop.players[2].rec.preflop_flags;
        assert_ne!(bb_pf & pf_flags::FOLD_TO_CBET_FLOP_OPP, 0);
        assert_eq!(bb_pf & pf_flags::FOLD_TO_CBET_FLOP, 0);
        // UTG (players[3]) checked before CBet, then faced CBet + BB's check-raise (2 bets) before acting -> NOT FOLD_TO_CBET_FLOP_OPP, and folding vs 3-bet does not set FOLD_TO_CBET_FLOP.
        let utg_pf = h_3bet_flop.players[3].rec.preflop_flags;
        assert_eq!(utg_pf & pf_flags::FOLD_TO_CBET_FLOP_OPP, 0);
        assert_eq!(utg_pf & pf_flags::FOLD_TO_CBET_FLOP, 0);
    }

    #[test]
    fn v5058_multi_collect_accumulates_own_stack_before() {
        const U: i64 = 10_000;
        let bs = BoardSet::EMPTY;
        let h = canonicalize_and_verify(
            RawParsedHand {
                room: Room::GGPoker,
                room_hand_id: "TM6731547244".into(),
                tournament_id: Some("100".into()),
                table_name: "MultiCollect".into(),
                game_type: GameType::Nlh,
                format: GameFormat::Mtt,
                currency: Currency::Chips,
                table_max: 6,
                button_seat: 1,
                timestamp_utc: 1_745_000_000,
                sb_units: 5_000 * U,
                bb_units: 10_000 * U,
                ante_units: 0,
                straddle_units: 0,
                buyin_cents: 1_000,
                bounty_pool_cents: 0,
                tournament_level: 10,
                rake_units: 0,
                splash_fee_units: 0,
                splash_dropped_units: 0,
                jackpot_units: 0,
                cashout_fee_units: 0,
                total_pot_reported: None,
                is_rit: false,
                is_two_boards: false,
                is_bomb_pot: false,
                buyin_currency: Currency::Chips,
            buyin_known: false,
            fixed_short_bb: false,
                seats: vec![
                    RawSeat {
                        seat_no: 1,
                        player_name: "Hero".into(),
                        starting_stack: 245_921 * U,
                        bounty: 0,
                        hole_cards: HoleCards::parse_tokens("As Ks"),
                        is_hero: true,
                        is_sitting_out: false,
                        showed_hand: true,
                        mucked_hand: false,
                    },
                    RawSeat {
                        seat_no: 2,
                        player_name: "Villain".into(),
                        starting_stack: 245_921 * U,
                        bounty: 0,
                        hole_cards: HoleCards::parse_tokens("Qh Qd"),
                        is_hero: false,
                        is_sitting_out: false,
                        showed_hand: true,
                        mucked_hand: false,
                    },
                ],
                events: vec![
                    RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, 5_000 * U),
                    RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, 10_000 * U),
                    RawEvent::simple(1, Street::Preflop, ActionKind::AllIn, 240_921 * U),
                    RawEvent::simple(2, Street::Preflop, ActionKind::Call, 235_921 * U),
                    RawEvent::simple(1, Street::Showdown, ActionKind::Collect, 426_534 * U),
                    RawEvent::simple(1, Street::Showdown, ActionKind::Collect, 65_308 * U),
                ],
                boards: bs,
                raw_text: "Poker Hand #TM6731547244: Tournament #100".into(),
            },
            32_411,
            1,
        )
        .unwrap();

        let collects: Vec<&EventV2Rec> = h
            .events
            .iter()
            .filter(|e| ActionKind::from_u8(e.action) == ActionKind::Collect)
            .collect();
        assert_eq!(collects.len(), 2);
        assert_eq!(collects[0].own_stack_before, 0);
        assert_eq!(collects[0].amount, 426_534 * U);
        assert_eq!(collects[1].own_stack_before, 426_534 * U);
        assert_eq!(collects[1].amount, 65_308 * U);
    }

    #[test]
    fn v5058_cumulative_short_allins_reopen_betting_selectively() {
        let bb = 10_000;
        let mk_sixmax = |id: &str, stacks: [i64; 6], events: Vec<RawEvent>| {
            canonicalize_and_verify(
                RawParsedHand {
                    room: Room::PokerStars,
                    room_hand_id: id.into(),
                    tournament_id: None,
                    table_name: "ShortReopen".into(),
                    game_type: GameType::Nlh,
                    format: GameFormat::Mtt,
                    currency: Currency::Chips,
                    table_max: 6,
                    button_seat: 1,
                    timestamp_utc: 1_745_000_100,
                    sb_units: 5_000,
                    bb_units: bb,
                    ante_units: 0,
                    straddle_units: 0,
                    buyin_cents: 1_000,
                    bounty_pool_cents: 0,
                    tournament_level: 1,
                    rake_units: 0,
                    splash_fee_units: 0,
                    splash_dropped_units: 0,
                    jackpot_units: 0,
                    cashout_fee_units: 0,
                    total_pot_reported: None,
                    is_rit: false,
                    is_two_boards: false,
                    is_bomb_pot: false,
                    buyin_currency: Currency::Chips,
            buyin_known: false,
            fixed_short_bb: false,
                    seats: (0..6)
                        .map(|i| RawSeat {
                            seat_no: (i + 1) as u8,
                            player_name: format!("P{}", i + 1),
                            starting_stack: stacks[i],
                            bounty: 0,
                            hole_cards: if i == 4 {
                                HoleCards::parse_tokens("As Ks")
                            } else {
                                HoleCards::EMPTY
                            },
                            is_hero: i == 4,
                            is_sitting_out: false,
                            showed_hand: false,
                            mucked_hand: false,
                        })
                        .collect(),
                    events,
                    boards: BoardSet::EMPTY,
                    raw_text: format!("Hand #{id}"),
                },
                100,
                1,
            )
            .unwrap()
        };

        // Scenario A: Hero(5=CO) open 3bb -> BTN(1) all-in 4bb -> SB(2) all-in 5bb -> BB(3) call -> Hero
        let mut bs = BoardSet::EMPTY;
        bs.set_board(
            0,
            &[
                Card::parse("2c").unwrap(),
                Card::parse("7d").unwrap(),
                Card::parse("9h").unwrap(),
                Card::parse("Jc").unwrap(),
                Card::parse("Qs").unwrap(),
            ],
        );
        let h_reopen = mk_sixmax(
            "reopen_double_short",
            [4 * bb, 5 * bb, 100 * bb, 100 * bb, 100 * bb, 100 * bb],
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, bb / 2),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, bb),
                RawEvent::simple(4, Street::Preflop, ActionKind::Fold, 0),
                RawEvent {
                    actor_seat: 5,
                    street: Street::Preflop,
                    action: ActionKind::Raise,
                    amount: 3 * bb,
                    is_raise_to: true,
                    is_allin_marked: false,
                    board_idx: 0,
                    time_ms: 0,
                    synthesized: false,
                },
                RawEvent::simple(6, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(1, Street::Preflop, ActionKind::AllIn, 4 * bb),
                RawEvent::simple(2, Street::Preflop, ActionKind::AllIn, 9 * bb / 2),
                RawEvent::simple(3, Street::Preflop, ActionKind::Call, 4 * bb),
                RawEvent::simple(5, Street::Preflop, ActionKind::Call, 2 * bb),
                RawEvent::simple(3, Street::Preflop, ActionKind::Collect, 19 * bb),
            ],
        );
        let hero_decs_a: Vec<&EventV2Rec> = h_reopen
            .events
            .iter()
            .filter(|e| e.actor_seat == 4 && ActionKind::from_u8(e.action).is_decision())
            .collect();
        assert_eq!(hero_decs_a.len(), 2);
        assert_ne!(hero_decs_a[1].flags & ev_flags::RAISE_AVAIL, 0, "cumulative 4bb+5bb must reopen Hero open 3bb");
        assert_ne!(hero_decs_a[1].flags & ev_flags::RAISE_NONALLIN_AVAIL, 0, "Hero & BB have 95bb left so non-allin min-raise 7bb is legal");

        // Scenario B: single short all-in 4bb -> SB folds -> BB calls -> Hero CANNOT re-raise
        let h_capped = mk_sixmax(
            "capped_single_short",
            [4 * bb, 100 * bb, 100 * bb, 100 * bb, 100 * bb, 100 * bb],
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, bb / 2),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, bb),
                RawEvent::simple(4, Street::Preflop, ActionKind::Fold, 0),
                RawEvent {
                    actor_seat: 5,
                    street: Street::Preflop,
                    action: ActionKind::Raise,
                    amount: 3 * bb,
                    is_raise_to: true,
                    is_allin_marked: false,
                    board_idx: 0,
                    time_ms: 0,
                    synthesized: false,
                },
                RawEvent::simple(6, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(1, Street::Preflop, ActionKind::AllIn, 4 * bb),
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Preflop, ActionKind::Call, 3 * bb),
                RawEvent::simple(5, Street::Preflop, ActionKind::Call, bb),
                RawEvent::simple(3, Street::Preflop, ActionKind::Collect, 12 * bb + bb / 2),
            ],
        );
        let hero_decs_b: Vec<&EventV2Rec> = h_capped
            .events
            .iter()
            .filter(|e| e.actor_seat == 4 && ActionKind::from_u8(e.action).is_decision())
            .collect();
        assert_eq!(hero_decs_b.len(), 2);
        assert_eq!(hero_decs_b[1].flags & ev_flags::RAISE_AVAIL, 0);
        assert_eq!(hero_decs_b[1].flags & ev_flags::RAISE_NONALLIN_AVAIL, 0);

        // Scenario C: seat 4 opens 3bb -> seat 5 allin 4bb -> seat 6 calls 4bb -> SB(2) allin 5bb -> BB folds ->
        // seat 4 reopened (5bb - 3bb >= 2bb), seat 6 still capped (5bb - 4bb < 2bb)!
        let h_mid_caller = mk_sixmax(
            "mid_caller_capped",
            [100 * bb, 5 * bb, 100 * bb, 100 * bb, 4 * bb, 100 * bb],
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, bb / 2),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, bb),
                RawEvent {
                    actor_seat: 4,
                    street: Street::Preflop,
                    action: ActionKind::Raise,
                    amount: 3 * bb,
                    is_raise_to: true,
                    is_allin_marked: false,
                    board_idx: 0,
                    time_ms: 0,
                    synthesized: false,
                },
                RawEvent::simple(5, Street::Preflop, ActionKind::AllIn, 4 * bb),
                RawEvent::simple(6, Street::Preflop, ActionKind::Call, 4 * bb),
                RawEvent::simple(1, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(2, Street::Preflop, ActionKind::AllIn, 9 * bb / 2),
                RawEvent::simple(3, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(4, Street::Preflop, ActionKind::Call, 2 * bb),
                RawEvent::simple(6, Street::Preflop, ActionKind::Call, bb),
                RawEvent::simple(6, Street::Preflop, ActionKind::Collect, 20 * bb),
            ],
        );
        let opener_2nd = h_mid_caller
            .events
            .iter()
            .filter(|e| e.actor_seat == 3 && ActionKind::from_u8(e.action).is_decision())
            .nth(1)
            .unwrap();
        let caller_2nd = h_mid_caller
            .events
            .iter()
            .filter(|e| e.actor_seat == 5 && ActionKind::from_u8(e.action).is_decision())
            .nth(1)
            .unwrap();
        assert_ne!(opener_2nd.flags & ev_flags::RAISE_AVAIL, 0);
        assert_ne!(opener_2nd.flags & ev_flags::RAISE_NONALLIN_AVAIL, 0);
        assert_eq!(caller_2nd.flags & ev_flags::RAISE_AVAIL, 0);
        assert_eq!(caller_2nd.flags & ev_flags::RAISE_NONALLIN_AVAIL, 0);
    }

    #[test]
    fn v5060_showdown_requires_two_eligible_non_sitting_out_seats_matching_river() {
        let bb = 10_000;
        let mut bs = BoardSet::EMPTY;
        bs.set_board(
            0,
            &[
                Card::parse("8d").unwrap(),
                Card::parse("Jc").unwrap(),
                Card::parse("Ad").unwrap(),
                Card::parse("Jd").unwrap(),
                Card::parse("3h").unwrap(),
            ],
        );

        // A) Unpruned sitting-out seat + Hero River shove + Opponent fold -> ZERO WENT_TO_SD!
        let uncontested_with_sitout = canonicalize_and_verify(
            RawParsedHand {
                room: Room::PokerStars,
                room_hand_id: "sd_guard_1".into(),
                tournament_id: None,
                table_name: "SDGuard".into(),
                game_type: GameType::Nlh,
                format: GameFormat::Cash,
                currency: Currency::Usd,
                table_max: 6,
                button_seat: 1,
                timestamp_utc: 1_745_000_200,
                sb_units: 5_000,
                bb_units: bb,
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
                total_pot_reported: None,
                is_rit: false,
                is_two_boards: false,
                is_bomb_pot: false,
                buyin_currency: Currency::Chips,
            buyin_known: false,
            fixed_short_bb: false,
                seats: vec![
                    RawSeat {
                        seat_no: 1,
                        player_name: "Hero".into(),
                        starting_stack: 100 * bb,
                        bounty: 0,
                        hole_cards: HoleCards::parse_tokens("As Ah"),
                        is_hero: true,
                        is_sitting_out: false,
                        showed_hand: false,
                        mucked_hand: false,
                    },
                    RawSeat {
                        seat_no: 2,
                        player_name: "Opp".into(),
                        starting_stack: 100 * bb,
                        bounty: 0,
                        hole_cards: HoleCards::EMPTY,
                        is_hero: false,
                        is_sitting_out: false,
                        showed_hand: false,
                        mucked_hand: false,
                    },
                    RawSeat {
                        seat_no: 3,
                        player_name: "Ghost".into(),
                        starting_stack: 100 * bb,
                        bounty: 0,
                        hole_cards: HoleCards::EMPTY,
                        is_hero: false,
                        is_sitting_out: true,
                        showed_hand: false,
                        mucked_hand: false,
                    },
                ],
                events: vec![
                    RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, bb / 2),
                    RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, bb),
                    RawEvent::simple(1, Street::Preflop, ActionKind::Call, bb / 2),
                    RawEvent::simple(2, Street::Preflop, ActionKind::Check, 0),
                    RawEvent::simple(2, Street::Flop, ActionKind::Check, 0),
                    RawEvent::simple(1, Street::Flop, ActionKind::Check, 0),
                    RawEvent::simple(2, Street::Turn, ActionKind::Check, 0),
                    RawEvent::simple(1, Street::Turn, ActionKind::Check, 0),
                    RawEvent::simple(2, Street::River, ActionKind::Check, 0),
                    RawEvent::simple(1, Street::River, ActionKind::Bet, 10 * bb),
                    RawEvent::simple(2, Street::River, ActionKind::Fold, 0),
                    RawEvent::simple(1, Street::River, ActionKind::UncalledReturn, 10 * bb),
                    RawEvent::simple(1, Street::Showdown, ActionKind::Collect, 2 * bb),
                ],
                boards: bs.clone(),
                raw_text: "Hand #sd_guard_1".into(),
            },
            9001,
            1,
        )
        .unwrap();
        assert!(uncontested_with_sitout
            .players
            .iter()
            .all(|p| (p.rec.preflop_flags & (pf_flags::WENT_TO_SD | pf_flags::WON_AT_SD | pf_flags::LOST_AT_SD)) == 0));

        // B) Genuine 3-way showdown: Player C all-in on Turn, Hero bets River, Player B folds -> Hero & C go to SD!
        let three_way_sidepot_fold = canonicalize_and_verify(
            RawParsedHand {
                room: Room::PokerStars,
                room_hand_id: "sd_3way_allin".into(),
                tournament_id: None,
                table_name: "SD3Way".into(),
                game_type: GameType::Nlh,
                format: GameFormat::Cash,
                currency: Currency::Usd,
                table_max: 6,
                button_seat: 1,
                timestamp_utc: 1_745_000_201,
                sb_units: 5_000,
                bb_units: bb,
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
                total_pot_reported: None,
                is_rit: false,
                is_two_boards: false,
                is_bomb_pot: false,
                buyin_currency: Currency::Chips,
            buyin_known: false,
            fixed_short_bb: false,
                seats: vec![
                    RawSeat {
                        seat_no: 1,
                        player_name: "Hero".into(),
                        starting_stack: 100 * bb,
                        bounty: 0,
                        hole_cards: HoleCards::parse_tokens("As Ah"),
                        is_hero: true,
                        is_sitting_out: false,
                        showed_hand: true,
                        mucked_hand: false,
                    },
                    RawSeat {
                        seat_no: 2,
                        player_name: "PlayerB".into(),
                        starting_stack: 100 * bb,
                        bounty: 0,
                        hole_cards: HoleCards::EMPTY,
                        is_hero: false,
                        is_sitting_out: false,
                        showed_hand: false,
                        mucked_hand: false,
                    },
                    RawSeat {
                        seat_no: 3,
                        player_name: "PlayerC".into(),
                        starting_stack: 5 * bb,
                        bounty: 0,
                        hole_cards: HoleCards::parse_tokens("Ks Kd"),
                        is_hero: false,
                        is_sitting_out: false,
                        showed_hand: true,
                        mucked_hand: false,
                    },
                ],
                events: vec![
                    RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, bb / 2),
                    RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, bb),
                    RawEvent::simple(1, Street::Preflop, ActionKind::Call, bb),
                    RawEvent::simple(2, Street::Preflop, ActionKind::Call, bb / 2),
                    RawEvent::simple(3, Street::Preflop, ActionKind::Check, 0),
                    RawEvent::simple(2, Street::Flop, ActionKind::Check, 0),
                    RawEvent::simple(3, Street::Flop, ActionKind::Check, 0),
                    RawEvent::simple(1, Street::Flop, ActionKind::Check, 0),
                    RawEvent::simple(2, Street::Turn, ActionKind::Check, 0),
                    RawEvent::simple(3, Street::Turn, ActionKind::AllIn, 4 * bb),
                    RawEvent::simple(1, Street::Turn, ActionKind::Call, 4 * bb),
                    RawEvent::simple(2, Street::Turn, ActionKind::Call, 4 * bb),
                    RawEvent::simple(2, Street::River, ActionKind::Check, 0),
                    RawEvent::simple(1, Street::River, ActionKind::Bet, 10 * bb),
                    RawEvent::simple(2, Street::River, ActionKind::Fold, 0),
                    RawEvent::simple(1, Street::River, ActionKind::UncalledReturn, 10 * bb),
                    RawEvent::simple(1, Street::Showdown, ActionKind::Collect, 15 * bb),
                ],
                boards: bs,
                raw_text: "Hand #sd_3way_allin".into(),
            },
            9002,
            1,
        )
        .unwrap();
        assert_ne!(three_way_sidepot_fold.players[0].rec.preflop_flags & pf_flags::WENT_TO_SD, 0);
        assert_eq!(three_way_sidepot_fold.players[1].rec.preflop_flags & pf_flags::WENT_TO_SD, 0);
        assert_ne!(three_way_sidepot_fold.players[2].rec.preflop_flags & pf_flags::WENT_TO_SD, 0);
    }

    #[test]
    fn v5065_pd_model_formats_currencies_buyin_flags_and_has_pko() {
        assert_eq!(std::mem::size_of::<HandRec>(), 136);
        assert_eq!(parse_units("R$55.50"), Some(555_000));
        assert_eq!(parse_units("C$22"), Some(220_000));
        assert_eq!(parse_units("Â¥209.00"), Some(2_090_000));
        assert_eq!(parse_units("â‚¬142.50"), Some(1_425_000));
        assert_eq!(parse_units("12abc"), None);

        assert!(GameFormat::Satellite.is_tournament());
        assert!(GameFormat::Flipout.is_tournament());
        assert!(GameFormat::BattleRoyale.is_tournament());
        assert!(GameFormat::Mtt.is_mtt_family());
        assert!(GameFormat::Pko.is_mtt_family());
        assert!(GameFormat::MysteryBounty.is_mtt_family());
        assert!(!GameFormat::Satellite.is_mtt_family());
        assert!(!GameFormat::Flipout.is_mtt_family());

        assert_eq!(Currency::Cny.buyin_to_usd_cents(72_000), 10_000);
        assert_eq!(Currency::Eur.buyin_to_usd_cents(10_000), 10_800);
        assert_eq!(Currency::Rub.buyin_to_usd_cents(95_000), 1_000);

        // Native GG PKO without bounty_pool_cents still receives HAS_PKO; explicit 0 freeroll sets BUYIN_KNOWN
        let pko_raw = RawParsedHand {
            room: Room::GGPoker,
            room_hand_id: "TM999".into(),
            tournament_id: Some("302128723".into()),
            table_name: "16".into(),
            game_type: GameType::Nlh,
            format: GameFormat::Pko,
            currency: Currency::Chips,
            table_max: 8,
            button_seat: 1,
            timestamp_utc: 1_750_000_000,
            sb_units: 5_000,
            bb_units: 10_000,
            ante_units: 0,
            straddle_units: 0,
            buyin_cents: 10_800,
            bounty_pool_cents: 0,
            tournament_level: 8,
            rake_units: 0,
            splash_fee_units: 0,
            splash_dropped_units: 0,
            jackpot_units: 0,
            cashout_fee_units: 0,
            total_pot_reported: None,
            is_rit: false,
            is_two_boards: false,
            is_bomb_pot: false,
            buyin_currency: Currency::Usd,
            buyin_known: true,
            fixed_short_bb: false,
            seats: vec![
                RawSeat {
                    seat_no: 1,
                    player_name: "Hero".into(),
                    starting_stack: 200_000,
                    bounty: 0,
                    hole_cards: HoleCards::parse_tokens("As Ks"),
                    is_hero: true,
                    is_sitting_out: false,
                    showed_hand: false,
                    mucked_hand: false,
                },
                RawSeat {
                    seat_no: 2,
                    player_name: "Villain".into(),
                    starting_stack: 200_000,
                    bounty: 0,
                    hole_cards: HoleCards::EMPTY,
                    is_hero: false,
                    is_sitting_out: false,
                    showed_hand: false,
                    mucked_hand: false,
                },
            ],
            events: vec![
                RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, 5_000),
                RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, 10_000),
                RawEvent::simple(1, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(2, Street::Preflop, ActionKind::UncalledReturn, 5_000),
                RawEvent::simple(2, Street::Showdown, ActionKind::Collect, 10_000),
            ],
            boards: BoardSet::default(),
            raw_text: "Poker Hand #TM999".into(),
        };
        let mut freeroll_raw = pko_raw.clone();
        freeroll_raw.format = GameFormat::Mtt;
        freeroll_raw.buyin_cents = 0;
        freeroll_raw.buyin_known = true;

        let pko_c = canonicalize_and_verify(pko_raw, 1, 1).unwrap();
        assert_ne!(pko_c.hand_rec.flags & hand_flags::HAS_PKO, 0);
        assert_eq!(pko_c.hand_rec.buyin_currency, Currency::Usd as u8);
        assert!(pko_c.hand_rec.buyin_is_known());

        let free_c = canonicalize_and_verify(freeroll_raw, 2, 1).unwrap();
        assert_eq!(free_c.hand_rec.flags & hand_flags::HAS_PKO, 0);
        assert!(free_c.hand_rec.buyin_is_known());
        assert_eq!(free_c.hand_rec.buyin_usd_cents(), 0);
    }

    #[test]
    fn v5077_incomplete_preflop_allin_keeps_pfa_and_three_bet_accurate() {
        let mut bs = BoardSet::EMPTY;
        bs.set_board(
            0,
            &[
                Card::parse("Ah").unwrap(),
                Card::parse("Kd").unwrap(),
                Card::parse("2c").unwrap(),
            ],
        );
        // Seat 1 (BTN): 100bb, Seat 2 (SB): 2.5bb, Seat 3 (BB): 100bb
        // BTN opens 2bb -> SB shoves 2.5bb (incomplete raise +0.5bb < 1bb!) -> BB calls 2.5bb
        // Flop: BB checks, BTN cbets, BB folds -> BTN must keep PFA/CBET_FLOP and SB must NOT get THREE_BET!
        let raw = RawParsedHand {
            room: Room::PokerStars,
            room_hand_id: "inc_pf_3bet".into(),
            tournament_id: Some("9001".into()),
            table_name: "T".into(),
            game_type: GameType::Nlh,
            format: GameFormat::Mtt,
            currency: Currency::Chips,
            table_max: 6,
            button_seat: 1,
            timestamp_utc: 1_750_000_000,
            sb_units: 5_000,
            bb_units: 10_000,
            ante_units: 0,
            straddle_units: 0,
            buyin_cents: 1_000,
            bounty_pool_cents: 0,
            tournament_level: 1,
            rake_units: 0,
            splash_fee_units: 0,
            splash_dropped_units: 0,
            jackpot_units: 0,
            cashout_fee_units: 0,
            total_pot_reported: None,
            is_rit: false,
            is_two_boards: false,
            is_bomb_pot: false,
            buyin_currency: Currency::Usd,
            buyin_known: true,
            fixed_short_bb: false,
            seats: vec![
                RawSeat {
                    seat_no: 1,
                    player_name: "BtnOpener".into(),
                    starting_stack: 1_000_000,
                    bounty: 0,
                    hole_cards: HoleCards::parse_tokens("As Ks"),
                    is_hero: true,
                    is_sitting_out: false,
                    showed_hand: false,
                    mucked_hand: false,
                },
                RawSeat {
                    seat_no: 2,
                    player_name: "SbShort".into(),
                    starting_stack: 25_000,
                    bounty: 0,
                    hole_cards: HoleCards::parse_tokens("Qc Jc"),
                    is_hero: false,
                    is_sitting_out: false,
                    showed_hand: true,
                    mucked_hand: false,
                },
                RawSeat {
                    seat_no: 3,
                    player_name: "BbCaller".into(),
                    starting_stack: 1_000_000,
                    bounty: 0,
                    hole_cards: HoleCards::EMPTY,
                    is_hero: false,
                    is_sitting_out: false,
                    showed_hand: false,
                    mucked_hand: false,
                },
            ],
            events: vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 5_000),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, 10_000),
                RawEvent {
                    is_raise_to: true,
                    ..RawEvent::simple(1, Street::Preflop, ActionKind::Raise, 20_000)
                },
                RawEvent {
                    actor_seat: 2,
                    street: Street::Preflop,
                    action: ActionKind::AllIn,
                    amount: 20_000,
                    is_raise_to: false,
                    is_allin_marked: true,
                    board_idx: 0,
                    time_ms: 0,
                    synthesized: false,
                },
                RawEvent::simple(3, Street::Preflop, ActionKind::Call, 15_000),
                RawEvent::simple(1, Street::Preflop, ActionKind::Call, 5_000),
                RawEvent::simple(3, Street::Flop, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Flop, ActionKind::Bet, 30_000),
                RawEvent::simple(3, Street::Flop, ActionKind::Fold, 0),
                RawEvent::simple(1, Street::Flop, ActionKind::UncalledReturn, 30_000),
                RawEvent::simple(1, Street::Showdown, ActionKind::Collect, 75_000),
            ],
            boards: bs,
            raw_text: "inc_pf_3bet".into(),
        };
        let ch = canonicalize_and_verify(raw, 10, 1).unwrap();
        let sb = &ch.players[1].rec;
        let bb_p = &ch.players[2].rec;
        let btn = &ch.players[0].rec;
        assert_eq!(sb.preflop_flags & pf_flags::THREE_BET, 0, "short shove must not set THREE_BET");
        assert_ne!(sb.preflop_flags & pf_flags::THREE_BET_OPP, 0);
        assert_ne!(bb_p.preflop_flags & pf_flags::THREE_BET_OPP, 0);
        assert_eq!(bb_p.preflop_flags & pf_flags::FOUR_BET_OPP, 0);
        assert_ne!(btn.preflop_flags & pf_flags::CBET_FLOP_OPP, 0);
        assert_ne!(btn.preflop_flags & pf_flags::CBET_FLOP, 0);
    }

    #[test]
    fn p0_03_and_p0_14_allin_flags_and_cash_tolerance() {
        let mut bs = BoardSet::EMPTY;
        bs.set_board(
            0,
            &[
                Card::parse("2c").unwrap(),
                Card::parse("7d").unwrap(),
                Card::parse("9h").unwrap(),
            ],
        );
        let make_raw = |room: Room, seat2_stack: Units, marked_ai: bool, collect: Units| RawParsedHand {
            room,
            room_hand_id: "p0_14".into(),
            tournament_id: None,
            table_name: "Cash".into(),
            game_type: GameType::Nlh,
            format: GameFormat::Cash,
            currency: Currency::Usd,
            table_max: 6,
            button_seat: 1,
            timestamp_utc: 1_750_000_001,
            sb_units: 500_000,
            bb_units: 1_000_000, // $50/$100 -> 1 bb = 1_000_000 units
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
            total_pot_reported: None,
            is_rit: false,
            is_two_boards: false,
            is_bomb_pot: false,
            buyin_currency: Currency::Usd,
            buyin_known: false,
            fixed_short_bb: false,
            seats: vec![
                RawSeat {
                    seat_no: 1,
                    player_name: "Btn".into(),
                    starting_stack: 20_000_000,
                    bounty: 0,
                    hole_cards: HoleCards::EMPTY,
                    is_hero: true,
                    is_sitting_out: false,
                    showed_hand: false,
                    mucked_hand: false,
                },
                RawSeat {
                    seat_no: 2,
                    player_name: "Bb".into(),
                    starting_stack: seat2_stack,
                    bounty: 0,
                    hole_cards: HoleCards::EMPTY,
                    is_hero: false,
                    is_sitting_out: false,
                    showed_hand: false,
                    mucked_hand: false,
                },
            ],
            events: vec![
                RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, 500_000),
                RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, 1_000_000),
                RawEvent {
                    is_raise_to: true,
                    ..RawEvent::simple(1, Street::Preflop, ActionKind::Raise, 3_000_000)
                },
                RawEvent {
                    actor_seat: 2,
                    street: Street::Preflop,
                    action: ActionKind::Call,
                    amount: 2_000_000,
                    is_raise_to: false,
                    is_allin_marked: marked_ai,
                    board_idx: 0,
                    time_ms: 0,
                    synthesized: false,
                },
                RawEvent::simple(1, Street::Flop, ActionKind::Bet, 1_000_000),
                RawEvent::simple(2, Street::Flop, ActionKind::Fold, 0),
                RawEvent::simple(1, Street::Flop, ActionKind::UncalledReturn, 1_000_000),
                RawEvent::simple(1, Street::Showdown, ActionKind::Collect, collect),
            ],
            boards: bs,
            raw_text: "p0_14".into(),
        };

        // Case 1: exact 0 remaining without marker -> both STRICT_ALLIN and H2N_ALLIN_15BB
        let mut h_zero = make_raw(Room::PokerStars, 3_000_000, false, 6_000_000);
        h_zero.events.retain(|e| e.street == Street::Preflop);
        h_zero.events.push(RawEvent::simple(1, Street::Showdown, ActionKind::Collect, 6_000_000));
        let ch0 = canonicalize_and_verify(h_zero, 1, 1).unwrap();
        let ev0 = ch0.events.iter().find(|e| e.actor_seat == 1 && e.action == ActionKind::Call as u8).unwrap();
        assert_ne!(ev0.flags & ev_flags::STRICT_ALLIN, 0);
        assert_ne!(ev0.flags & ev_flags::H2N_ALLIN_15BB, 0);

        // Case 2: 1.50 bb remaining without marker -> ONLY H2N_ALLIN_15BB, NOT STRICT_ALLIN
        let ch15 = canonicalize_and_verify(make_raw(Room::PokerStars, 4_500_000, false, 6_000_000), 2, 1).unwrap();
        let ev15 = ch15.events.iter().find(|e| e.actor_seat == 1 && e.action == ActionKind::Call as u8).unwrap();
        assert_eq!(ev15.flags & ev_flags::STRICT_ALLIN, 0);
        assert_ne!(ev15.flags & ev_flags::H2N_ALLIN_15BB, 0);

        // Case 3: 1.75 bb remaining WITH all-in marker on PokerStars -> quarantined!
        let err175 = canonicalize_and_verify(make_raw(Room::PokerStars, 4_750_000, true, 6_000_000), 3, 1);
        assert!(matches!(err175, Err(QuarantineReason::InvalidAction(_))));

        // Case 4: 1.75 bb remaining WITH all-in marker on CoinPoker quirk -> accepted with ROOM_ALLIN_MARKED only (no STRICT_ALLIN/H2N_ALLIN_15BB)
        let ch_cp = canonicalize_and_verify(make_raw(Room::CoinPoker, 4_750_000, true, 6_000_000), 4, 1).unwrap();
        let ev_cp = ch_cp.events.iter().find(|e| e.actor_seat == 1 && e.action == ActionKind::Call as u8).unwrap();
        assert_ne!(ev_cp.flags & ev_flags::ROOM_ALLIN_MARKED, 0);
        assert_eq!(ev_cp.flags & ev_flags::STRICT_ALLIN, 0);
        assert_eq!(ev_cp.flags & ev_flags::H2N_ALLIN_15BB, 0);

        // Case 5: $0.99 cash deficit on $50/$100 -> quarantined (chip_tolerance == 100 units = $0.01)
        let err_cash = canonicalize_and_verify(make_raw(Room::PokerStars, 10_000_000, false, 5_990_100), 5, 1);
        assert!(matches!(err_cash, Err(QuarantineReason::ChipImbalance { .. })));

        // Case 6 (Wave 2 NEW-P0 07): non-split single-winner cash hand must reject even 1 cent ($0.01 = 100 units) deficit
        let err_1c = canonicalize_and_verify(make_raw(Room::PokerStars, 10_000_000, false, 5_999_900), 6, 1);
        assert!(
            matches!(err_1c, Err(QuarantineReason::ChipImbalance { .. })),
            "single-winner non-split cash hand must require exact cent balance: {err_1c:?}"
        );
    }
}
