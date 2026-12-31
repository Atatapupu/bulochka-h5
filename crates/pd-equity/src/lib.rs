pub mod allin_ev;
pub mod classify;
pub mod ffi;
pub mod plo;

pub use allin_ev::{
    build_side_pot_layers, canonical_preflop_hu_key, compute_allin_ev, compute_allin_ev_in_place,
    compute_allin_ev_with_config, eval_realized_payouts, eval_short_deck_r4s,
    last_decision_board_len, AllinEvConfig, AllinEvOutcome, EvMethod, RakeDeductionMode,
    SidePotLayer,
};
pub use classify::{
    board_bits, board_features, classify_flop, classify_hand, classify_nlh_hand,
    classify_omaha_hand, classify_omaha_made, classify_short_deck_hand,
    compute_board_texture_bits, compute_board_texture_bits_for_game, enrich_hand,
    flop_connectivity, hand_class_bits, is_scattered, omaha_draws, one_card_straights_from_mask,
    one_card_straights_short_deck, pack_hand_class, straight_pairs_from_mask,
    straight_pairs_short_deck, unpack_draws, unpack_hand_class, unpack_postflop_category,
    BoardFeatures, FlopClass, FlopClassification, HandClass, HandFeatures, OmahaMade,
    PostflopCategory, RankPattern,
};
pub use ffi::{
    board_info_cards, board_info_r4s, combo_index_r4s, ensure_init, equity_exact_hu,
    equity_exact_w7, equity_mc_hu, equity_mc_w7, eval7_w7, eval7_w7_batch, eval7_w7_batch_flat,
    eval_cards, eval_r4s, hero_equity_cards, hero_equity_r4s, score_category, EqBoardInfo,
    EqResult, EquityError, BOARD_INFO_FLAG_GUTSHOT, BOARD_INFO_FLAG_NUT_FD,
    BOARD_INFO_FLAG_STRONG_DRAW, EQ_NUM_COMBOS,
};
pub use plo::{
    eval_omaha_best_combo, eval_omaha_cards, eval_omaha_r4s, plo_board_showdown, plo_equity_exact,
    plo_equity_mc, plo_multi_board_showdown, plo_two_board_equity, PloShowdownResult,
};

#[cfg(test)]
mod tests {
    use super::*;
    use pd_model::{
        canonicalize_and_verify, hand_flags, units_from_f64, units_to_f64, ActionKind, BoardSet,
        Card, Currency, GameFormat, GameType, HoleCards, RawEvent, RawParsedHand, RawSeat, Room,
        Street,
    };

    fn parse_cards(s: &str) -> Vec<Card> {
        s.split_whitespace()
            .map(|tok| Card::parse(tok).unwrap_or_else(|| panic!("bad card {tok}")))
            .collect()
    }

    fn parse_r4s(s: &str) -> Vec<u8> {
        parse_cards(s).into_iter().map(|c| c.0).collect()
    }

    fn parse_w7_7(s: &str) -> [u8; 7] {
        let cs = parse_cards(s);
        assert_eq!(cs.len(), 7);
        let mut out = [0u8; 7];
        for (i, c) in cs.into_iter().enumerate() {
            out[i] = c.to_w7();
        }
        out
    }

    // ========================================================================
    // 1. C11 FFI Wrapper Tests
    // ========================================================================

    #[test]
    fn ffi_eval7_w7_and_batch_and_r4s_parity() {
        let royal = parse_w7_7("As Ks Qs Js Ts 2c 3d");
        let wheel_sf = parse_w7_7("Ah 2h 3h 4h 5h Kc Kd");
        let quads = parse_w7_7("As Ah Ad Ac Ks 2c 3d");
        let fh = parse_w7_7("As Ah Ad Kc Ks 2c 3d");
        let flush = parse_w7_7("Ah Kh 9h 5h 2h 3c 4d");
        let straight = parse_w7_7("Ah Kd Qc Js Td 2c 3d");
        let trips = parse_w7_7("As Ah Ad Kc Qc 2d 3h");
        let two_pair = parse_w7_7("As Ah Kd Kc Qc 2d 3h");
        let pair = parse_w7_7("As Ah Kd Qc Jc 2d 3h");
        let high = parse_w7_7("As Kd Qc Jc 9h 2d 3h");

        let hands = [royal, wheel_sf, quads, fh, flush, straight, trips, two_pair, pair, high];
        let batch = eval7_w7_batch(&hands);
        assert_eq!(batch.len(), hands.len());

        let expected_cats = [8u8, 8, 7, 6, 5, 4, 3, 2, 1, 0];
        for (i, &h) in hands.iter().enumerate() {
            let single = eval7_w7(&h);
            assert_eq!(single, batch[i], "batch mismatch at {i}");
            assert_eq!(score_category(single), expected_cats[i], "cat mismatch at {i}");
        }
        // Strictly descending strength order
        for w in batch.windows(2) {
            assert!(w[0] > w[1], "expected {} > {}", w[0], w[1]);
        }

        // Verify flat batch & R4S parity
        let flat: Vec<u8> = hands.iter().flat_map(|h| h.iter().copied()).collect();
        let mut flat_out = vec![0u32; hands.len()];
        eval7_w7_batch_flat(&flat, &mut flat_out).unwrap();
        assert_eq!(flat_out, batch);

        let r4s_royal = parse_r4s("As Ks Qs Js Ts 2c 3d");
        assert_eq!(eval_r4s(&r4s_royal), batch[0]);
    }

    #[test]
    fn ffi_equity_exact_and_mc_deterministic() {
        // AA vs KK preflop exact across all 3 suit-overlap cases (average = 81.946%):
        // - 0 shared suits (Ah As vs Kc Kd): 81.2555%
        // - 1 shared suit  (Ah As vs Kh Kd): 81.9461%
        // - 2 shared suits (Ah As vs Kh Ks): 82.6366%
        let aa = parse_cards("Ah As");
        let kk0 = parse_cards("Kc Kd");
        let kk1 = parse_cards("Kh Kd");
        let kk2 = parse_cards("Kh Ks");
        let exact0 = equity_exact_hu([aa[0], aa[1]], [kk0[0], kk0[1]], &[]).unwrap();
        let exact1 = equity_exact_hu([aa[0], aa[1]], [kk1[0], kk1[1]], &[]).unwrap();
        let exact2 = equity_exact_hu([aa[0], aa[1]], [kk2[0], kk2[1]], &[]).unwrap();
        assert_eq!(exact0.n, 1_712_304);
        assert_eq!(exact1.n, 1_712_304);
        assert_eq!(exact2.n, 1_712_304);
        assert!((exact0.equity - 0.812555).abs() < 0.0005, "0-shared eq = {}", exact0.equity);
        assert!((exact1.equity - 0.819461).abs() < 0.0005, "1-shared eq = {}", exact1.equity);
        assert!((exact2.equity - 0.826366).abs() < 0.0005, "2-shared eq = {}", exact2.equity);

        // Verify static 47,008-orbit preflop HU LUT matches live exact C11 enumeration bit-for-bit!
        for &(a0, a1, b0, b1) in &[
            ("Ah", "As", "Kc", "Kd"),
            ("Ah", "As", "Kh", "Kd"),
            ("Ah", "As", "Kh", "Ks"),
            ("As", "Ks", "Qh", "Qd"),
            ("2c", "2d", "Ac", "Kh"),
            ("7s", "6s", "Ah", "Kd"),
        ] {
            let c1a = Card::parse(a0).unwrap();
            let c1b = Card::parse(a1).unwrap();
            let c2a = Card::parse(b0).unwrap();
            let c2b = Card::parse(b1).unwrap();
            let exact = equity_exact_hu([c1a, c1b], [c2a, c2b], &[]).unwrap();
            let (lut0, lut1) =
                allin_ev::preflop_hu_exact_equity_cached(c1a.0, c1b.0, c2a.0, c2b.0).unwrap();
            assert!((lut0 - exact.equity).abs() < 1e-12, "LUT mismatch for {a0}{a1} vs {b0}{b1}: {lut0} vs {}", exact.equity);
            assert!((lut0 + lut1 - 1.0).abs() < 1e-12);
            let (rev0, rev1) =
                allin_ev::preflop_hu_exact_equity_cached(c2a.0, c2b.0, c1a.0, c1b.0).unwrap();
            assert!((rev0 - lut1).abs() < 1e-12 && (rev1 - lut0).abs() < 1e-12);
        }

        // Deterministic MC with same seed is bit-identical
        let mc1 = equity_mc_hu([aa[0], aa[1]], [kk1[0], kk1[1]], &[], 20_000, 12345).unwrap();
        let mc2 = equity_mc_hu([aa[0], aa[1]], [kk1[0], kk1[1]], &[], 20_000, 12345).unwrap();
        assert_eq!(mc1, mc2);
        assert!((mc1.equity - exact1.equity).abs() < 0.015);

        // Invalid duplicate card & invalid board length rejected cleanly
        assert!(matches!(
            equity_exact_hu([aa[0], aa[1]], [aa[0], kk0[1]], &[]),
            Err(EquityError::DuplicateCard(_))
        ));
        assert!(matches!(
            equity_exact_hu([aa[0], aa[1]], [kk0[0], kk0[1]], &parse_cards("2c 3d")),
            Err(EquityError::InvalidBoardLength(2))
        ));
    }

    #[test]
    fn ffi_board_info_and_hero_equity_r4s() {
        // Flop: Kh 8h 2c -> 49 remaining cards -> C(49, 2) = 1176 live combos
        let board = parse_r4s("Kh 8h 2c");
        let info = board_info_r4s(&board).unwrap();
        assert_eq!(info.n_live, 1176);
        assert_eq!(info.live_combos().len(), 1176);

        // Ah Qh has nut flush draw (bit 0 + bit 2)
        let ah = Card::parse("Ah").unwrap().0;
        let qh = Card::parse("Qh").unwrap().0;
        let flags = info.flags_of(ah, qh);
        assert_ne!(flags & BOARD_INFO_FLAG_STRONG_DRAW, 0);
        assert_ne!(flags & BOARD_INFO_FLAG_NUT_FD, 0);

        // KK (top set) has percentile near 1.0
        let ks = Card::parse("Ks").unwrap().0;
        let kd = Card::parse("Kd").unwrap().0;
        let kk_pct = info.pct_of(ks, kd).unwrap();
        assert!(kk_pct > 0.99, "top set pct = {kk_pct}");

        // Hero equity of KK vs uniform range on Kh 8h 2c should be > 95%
        let uniform = [1.0f64; EQ_NUM_COMBOS];
        let heq = hero_equity_r4s(&board, ks, kd, &uniform).unwrap();
        assert!(heq > 0.95, "top set hero_equity = {heq}");
    }

    // ========================================================================
    // 2. CoinPoker Real-Hand Parity & Multiway All-in EV Tests
    // ========================================================================

    #[test]
    fn coinpoker_184455700143_preflop_rit2_exact_parity() {
        // Real CoinPoker Hand #184455700143 from merged.txt / ev.log:
        // Hero [Ah Ac] vs 6de8649f [As Kd], preflop all-in, RIT 2 boards
        // Total pot 421.46 | Rake 6.00 | Splash Fee 0.20 => distributable 415.26
        // ev.log: col = 207.63, ev = 384.43, diff = +176.80
        let raw = RawParsedHand {
            room: Room::CoinPoker,
            room_hand_id: "184455700143".into(),
            tournament_id: None,
            table_name: "202116".into(),
            game_type: GameType::Nlh,
            format: GameFormat::Cash,
            currency: Currency::Usdt,
            table_max: 6,
            button_seat: 1,
            timestamp_utc: 1_795_596_035,
            sb_units: units_from_f64(1.0),
            bb_units: units_from_f64(2.0),
            ante_units: units_from_f64(0.50),
            straddle_units: 0,
            buyin_cents: 0,
            bounty_pool_cents: 0,
            tournament_level: 0,
            rake_units: units_from_f64(6.0),
            splash_fee_units: units_from_f64(0.20),
            splash_dropped_units: 0,
            jackpot_units: 0,
            cashout_fee_units: 0,
            total_pot_reported: Some(units_from_f64(421.46)),
            is_rit: true,
            is_two_boards: false,
            is_bomb_pot: false,
            buyin_currency: pd_model::Currency::Chips,
            buyin_known: false,
            fixed_short_bb: false,
            seats: vec![
                RawSeat {
                    seat_no: 1,
                    player_name: "1a7e869f".into(),
                    starting_stack: units_from_f64(191.0),
                    bounty: 0,
                    hole_cards: HoleCards::EMPTY,
                    is_hero: false,
                    is_sitting_out: false,
                    showed_hand: false,
                    mucked_hand: false,
                },
                RawSeat {
                    seat_no: 2,
                    player_name: "Hero".into(),
                    starting_stack: units_from_f64(309.56),
                    bounty: 0,
                    hole_cards: HoleCards::parse_tokens("Ah Ac"),
                    is_hero: true,
                    is_sitting_out: false,
                    showed_hand: true,
                    mucked_hand: false,
                },
                RawSeat {
                    seat_no: 3,
                    player_name: "41a5ede1".into(),
                    starting_stack: units_from_f64(291.08),
                    bounty: 0,
                    hole_cards: HoleCards::EMPTY,
                    is_hero: false,
                    is_sitting_out: false,
                    showed_hand: false,
                    mucked_hand: false,
                },
                RawSeat {
                    seat_no: 4,
                    player_name: "714cf69c".into(),
                    starting_stack: units_from_f64(447.05),
                    bounty: 0,
                    hole_cards: HoleCards::EMPTY,
                    is_hero: false,
                    is_sitting_out: false,
                    showed_hand: false,
                    mucked_hand: false,
                },
                RawSeat {
                    seat_no: 6,
                    player_name: "6de8649f".into(),
                    starting_stack: units_from_f64(208.98),
                    bounty: 0,
                    hole_cards: HoleCards::parse_tokens("As Kd"),
                    is_hero: false,
                    is_sitting_out: false,
                    showed_hand: true,
                    mucked_hand: false,
                },
            ],
            events: vec![
                RawEvent::simple(1, Street::Preflop, ActionKind::PostAnte, units_from_f64(0.50)),
                RawEvent::simple(2, Street::Preflop, ActionKind::PostAnte, units_from_f64(0.50)),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostAnte, units_from_f64(0.50)),
                RawEvent::simple(4, Street::Preflop, ActionKind::PostAnte, units_from_f64(0.50)),
                RawEvent::simple(6, Street::Preflop, ActionKind::PostAnte, units_from_f64(0.50)),
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, units_from_f64(1.0)),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, units_from_f64(2.0)),
                RawEvent::simple(4, Street::Preflop, ActionKind::Fold, 0),
                RawEvent {
                    actor_seat: 6,
                    street: Street::Preflop,
                    action: ActionKind::Raise,
                    amount: units_from_f64(6.0),
                    is_raise_to: true,
                    is_allin_marked: false,
                    board_idx: 0,
                    time_ms: 0,
                    synthesized: false,
                },
                RawEvent::simple(1, Street::Preflop, ActionKind::Fold, 0),
                RawEvent {
                    actor_seat: 2,
                    street: Street::Preflop,
                    action: ActionKind::Raise,
                    amount: units_from_f64(22.75),
                    is_raise_to: true,
                    is_allin_marked: false,
                    board_idx: 0,
                    time_ms: 0,
                    synthesized: false,
                },
                RawEvent::simple(3, Street::Preflop, ActionKind::Fold, 0),
                RawEvent {
                    actor_seat: 6,
                    street: Street::Preflop,
                    action: ActionKind::Raise,
                    amount: units_from_f64(48.0),
                    is_raise_to: true,
                    is_allin_marked: false,
                    board_idx: 0,
                    time_ms: 0,
                    synthesized: false,
                },
                RawEvent {
                    actor_seat: 2,
                    street: Street::Preflop,
                    action: ActionKind::AllIn,
                    amount: units_from_f64(286.31),
                    is_raise_to: false,
                    is_allin_marked: true,
                    board_idx: 0,
                    time_ms: 0,
                    synthesized: false,
                },
                RawEvent {
                    actor_seat: 6,
                    street: Street::Preflop,
                    action: ActionKind::AllIn,
                    amount: units_from_f64(160.48),
                    is_raise_to: false,
                    is_allin_marked: true,
                    board_idx: 0,
                    time_ms: 0,
                    synthesized: false,
                },
                RawEvent::simple(2, Street::Preflop, ActionKind::UncalledReturn, units_from_f64(100.58)),
                RawEvent::simple(2, Street::Showdown, ActionKind::Collect, units_from_f64(207.63)),
                RawEvent::simple(6, Street::Showdown, ActionKind::Collect, units_from_f64(207.63)),
            ],
            boards: {
                let mut bs = BoardSet::EMPTY;
                bs.set_board(0, &parse_cards("3d Jd 6s Js 7c"));
                bs.set_board(1, &parse_cards("7d Qs Th Jc 4h"));
                bs
            },
            raw_text: "coinpoker_184455700143".into(),
        };

        let mut hand = canonicalize_and_verify(raw, 184455700143, 1).expect("hand verifies");
        assert_eq!(hand.accounting.imbalance_units, 0);

        // Self-check realized RIT 2x payout equals collected (207.63 each)
        let realized = eval_realized_payouts(&hand, &AllinEvConfig::default()).unwrap();
        assert!((units_to_f64(realized[1].round() as i64) - 207.63).abs() < 0.01);
        assert!((units_to_f64(realized[4].round() as i64) - 207.63).abs() < 0.01);

        let res = compute_allin_ev(&mut hand);
        assert!(res.applied);
        assert_eq!(res.method, EvMethod::Exact);
        assert_eq!(res.allin_board_len, 0);
        assert_ne!(hand.hand_rec.flags & hand_flags::HAS_ALLIN_EQUITY, 0);

        let hero_ev_col = units_to_f64(res.expected_collected[1]);
        let hero_diff = units_to_f64(hand.players[1].rec.ev_net_units - hand.players[1].rec.net_units);
        assert!((hero_ev_col - 384.43).abs() < 0.01, "expected 384.43, got {hero_ev_col}");
        assert!((hero_diff - 176.80).abs() < 0.01, "expected diff 176.80, got {hero_diff}");
    }

    #[test]
    fn coinpoker_184317700198_flop_rit3_exact_parity() {
        // Real CoinPoker Hand #184317700198: flop [6h 4h 2s], Hero [Tc Td] vs e7861652 [Jd 6d], RIT 3x
        // Total pot 493.72 | Rake 6.00 | Splash Fee 0.20 => distributable 487.52
        // ev.log: col = 487.52, ev = 385.09, diff = -102.43
        let raw = RawParsedHand {
            room: Room::CoinPoker,
            room_hand_id: "184317700198".into(),
            tournament_id: None,
            table_name: "202116".into(),
            game_type: GameType::Nlh,
            format: GameFormat::Cash,
            currency: Currency::Usdt,
            table_max: 6,
            button_seat: 6,
            timestamp_utc: 1_795_582_434,
            sb_units: units_from_f64(1.0),
            bb_units: units_from_f64(2.0),
            ante_units: units_from_f64(0.50),
            straddle_units: 0,
            buyin_cents: 0,
            bounty_pool_cents: 0,
            tournament_level: 0,
            rake_units: units_from_f64(6.0),
            splash_fee_units: units_from_f64(0.20),
            splash_dropped_units: 0,
            jackpot_units: 0,
            cashout_fee_units: 0,
            total_pot_reported: Some(units_from_f64(493.72)),
            is_rit: true,
            is_two_boards: false,
            is_bomb_pot: false,
            buyin_currency: pd_model::Currency::Chips,
            buyin_known: false,
            fixed_short_bb: false,
            seats: vec![
                RawSeat {
                    seat_no: 1,
                    player_name: "f33f8e8b".into(),
                    starting_stack: units_from_f64(200.0),
                    bounty: 0,
                    hole_cards: HoleCards::EMPTY,
                    is_hero: false,
                    is_sitting_out: false,
                    showed_hand: false,
                    mucked_hand: false,
                },
                RawSeat {
                    seat_no: 2,
                    player_name: "e7861652".into(),
                    starting_stack: units_from_f64(343.56),
                    bounty: 0,
                    hole_cards: HoleCards::parse_tokens("Jd 6d"),
                    is_hero: false,
                    is_sitting_out: false,
                    showed_hand: true,
                    mucked_hand: false,
                },
                RawSeat {
                    seat_no: 3,
                    player_name: "ddae3fe4".into(),
                    starting_stack: units_from_f64(383.66),
                    bounty: 0,
                    hole_cards: HoleCards::EMPTY,
                    is_hero: false,
                    is_sitting_out: false,
                    showed_hand: false,
                    mucked_hand: false,
                },
                RawSeat {
                    seat_no: 4,
                    player_name: "7ebc7f0e".into(),
                    starting_stack: units_from_f64(279.88),
                    bounty: 0,
                    hole_cards: HoleCards::EMPTY,
                    is_hero: false,
                    is_sitting_out: false,
                    showed_hand: false,
                    mucked_hand: false,
                },
                RawSeat {
                    seat_no: 5,
                    player_name: "Hero".into(),
                    starting_stack: units_from_f64(212.60),
                    bounty: 0,
                    hole_cards: HoleCards::parse_tokens("Tc Td"),
                    is_hero: true,
                    is_sitting_out: false,
                    showed_hand: true,
                    mucked_hand: false,
                },
                RawSeat {
                    seat_no: 6,
                    player_name: "e37f50d4".into(),
                    starting_stack: units_from_f64(613.83),
                    bounty: 0,
                    hole_cards: HoleCards::EMPTY,
                    is_hero: false,
                    is_sitting_out: false,
                    showed_hand: false,
                    mucked_hand: false,
                },
            ],
            events: vec![
                RawEvent::simple(1, Street::Preflop, ActionKind::PostAnte, units_from_f64(0.50)),
                RawEvent::simple(2, Street::Preflop, ActionKind::PostAnte, units_from_f64(0.50)),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostAnte, units_from_f64(0.50)),
                RawEvent::simple(4, Street::Preflop, ActionKind::PostAnte, units_from_f64(0.50)),
                RawEvent::simple(5, Street::Preflop, ActionKind::PostAnte, units_from_f64(0.50)),
                RawEvent::simple(6, Street::Preflop, ActionKind::PostAnte, units_from_f64(0.50)),
                RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, units_from_f64(1.0)),
                RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, units_from_f64(2.0)),
                RawEvent {
                    actor_seat: 3,
                    street: Street::Preflop,
                    action: ActionKind::Raise,
                    amount: units_from_f64(4.0),
                    is_raise_to: true,
                    is_allin_marked: false,
                    board_idx: 0,
                    time_ms: 0,
                    synthesized: false,
                },
                RawEvent::simple(4, Street::Preflop, ActionKind::Call, units_from_f64(4.0)),
                RawEvent {
                    actor_seat: 5,
                    street: Street::Preflop,
                    action: ActionKind::Raise,
                    amount: units_from_f64(15.88),
                    is_raise_to: true,
                    is_allin_marked: false,
                    board_idx: 0,
                    time_ms: 0,
                    synthesized: false,
                },
                RawEvent::simple(6, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(1, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(2, Street::Preflop, ActionKind::Call, units_from_f64(13.88)),
                RawEvent::simple(3, Street::Preflop, ActionKind::Call, units_from_f64(11.88)),
                RawEvent::simple(4, Street::Preflop, ActionKind::Call, units_from_f64(11.88)),
                // Flop
                RawEvent::simple(2, Street::Flop, ActionKind::Bet, units_from_f64(33.76)),
                RawEvent::simple(3, Street::Flop, ActionKind::Call, units_from_f64(33.76)),
                RawEvent::simple(4, Street::Flop, ActionKind::Fold, 0),
                RawEvent {
                    actor_seat: 5,
                    street: Street::Flop,
                    action: ActionKind::AllIn,
                    amount: units_from_f64(196.22),
                    is_raise_to: false,
                    is_allin_marked: true,
                    board_idx: 0,
                    time_ms: 0,
                    synthesized: false,
                },
                RawEvent::simple(2, Street::Flop, ActionKind::Call, units_from_f64(162.46)),
                RawEvent::simple(3, Street::Flop, ActionKind::Fold, 0),
                RawEvent::simple(5, Street::Showdown, ActionKind::Collect, units_from_f64(162.52)),
                RawEvent::simple(5, Street::Showdown, ActionKind::Collect, units_from_f64(162.50)),
                RawEvent::simple(5, Street::Showdown, ActionKind::Collect, units_from_f64(162.50)),
            ],
            boards: {
                let mut bs = BoardSet::EMPTY;
                bs.set_board(0, &parse_cards("6h 4h 2s 7c Qd"));
                bs.set_board(1, &parse_cards("6h 4h 2s Ad 2h"));
                bs.set_board(2, &parse_cards("6h 4h 2s 4s As"));
                bs
            },
            raw_text: "coinpoker_184317700198".into(),
        };

        let mut hand = canonicalize_and_verify(raw, 184317700198, 1).expect("hand verifies");
        assert_eq!(hand.accounting.imbalance_units, 0);

        let realized = eval_realized_payouts(&hand, &AllinEvConfig::default()).unwrap();
        assert!((units_to_f64(realized[4].round() as i64) - 487.52).abs() < 0.01);

        let res = compute_allin_ev(&mut hand);
        assert!(res.applied);
        assert_eq!(res.method, EvMethod::Exact);
        assert_eq!(res.allin_board_len, 3);
        let hero_ev_col = units_to_f64(res.expected_collected[4]);
        let hero_diff = units_to_f64(hand.players[4].rec.ev_net_units - hand.players[4].rec.net_units);
        assert!((hero_ev_col - 385.09).abs() < 0.01, "expected 385.09, got {hero_ev_col}");
        assert!((hero_diff - (-102.43)).abs() < 0.01, "expected diff -102.43, got {hero_diff}");
    }

    #[test]
    fn multiway_sidepots_dead_money_turn_exact_and_preflop_deterministic_mc() {
        // 4 players: Seat 4 folds on flop after putting in $10 dead money.
        // Seat 1 (short): $50 all-in on turn with [Ah Kh] (flush draw + overcards)
        // Seat 2 (mid):   $150 all-in on turn with [Qc Qd] (set of Queens)
        // Seat 3 (deep):  $150 calls on turn with [9h 8h] (straight + flush draw)
        // Turn board: [Qh 7h 6c 2d] -> River: [3s] (Seat 2 scoops all $360 minus $5 rake = $355)
        let make_hand = |turn_action: bool| {
            let mut events = vec![
                RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, units_from_f64(1.0)),
                RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, units_from_f64(2.0)),
                RawEvent::simple(3, Street::Preflop, ActionKind::Call, units_from_f64(2.0)),
                RawEvent::simple(4, Street::Preflop, ActionKind::Call, units_from_f64(2.0)),
                RawEvent::simple(1, Street::Preflop, ActionKind::Call, units_from_f64(1.0)),
                RawEvent::simple(2, Street::Preflop, ActionKind::Check, 0),
                // Flop: everyone puts $8, Seat 4 folds after putting $8 (total $10 dead)
                RawEvent::simple(1, Street::Flop, ActionKind::Bet, units_from_f64(8.0)),
                RawEvent::simple(2, Street::Flop, ActionKind::Call, units_from_f64(8.0)),
                RawEvent::simple(3, Street::Flop, ActionKind::Call, units_from_f64(8.0)),
                RawEvent::simple(4, Street::Flop, ActionKind::Call, units_from_f64(8.0)),
            ];
            if turn_action {
                events.extend([
                    RawEvent {
                        actor_seat: 1,
                        street: Street::Turn,
                        action: ActionKind::AllIn,
                        amount: units_from_f64(40.0),
                        is_raise_to: false,
                        is_allin_marked: true,
                        board_idx: 0,
                        time_ms: 0,
                        synthesized: false,
                    },
                    RawEvent {
                        actor_seat: 2,
                        street: Street::Turn,
                        action: ActionKind::AllIn,
                        amount: units_from_f64(140.0),
                        is_raise_to: false,
                        is_allin_marked: true,
                        board_idx: 0,
                        time_ms: 0,
                        synthesized: false,
                    },
                    RawEvent::simple(3, Street::Turn, ActionKind::Call, units_from_f64(140.0)),
                    RawEvent::simple(4, Street::Turn, ActionKind::Fold, 0),
                    RawEvent::simple(2, Street::Showdown, ActionKind::Collect, units_from_f64(355.0)),
                ]);
            } else {
                // Preflop 3-way all-in variant
                events.clear();
                events.extend([
                    RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, units_from_f64(1.0)),
                    RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, units_from_f64(2.0)),
                    RawEvent::simple(4, Street::Preflop, ActionKind::Call, units_from_f64(10.0)),
                    RawEvent {
                        actor_seat: 1,
                        street: Street::Preflop,
                        action: ActionKind::AllIn,
                        amount: units_from_f64(49.0),
                        is_raise_to: false,
                        is_allin_marked: true,
                        board_idx: 0,
                        time_ms: 0,
                        synthesized: false,
                    },
                    RawEvent {
                        actor_seat: 2,
                        street: Street::Preflop,
                        action: ActionKind::AllIn,
                        amount: units_from_f64(148.0),
                        is_raise_to: false,
                        is_allin_marked: true,
                        board_idx: 0,
                        time_ms: 0,
                        synthesized: false,
                    },
                    RawEvent::simple(3, Street::Preflop, ActionKind::Call, units_from_f64(150.0)),
                    RawEvent::simple(4, Street::Preflop, ActionKind::Fold, 0),
                    RawEvent::simple(2, Street::Showdown, ActionKind::Collect, units_from_f64(355.0)),
                ]);
            }

            RawParsedHand {
                room: Room::PokerStars,
                room_hand_id: if turn_action { "mw_turn" } else { "mw_pre" }.into(),
                tournament_id: None,
                table_name: "T".into(),
                game_type: GameType::Nlh,
                format: GameFormat::Cash,
                currency: Currency::Usd,
                table_max: 6,
                button_seat: 4,
                timestamp_utc: 1_700_000_000,
                sb_units: units_from_f64(1.0),
                bb_units: units_from_f64(2.0),
                ante_units: 0,
                straddle_units: 0,
                buyin_cents: 0,
                bounty_pool_cents: 0,
                tournament_level: 0,
                rake_units: units_from_f64(5.0),
                splash_fee_units: 0,
                splash_dropped_units: 0,
                jackpot_units: 0,
                cashout_fee_units: 0,
                total_pot_reported: Some(units_from_f64(360.0)),
                is_rit: false,
                is_two_boards: false,
                is_bomb_pot: false,
                buyin_currency: pd_model::Currency::Chips,
            buyin_known: false,
            fixed_short_bb: false,
                seats: vec![
                    RawSeat {
                        seat_no: 1,
                        player_name: "Short".into(),
                        starting_stack: units_from_f64(50.0),
                        bounty: 0,
                        hole_cards: HoleCards::parse_tokens("Ah Kh"),
                        is_hero: true,
                        is_sitting_out: false,
                        showed_hand: true,
                        mucked_hand: false,
                    },
                    RawSeat {
                        seat_no: 2,
                        player_name: "Mid".into(),
                        starting_stack: units_from_f64(150.0),
                        bounty: 0,
                        hole_cards: HoleCards::parse_tokens("Qc Qd"),
                        is_hero: false,
                        is_sitting_out: false,
                        showed_hand: true,
                        mucked_hand: false,
                    },
                    RawSeat {
                        seat_no: 3,
                        player_name: "Deep".into(),
                        starting_stack: units_from_f64(200.0),
                        bounty: 0,
                        hole_cards: HoleCards::parse_tokens("9h 8h"),
                        is_hero: false,
                        is_sitting_out: false,
                        showed_hand: true,
                        mucked_hand: false,
                    },
                    RawSeat {
                        seat_no: 4,
                        player_name: "Folder".into(),
                        starting_stack: units_from_f64(100.0),
                        bounty: 0,
                        hole_cards: HoleCards::EMPTY,
                        is_hero: false,
                        is_sitting_out: false,
                        showed_hand: false,
                        mucked_hand: false,
                    },
                ],
                events,
                boards: {
                    let mut bs = BoardSet::EMPTY;
                    bs.set_board(0, &parse_cards("Qh 7h 6c 2d 3s"));
                    bs
                },
                raw_text: "mw".into(),
            }
        };

        // 1) Turn 3-way sidepots: EXACT
        let mut h_turn = canonicalize_and_verify(make_hand(true), 777, 1).unwrap();
        let res = compute_allin_ev(&mut h_turn);
        assert!(res.applied);
        assert_eq!(res.method, EvMethod::Exact);
        assert_eq!(res.layers.len(), 2);
        // Main pot = 50*3 + 10 dead = 160; Side pot = 100*2 = 200
        assert_eq!(res.layers[0].gross_units, units_from_f64(160.0));
        assert_eq!(res.layers[0].eligible_seats, vec![0, 1, 2]);
        assert_eq!(res.layers[1].gross_units, units_from_f64(200.0));
        assert_eq!(res.layers[1].eligible_seats, vec![1, 2]);
        // Sum of expected_collected across alive seats == 355.0 (within rounding)
        let sum_exp: i64 = res.expected_collected.iter().sum();
        assert!((sum_exp - units_from_f64(355.0)).abs() <= 2);
        // Folder's ev_net == net == -10
        assert_eq!(h_turn.players[3].rec.ev_net_units, units_from_f64(-10.0));

        // 2) Preflop 3-way: deterministic MC with seed = dedup_key -> ZERO drift across hand_uids / reimports!
        let mut h_pre1 = canonicalize_and_verify(make_hand(false), 999_123_456, 1).unwrap();
        let mut h_pre2 = canonicalize_and_verify(make_hand(false), 111, 1).unwrap();
        let exp_seed = h_pre1.hand_rec.dedup_key;
        assert_ne!(exp_seed, 0);
        assert_eq!(exp_seed, h_pre2.hand_rec.dedup_key);
        let r1 = compute_allin_ev(&mut h_pre1);
        let r2 = compute_allin_ev(&mut h_pre2);
        assert!(matches!(r1.method, EvMethod::DeterministicMc { seed, .. } if seed == exp_seed));
        assert_eq!(r1.expected_collected, r2.expected_collected);
        for i in 0..4 {
            assert_eq!(h_pre1.players[i].rec.ev_net_units, h_pre2.players[i].rec.ev_net_units);
        }

        // 3) Configurable rake mode: RakeDeductionMode::None increases distributable by $5
        let mut h_gross = canonicalize_and_verify(make_hand(true), 777, 1).unwrap();
        let r_gross = compute_allin_ev_with_config(
            &mut h_gross,
            &AllinEvConfig {
                rake_mode: RakeDeductionMode::None,
                ..AllinEvConfig::default()
            },
        );
        let sum_gross: i64 = r_gross.expected_collected.iter().sum();
        assert!((sum_gross - units_from_f64(360.0)).abs() <= 2);

        // 4) CoinPoker cash rake schedule helper
        let cp_cfg = AllinEvConfig {
            rake_mode: RakeDeductionMode::coinpoker_cash(6, units_from_f64(2.0)),
            ..AllinEvConfig::default()
        };
        let mut h_cp = canonicalize_and_verify(make_hand(true), 777, 1).unwrap();
        let r_cp = compute_allin_ev_with_config(&mut h_cp, &cp_cfg);
        // 5% of $360 = $18, capped at $6 + $0.20 splash = $6.20 => distributable = $353.80
        let sum_cp: i64 = r_cp.expected_collected.iter().sum();
        assert!((sum_cp - units_from_f64(353.80)).abs() <= 2);
    }

    // ========================================================================
    // 3. PLO4 / PLO5 / PLO6 & ClubGG 2x BOARD Tests
    // ========================================================================

    #[test]
    fn plo_exact_2_hole_3_board_rule_enforced() {
        // Classic Omaha trap: 4 hearts on board [Ah Kh Qh Jh 2c], player holds ONLY ONE heart [Th 9s 8d 7c]
        // In NLH this would be a Royal Flush; in Omaha, must use 2 hole cards -> CANNOT make a flush!
        // Best Omaha hand is Straight A-K-Q-J-T using [Th 9s] + [Ah Kh Qh]? No, T-9 + A-K-Q isn't straight.
        // Using [Th, X] + [Ah Kh Qh] doesn't have J! Using [Th, 9s] + [Kh Qh Jh] -> K-Q-J-T-9 Straight!
        let hole_plo4 = parse_cards("Th 9s 8d 7c");
        let board = parse_cards("Ah Kh Qh Jh 2c");
        let (sc, h2, b3) = eval_omaha_best_combo(&hole_plo4, &board).unwrap();
        assert_eq!(score_category(sc), 4, "must be Straight (4), NOT Flush/SF!");
        let _ = (h2, b3);

        // Board has quads [As Ah Ad Ac 2s], hero holds [Ks Qd Jc Ts 9h] (PLO5):
        // Cannot play 4 board cards! Must use 2 hole + 3 board => Trips Aces (cat 3) or Full House if hero holds a pair!
        let board_quads = parse_cards("As Ah Ad Ac 2s");
        let plo5_unpaired = parse_cards("Ks Qd Jc Ts 9h");
        let plo5_paired = parse_cards("Ks Kd Jc Ts 9h");
        assert_eq!(score_category(eval_omaha_cards(&plo5_unpaired, &board_quads).unwrap()), 3);
        assert_eq!(score_category(eval_omaha_cards(&plo5_paired, &board_quads).unwrap()), 6);

        // PLO6: 6 hole cards, C(6,2)*C(5,3) = 150 combos; verify nut flush vs straight
        let plo6_a = parse_r4s("As 9s 8d 7d 6c 2c");
        let plo6_b = parse_r4s("Ks Qs Jc Td 5h 4h");
        let b_flush = parse_r4s("Ts 5s 2s 9c 8h");
        let sd = plo_board_showdown(&[&plo6_a, &plo6_b], &b_flush).unwrap();
        assert_eq!(score_category(sd.scores[0]), 5); // Ace-high flush
        assert_eq!(score_category(sd.scores[1]), 5); // King-high flush
        assert_eq!(sd.winners, vec![0]);
        assert_eq!(sd.shares, vec![1.0, 0.0]);
    }

    #[test]
    fn clubgg_plo6_two_boards_allin_ev() {
        // ClubGG 2x BOARD PLO6 flop all-in:
        // Seat 1 wins Board 0, Seat 2 wins Board 1 => realized split $100 / $100 (no rake)
        let raw = RawParsedHand {
            room: Room::ClubGG,
            room_hand_id: "1896059340".into(),
            tournament_id: None,
            table_name: "2x BOARD: 80-200".into(),
            game_type: GameType::Plo6,
            format: GameFormat::Cash,
            currency: Currency::Usd,
            table_max: 5,
            button_seat: 3,
            timestamp_utc: 1_793_397_372,
            sb_units: units_from_f64(1.0),
            bb_units: units_from_f64(2.0),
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
            total_pot_reported: Some(units_from_f64(200.0)),
            is_rit: false,
            is_two_boards: true,
            is_bomb_pot: false,
            buyin_currency: pd_model::Currency::Chips,
            buyin_known: false,
            fixed_short_bb: false,
            seats: vec![
                RawSeat {
                    seat_no: 3,
                    player_name: "Rockfish555".into(),
                    starting_stack: units_from_f64(100.0),
                    bounty: 0,
                    hole_cards: HoleCards::parse_tokens("As Ac Th 9h 3s 2h"),
                    is_hero: true,
                    is_sitting_out: false,
                    showed_hand: true,
                    mucked_hand: false,
                },
                RawSeat {
                    seat_no: 4,
                    player_name: "Vernite_dol".into(),
                    starting_stack: units_from_f64(100.0),
                    bounty: 0,
                    hole_cards: HoleCards::parse_tokens("Kd Qd 8s 7h 6c 5c"),
                    is_hero: false,
                    is_sitting_out: false,
                    showed_hand: true,
                    mucked_hand: false,
                },
            ],
            events: vec![
                RawEvent::simple(3, Street::Preflop, ActionKind::PostSb, units_from_f64(1.0)),
                RawEvent::simple(4, Street::Preflop, ActionKind::PostBb, units_from_f64(2.0)),
                RawEvent::simple(3, Street::Preflop, ActionKind::Call, units_from_f64(1.0)),
                RawEvent::simple(4, Street::Preflop, ActionKind::Check, 0),
                // Flop all-in
                RawEvent {
                    actor_seat: 4,
                    street: Street::Flop,
                    action: ActionKind::AllIn,
                    amount: units_from_f64(98.0),
                    is_raise_to: false,
                    is_allin_marked: true,
                    board_idx: 0,
                    time_ms: 0,
                    synthesized: false,
                },
                RawEvent::simple(3, Street::Flop, ActionKind::Call, units_from_f64(98.0)),
                RawEvent::simple(3, Street::Showdown, ActionKind::Collect, units_from_f64(100.0)),
                RawEvent::simple(4, Street::Showdown, ActionKind::Collect, units_from_f64(100.0)),
            ],
            boards: {
                let mut bs = BoardSet::EMPTY;
                // Board 0: Seat 3 has top full house AAA TT!
                bs.set_board(0, &parse_cards("Ts Td Ah 4d 3c"));
                // Board 1: Seat 4 flops top set QQQ!
                bs.set_board(1, &parse_cards("Qs Qh 5s 2d 8c"));
                bs
            },
            raw_text: "clubgg_2x".into(),
        };

        let mut hand = canonicalize_and_verify(raw, 1896059340, 1).unwrap();
        let res = compute_allin_ev(&mut hand);
        assert!(res.applied);
        assert_eq!(res.method, EvMethod::Exact);
        assert_eq!(res.allin_board_len, 3);
        // Verify cross-check with plo_two_board_equity
        let h0 = parse_r4s("As Ac Th 9h 3s 2h");
        let h1 = parse_r4s("Kd Qd 8s 7h 6c 5c");
        let b0 = parse_r4s("Ts Td Ah");
        let b1 = parse_r4s("Qs Qh 5s");
        let eq = plo_two_board_equity(&[&h0, &h1], &b0, &b1, 10_000, 1).unwrap();
        assert!((eq[0] + eq[1] - 1.0).abs() < 1e-9);
        assert!(
            (units_to_f64(res.expected_collected[0]) - eq[0] * 200.0).abs() < 0.01,
            "2x board EV mismatch"
        );
    }

    // ========================================================================
    // 4. HandClass (16 levels + 6 categories) & BoardTexture Bitflags Tests
    // ========================================================================

    #[test]
    fn classify_16_hand_classes_and_6_categories() {
        let flop = parse_cards("Kh 9d 4c");

        let cases: &[(&str, HandClass, PostflopCategory)] = &[
            ("3s 2s", HandClass::Air, PostflopCategory::Air),
            ("As 2s", HandClass::AirOneOver, PostflopCategory::Air),
            ("Ah As", HandClass::Overpair, PostflopCategory::Strong),
            ("3s 3d", HandClass::Underpair, PostflopCategory::Weak),
            ("7s 7d", HandClass::ThirdPair, PostflopCategory::Weak),
            ("4s 2d", HandClass::ThirdPair, PostflopCategory::Weak),
            ("Js Jd", HandClass::SecondPair, PostflopCategory::Medium),
            ("9s 8d", HandClass::SecondPair, PostflopCategory::Medium),
            ("Ks 8d", HandClass::TopPairWeakKicker, PostflopCategory::Medium),
            ("Ks Qd", HandClass::TopPairStrongKicker, PostflopCategory::Strong),
            ("Ks 9s", HandClass::TwoPair, PostflopCategory::Monster),
            ("9s 9c", HandClass::Set, PostflopCategory::Monster),
        ];
        for &(hole_str, exp_cls, exp_cat) in cases {
            let h = parse_cards(hole_str);
            let f = classify_nlh_hand([h[0], h[1]], &flop).unwrap();
            assert_eq!(f.hand_class, exp_cls, "hole={hole_str}");
            assert_eq!(f.category, exp_cat, "hole={hole_str}");
            assert_eq!(unpack_hand_class(f.packed), Some(exp_cls));
            assert_eq!(unpack_postflop_category(f.packed), Some(exp_cat));
        }

        // Draw category: Ah Qh on Kh 8h 2c -> Air + Nut Flush Draw -> PostflopCategory::Draw
        let fd_board = parse_cards("Kh 8h 2c");
        let nfd = parse_cards("Ah Qh");
        let f_nfd = classify_nlh_hand([nfd[0], nfd[1]], &fd_board).unwrap();
        assert_eq!(f_nfd.hand_class, HandClass::AirOneOver);
        assert!(f_nfd.fd && f_nfd.nut_fd);
        assert_eq!(f_nfd.category, PostflopCategory::Draw);
        assert_eq!(unpack_draws(f_nfd.packed), (true, false, false));

        // OESD: Jd Td on 9s 8c 2h -> AirTwoOver + 2 straight ranks (Q, 7) -> Draw
        let oesd_board = parse_cards("9s 8c 2h");
        let oesd = parse_cards("Jd Td");
        let f_oesd = classify_nlh_hand([oesd[0], oesd[1]], &oesd_board).unwrap();
        assert_eq!(f_oesd.hand_class, HandClass::AirTwoOver);
        assert_eq!(f_oesd.straight_ranks, 2);
        assert_eq!(f_oesd.category, PostflopCategory::Draw);
        assert_eq!(unpack_draws(f_oesd.packed), (false, true, false));

        // Trips on paired board: As 9s on Kh Kd 4c -> Air? No, Ks 9s on Kh Kd 4c -> Trips!
        let paired_board = parse_cards("Kh Kd 4c");
        let trips_hand = parse_cards("Ks 9s");
        let f_trips = classify_nlh_hand([trips_hand[0], trips_hand[1]], &paired_board).unwrap();
        assert_eq!(f_trips.hand_class, HandClass::Trips);
        assert_eq!(f_trips.category, PostflopCategory::Monster);

        // Unclassified byte 0 -> None (honest NO_DATA, never confused with Air!)
        assert_eq!(unpack_hand_class(0), None);
        assert_eq!(unpack_postflop_category(0), None);
    }

    #[test]
    fn board_texture_flop_classes_and_enrich_hand() {
        // Monotone flop -> sss
        let mono = parse_cards("As 9s 4s");
        let fc_mono = classify_flop(&[mono[0], mono[1], mono[2]]);
        assert_eq!(fc_mono.flop_class, FlopClass::Monotone);
        assert!(fc_mono.mono && !fc_mono.paired);

        // High paired flop -> BBd P / P high
        let pair_hi = parse_cards("Ks Kd 5c");
        let fc_ph = classify_flop(&[pair_hi[0], pair_hi[1], pair_hi[2]]);
        assert_eq!(fc_ph.flop_class, FlopClass::BbdPaired);
        assert_eq!(fc_ph.rank_pattern, RankPattern::PHigh);

        // Rainbow broadway -> BBB
        let bbb = parse_cards("Kd Qc Js");
        let fc_bbb = classify_flop(&[bbb[0], bbb[1], bbb[2]]);
        assert_eq!(fc_bbb.flop_class, FlopClass::BBB);
        assert_eq!(fc_bbb.connectivity, 3);

        // Full 5-card board texture bits: [9h 7h 2c] [Ah] [Ad]
        // Flop: two-tone, low (<=9), connected? 9-7-2 span 7 -> scattered
        // Turn: Ah -> overcard, completes 3-flush!
        // River: Ad -> pairs board!
        let full_b = parse_cards("9h 7h 2c Ah Ad");
        let bits = compute_board_texture_bits(&full_b);
        assert_ne!(bits & board_bits::HAS_FLOP, 0);
        assert_ne!(bits & board_bits::FLOP_TWO_TONE, 0);
        assert_ne!(bits & board_bits::FLOP_LOW, 0);
        assert_ne!(bits & board_bits::HAS_TURN, 0);
        assert_ne!(bits & board_bits::TURN_OVERCARD, 0);
        assert_ne!(bits & board_bits::TURN_FLUSH_COMPLETE, 0);
        assert_ne!(bits & board_bits::HAS_RIVER, 0);
        assert_ne!(bits & board_bits::RIVER_PAIRS_BOARD, 0);

        // End-to-end enrich_hand
        let raw = RawParsedHand {
            room: Room::PokerStars,
            room_hand_id: "enrich_1".into(),
            tournament_id: None,
            table_name: "T".into(),
            game_type: GameType::Nlh,
            format: GameFormat::Cash,
            currency: Currency::Usd,
            table_max: 6,
            button_seat: 1,
            timestamp_utc: 1_700_000_000,
            sb_units: units_from_f64(0.50),
            bb_units: units_from_f64(1.0),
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
            total_pot_reported: Some(units_from_f64(2.0)),
            is_rit: false,
            is_two_boards: false,
            is_bomb_pot: false,
            buyin_currency: pd_model::Currency::Chips,
            buyin_known: false,
            fixed_short_bb: false,
            seats: vec![
                RawSeat {
                    seat_no: 1,
                    player_name: "Hero".into(),
                    starting_stack: units_from_f64(100.0),
                    bounty: 0,
                    hole_cards: HoleCards::parse_tokens("Kh Qh"),
                    is_hero: true,
                    is_sitting_out: false,
                    showed_hand: true,
                    mucked_hand: false,
                },
                RawSeat {
                    seat_no: 2,
                    player_name: "Villain".into(),
                    starting_stack: units_from_f64(100.0),
                    bounty: 0,
                    hole_cards: HoleCards::parse_tokens("9s 9c"),
                    is_hero: false,
                    is_sitting_out: false,
                    showed_hand: true,
                    mucked_hand: false,
                },
            ],
            events: vec![
                RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, units_from_f64(0.50)),
                RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, units_from_f64(1.0)),
                RawEvent::simple(1, Street::Preflop, ActionKind::Call, units_from_f64(0.50)),
                RawEvent::simple(2, Street::Preflop, ActionKind::Check, 0),
                RawEvent::simple(2, Street::Flop, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Flop, ActionKind::Check, 0),
                RawEvent::simple(2, Street::Turn, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Turn, ActionKind::Check, 0),
                RawEvent::simple(2, Street::River, ActionKind::Check, 0),
                RawEvent::simple(1, Street::River, ActionKind::Check, 0),
                RawEvent::simple(2, Street::Showdown, ActionKind::Collect, units_from_f64(2.0)),
            ],
            boards: {
                let mut bs = BoardSet::EMPTY;
                bs.set_board(0, &full_b);
                bs
            },
            raw_text: "enrich".into(),
        };
        let mut ch = canonicalize_and_verify(raw, 42, 1).unwrap();
        enrich_hand(&mut ch);
        assert_eq!(ch.hand_rec.board_texture_bits, bits);
        // Hero Kh Qh on [9h 7h 2c] (AirTwoOver + FD -> Draw), Turn [Ah] (Flush -> Monster), River [Ad] (Flush -> Monster)
        assert_eq!(unpack_hand_class(ch.players[0].rec.flop_hand_class), Some(HandClass::AirTwoOver));
        assert_eq!(unpack_postflop_category(ch.players[0].rec.flop_hand_class), Some(PostflopCategory::Draw));
        assert_eq!(unpack_hand_class(ch.players[0].rec.turn_hand_class), Some(HandClass::Flush));
        assert_eq!(unpack_hand_class(ch.players[0].rec.river_hand_class), Some(HandClass::Flush));
        // Villain 9s 9c: Flop Set, Turn Set, River FullHousePlus (999AA)
        assert_eq!(unpack_hand_class(ch.players[1].rec.flop_hand_class), Some(HandClass::Set));
        assert_eq!(unpack_hand_class(ch.players[1].rec.turn_hand_class), Some(HandClass::Set));
        assert_eq!(unpack_hand_class(ch.players[1].rec.river_hand_class), Some(HandClass::FullHousePlus));
    }

    #[test]
    fn coinpoker_182570700143_turn_rit2_and_splash_drop_and_plo_classify() {
        // 1) Real CoinPoker #182570700143: Turn RIT 2x
        // Board [Ad 8h Qc Ks] + rivers 8c / 4d, Hero [Js Th] vs Villain [As Ah]
        // Total pot 400.92 | Rake 6.00 | Splash Fee 0.20 => distributable 394.72 (197.36 per run)
        // ev.log: col = 197.36, ev = 305.01, diff = +107.65
        let raw = RawParsedHand {
            room: Room::CoinPoker,
            room_hand_id: "182570700143".into(),
            tournament_id: None,
            table_name: "202116".into(),
            game_type: GameType::Nlh,
            format: GameFormat::Cash,
            currency: Currency::Usdt,
            table_max: 6,
            button_seat: 5,
            timestamp_utc: 1_795_346_653,
            sb_units: units_from_f64(1.0),
            bb_units: units_from_f64(2.0),
            ante_units: units_from_f64(0.50),
            straddle_units: 0,
            buyin_cents: 0,
            bounty_pool_cents: 0,
            tournament_level: 0,
            rake_units: units_from_f64(6.0),
            splash_fee_units: units_from_f64(0.20),
            splash_dropped_units: 0,
            jackpot_units: 0,
            cashout_fee_units: 0,
            total_pot_reported: Some(units_from_f64(400.92)),
            is_rit: true,
            is_two_boards: false,
            is_bomb_pot: false,
            buyin_currency: pd_model::Currency::Chips,
            buyin_known: false,
            fixed_short_bb: false,
            seats: vec![
                RawSeat {
                    seat_no: 1,
                    player_name: "Hero".into(),
                    starting_stack: units_from_f64(328.82),
                    bounty: 0,
                    hole_cards: HoleCards::parse_tokens("Js Th"),
                    is_hero: true,
                    is_sitting_out: false,
                    showed_hand: true,
                    mucked_hand: false,
                },
                RawSeat {
                    seat_no: 2,
                    player_name: "p2".into(),
                    starting_stack: units_from_f64(194.0),
                    bounty: 0,
                    hole_cards: HoleCards::EMPTY,
                    is_hero: false,
                    is_sitting_out: false,
                    showed_hand: false,
                    mucked_hand: false,
                },
                RawSeat {
                    seat_no: 3,
                    player_name: "p3".into(),
                    starting_stack: units_from_f64(200.0),
                    bounty: 0,
                    hole_cards: HoleCards::EMPTY,
                    is_hero: false,
                    is_sitting_out: false,
                    showed_hand: false,
                    mucked_hand: false,
                },
                RawSeat {
                    seat_no: 4,
                    player_name: "p4".into(),
                    starting_stack: units_from_f64(409.26),
                    bounty: 0,
                    hole_cards: HoleCards::EMPTY,
                    is_hero: false,
                    is_sitting_out: false,
                    showed_hand: false,
                    mucked_hand: false,
                },
                RawSeat {
                    seat_no: 5,
                    player_name: "feb6e3cf".into(),
                    starting_stack: units_from_f64(198.96),
                    bounty: 0,
                    hole_cards: HoleCards::parse_tokens("As Ah"),
                    is_hero: false,
                    is_sitting_out: false,
                    showed_hand: true,
                    mucked_hand: false,
                },
                RawSeat {
                    seat_no: 6,
                    player_name: "p6".into(),
                    starting_stack: units_from_f64(277.89),
                    bounty: 0,
                    hole_cards: HoleCards::EMPTY,
                    is_hero: false,
                    is_sitting_out: false,
                    showed_hand: false,
                    mucked_hand: false,
                },
            ],
            events: vec![
                RawEvent::simple(1, Street::Preflop, ActionKind::PostAnte, units_from_f64(0.50)),
                RawEvent::simple(2, Street::Preflop, ActionKind::PostAnte, units_from_f64(0.50)),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostAnte, units_from_f64(0.50)),
                RawEvent::simple(4, Street::Preflop, ActionKind::PostAnte, units_from_f64(0.50)),
                RawEvent::simple(5, Street::Preflop, ActionKind::PostAnte, units_from_f64(0.50)),
                RawEvent::simple(6, Street::Preflop, ActionKind::PostAnte, units_from_f64(0.50)),
                RawEvent::simple(6, Street::Preflop, ActionKind::PostSb, units_from_f64(1.0)),
                RawEvent::simple(1, Street::Preflop, ActionKind::PostBb, units_from_f64(2.0)),
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(4, Street::Preflop, ActionKind::Fold, 0),
                RawEvent {
                    actor_seat: 5,
                    street: Street::Preflop,
                    action: ActionKind::Raise,
                    amount: units_from_f64(6.0),
                    is_raise_to: true,
                    is_allin_marked: false,
                    board_idx: 0,
                    time_ms: 0,
                    synthesized: false,
                },
                RawEvent::simple(6, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(1, Street::Preflop, ActionKind::Call, units_from_f64(4.0)),
                RawEvent::simple(1, Street::Flop, ActionKind::Check, 0),
                RawEvent::simple(5, Street::Flop, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Turn, ActionKind::Check, 0),
                RawEvent::simple(5, Street::Turn, ActionKind::Bet, units_from_f64(6.0)),
                RawEvent {
                    actor_seat: 1,
                    street: Street::Turn,
                    action: ActionKind::Raise,
                    amount: units_from_f64(28.48),
                    is_raise_to: true,
                    is_allin_marked: false,
                    board_idx: 0,
                    time_ms: 0,
                    synthesized: false,
                },
                RawEvent {
                    actor_seat: 5,
                    street: Street::Turn,
                    action: ActionKind::Raise,
                    amount: units_from_f64(60.96),
                    is_raise_to: true,
                    is_allin_marked: false,
                    board_idx: 0,
                    time_ms: 0,
                    synthesized: false,
                },
                RawEvent {
                    actor_seat: 1,
                    street: Street::Turn,
                    action: ActionKind::Raise,
                    amount: units_from_f64(267.84),
                    is_raise_to: true,
                    is_allin_marked: false,
                    board_idx: 0,
                    time_ms: 0,
                    synthesized: false,
                },
                RawEvent {
                    actor_seat: 5,
                    street: Street::Turn,
                    action: ActionKind::AllIn,
                    amount: units_from_f64(131.50),
                    is_raise_to: false,
                    is_allin_marked: true,
                    board_idx: 0,
                    time_ms: 0,
                    synthesized: false,
                },
                RawEvent::simple(1, Street::Turn, ActionKind::UncalledReturn, units_from_f64(75.38)),
                RawEvent::simple(5, Street::Showdown, ActionKind::Collect, units_from_f64(197.36)),
                RawEvent::simple(1, Street::Showdown, ActionKind::Collect, units_from_f64(197.36)),
            ],
            boards: {
                let mut bs = BoardSet::EMPTY;
                bs.set_board(0, &parse_cards("Ad 8h Qc Ks 8c"));
                bs.set_board(1, &parse_cards("Ad 8h Qc Ks 4d"));
                bs
            },
            raw_text: "coinpoker_182570700143".into(),
        };
        let mut h = canonicalize_and_verify(raw, 182570700143, 1).unwrap();
        let res = compute_allin_ev(&mut h);
        assert!(res.applied);
        assert_eq!(res.method, EvMethod::Exact);
        assert_eq!(res.allin_board_len, 4);
        let hero_ev_col = units_to_f64(res.expected_collected[0]);
        let hero_diff = units_to_f64(h.players[0].rec.ev_net_units - h.players[0].rec.net_units);
        assert!((hero_ev_col - 305.01).abs() < 0.01, "expected 305.01, got {hero_ev_col}");
        assert!((hero_diff - 107.65).abs() < 0.01, "expected diff 107.65, got {hero_diff}");

        // 2) SPLASH dropped unraked bonus added to main pot
        let raw_splash = RawParsedHand {
            room: Room::CoinPoker,
            room_hand_id: "splash_allin".into(),
            tournament_id: None,
            table_name: "T".into(),
            game_type: GameType::Nlh,
            format: GameFormat::Cash,
            currency: Currency::Usdt,
            table_max: 6,
            button_seat: 1,
            timestamp_utc: 1_700_000_000,
            sb_units: units_from_f64(1.0),
            bb_units: units_from_f64(2.0),
            ante_units: 0,
            straddle_units: 0,
            buyin_cents: 0,
            bounty_pool_cents: 0,
            tournament_level: 0,
            rake_units: units_from_f64(5.0),
            splash_fee_units: units_from_f64(0.20),
            splash_dropped_units: units_from_f64(20.0),
            jackpot_units: 0,
            cashout_fee_units: 0,
            total_pot_reported: Some(units_from_f64(220.0)),
            is_rit: false,
            is_two_boards: false,
            is_bomb_pot: false,
            buyin_currency: pd_model::Currency::Chips,
            buyin_known: false,
            fixed_short_bb: false,
            seats: vec![
                RawSeat {
                    seat_no: 1,
                    player_name: "A".into(),
                    starting_stack: units_from_f64(100.0),
                    bounty: 0,
                    hole_cards: HoleCards::parse_tokens("Ah As"),
                    is_hero: true,
                    is_sitting_out: false,
                    showed_hand: true,
                    mucked_hand: false,
                },
                RawSeat {
                    seat_no: 2,
                    player_name: "B".into(),
                    starting_stack: units_from_f64(100.0),
                    bounty: 0,
                    hole_cards: HoleCards::parse_tokens("Ac Ad"),
                    is_hero: false,
                    is_sitting_out: false,
                    showed_hand: true,
                    mucked_hand: false,
                },
            ],
            events: vec![
                RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, units_from_f64(1.0)),
                RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, units_from_f64(2.0)),
                RawEvent {
                    actor_seat: 1,
                    street: Street::Preflop,
                    action: ActionKind::AllIn,
                    amount: units_from_f64(99.0),
                    is_raise_to: false,
                    is_allin_marked: true,
                    board_idx: 0,
                    time_ms: 0,
                    synthesized: false,
                },
                RawEvent::simple(2, Street::Preflop, ActionKind::Call, units_from_f64(98.0)),
                // Distributable = (200 - 5.20) + 20.00 = 214.80 (split 107.40 each on AA vs AA)
                RawEvent::simple(1, Street::Showdown, ActionKind::Collect, units_from_f64(107.40)),
                RawEvent::simple(2, Street::Showdown, ActionKind::Collect, units_from_f64(107.40)),
            ],
            boards: {
                let mut bs = BoardSet::EMPTY;
                bs.set_board(0, &parse_cards("2c 7d 9h Jc 4s"));
                bs
            },
            raw_text: "splash".into(),
        };
        let mut hs = canonicalize_and_verify(raw_splash, 555, 1).unwrap();
        let rs = compute_allin_ev(&mut hs);
        assert!(rs.applied);
        // Exact 50/50 AA vs AA on 214.80 => 107.40 each
        assert!((units_to_f64(rs.expected_collected[0]) - 107.40).abs() < 0.01);
        assert!((units_to_f64(rs.expected_collected[1]) - 107.40).abs() < 0.01);

        // 3) PLO5 classification: nut flush draw requires 2 hole cards of suit
        let plo_board = parse_cards("Kh 8h 2c");
        let plo5_nfd = parse_cards("Ah Qh 7d 6s 3c"); // 2 hearts -> Nut FD + AirOneOver -> Draw
        let f_plo_fd = classify_omaha_hand(&plo5_nfd, &plo_board).unwrap();
        assert!(f_plo_fd.fd && f_plo_fd.nut_fd);
        assert_eq!(f_plo_fd.category, PostflopCategory::Draw);

        let plo5_one_heart = parse_cards("Ah Qd 7d 6s 3c"); // only 1 heart -> NOT a flush draw in Omaha!
        let f_plo_no_fd = classify_omaha_hand(&plo5_one_heart, &plo_board).unwrap();
        assert!(!f_plo_no_fd.fd);
        assert_eq!(f_plo_no_fd.category, PostflopCategory::Air);
    }

    #[test]
    fn omaha_classify_strict_two_plus_three_and_edge_traps() {
        // 1) Board trips on Turn [Ks Kd Kc 7h]: Hero MUST use 2 hole cards!
        // As Qs 5d 4c -> best 2+3 uses [Ks Kd Kc] + [As Qs] = KKK AQ (Hero did not contribute to trips -> Air!)
        let b_trips = parse_cards("Ks Kd Kc 7h");
        let h_no_k = parse_cards("As Qs 5d 4c");
        let f_no_k = classify_omaha_hand(&h_no_k, &b_trips).unwrap();
        assert_eq!(f_no_k.hand_class, HandClass::AirOneOver);

        // Kh Qs 5d 4c -> [Kh Qs] + [Ks Kd Kc] = Quads -> FullHousePlus
        let h_quads = parse_cards("Kh Qs 5d 4c");
        assert_eq!(
            classify_omaha_hand(&h_quads, &b_trips).unwrap().hand_class,
            HandClass::FullHousePlus
        );

        // 2s 2c 5d 4h -> [2s 2c] + [Ks Kd Kc] = Full House KKK22 -> FullHousePlus (NOT Underpair!)
        let h_fh_pp = parse_cards("2s 2c 5d 4h");
        assert_eq!(
            classify_omaha_hand(&h_fh_pp, &b_trips).unwrap().hand_class,
            HandClass::FullHousePlus
        );

        // As 7h 5d 2c on [Ks Kd Kc 7s] -> cannot make KKK77 with only 3 board cards (would need 1 hole + 4 board!)
        // Best 2+3 is [Ks Kd Kc] + [As 7h] -> still AirOneOver!
        let b_trips7 = parse_cards("Ks Kd Kc 7s");
        let h_hit7 = parse_cards("As 7h 5d 2c");
        assert_eq!(
            classify_omaha_hand(&h_hit7, &b_trips7).unwrap().hand_class,
            HandClass::AirOneOver
        );

        // 2) Paired board TwoPair consistency: [Ks Kd 7c 4h]
        let b_paired = parse_cards("Ks Kd 7c 4h");
        // [7h 4d] + [Ks Kd 7c] = KK774 (board pair + 7 hit -> SecondPair, NOT TwoPair!)
        let h_74 = parse_cards("7h 4d 3c 2s");
        assert_eq!(
            classify_omaha_hand(&h_74, &b_paired).unwrap().hand_class,
            HandClass::SecondPair
        );
        // [As 7h] + [Ks Kd 7c] = KK77A -> SecondPair, NOT TwoPair!
        let h_a7 = parse_cards("As 7h 4d 2c");
        assert_eq!(
            classify_omaha_hand(&h_a7, &b_paired).unwrap().hand_class,
            HandClass::SecondPair
        );

        // Paired low board [7s 7d Kc] + As Kh 5d 2c -> KK77A -> TopPairStrongKicker
        let b_low_p = parse_cards("7s 7d Kc");
        assert_eq!(
            classify_omaha_hand(&parse_cards("As Kh 5d 2c"), &b_low_p)
                .unwrap()
                .hand_class,
            HandClass::TopPairStrongKicker
        );

        // Pocket Overpair / SecondPair / Underpair on paired flop [Ks Kd 7c]
        let b_kk7 = parse_cards("Ks Kd 7c");
        assert_eq!(
            classify_omaha_hand(&parse_cards("As Ac 5d 4h"), &b_kk7)
                .unwrap()
                .hand_class,
            HandClass::Overpair
        );
        assert_eq!(
            classify_omaha_hand(&parse_cards("Qs Qc 5d 4h"), &b_kk7)
                .unwrap()
                .hand_class,
            HandClass::SecondPair
        );
        assert_eq!(
            classify_omaha_hand(&parse_cards("5s 5c Ah 2d"), &b_kk7)
                .unwrap()
                .hand_class,
            HandClass::Underpair
        );

        // 3) Strict 2+3 Flush & Straight traps:
        // 4-flush board [Qs 9s 4s 2s] with 1 spade in hand -> AirTwoOver (A, K > Q), NOT Flush!
        let b_4flush = parse_cards("Qs 9s 4s 2s");
        let f_1spade = classify_omaha_hand(&parse_cards("As Kh 7c 6d"), &b_4flush).unwrap();
        assert_eq!(f_1spade.hand_class, HandClass::AirTwoOver);
        assert!(f_1spade.nut_blocker);

        // 3-flush flop [Qs 9s 4s] with 1 spade in hand -> NOT fd!
        let f_mono_1c = classify_omaha_hand(&parse_cards("As Kh 7c 6d"), &parse_cards("Qs 9s 4s")).unwrap();
        assert!(!f_mono_1c.fd && !f_mono_1c.nut_fd && !f_mono_1c.bdfd);

        // 4-straight turn [9s 8c 7d 6h] with 1 connector + 22 -> Underpair, NOT Straight!
        let f_4str_1c = classify_omaha_hand(&parse_cards("As 5h 2c 2d"), &parse_cards("9s 8c 7d 6h")).unwrap();
        assert_eq!(f_4str_1c.hand_class, HandClass::Underpair);

        // 3-straight flop [9s 8d 7c] with 1 connector -> 0 straight outs!
        let f_3str_1c = classify_omaha_hand(&parse_cards("Ts 2h 2d 3c"), &parse_cards("9s 8d 7c")).unwrap();
        assert_eq!(f_3str_1c.straight_ranks, 0);

        // 4) Wrap straight draw (Qs Jd Th 7c on 9s 8d 2c -> 5 outs: Q, J, T, 7, 6)
        let f_wrap = classify_omaha_hand(&parse_cards("Qs Jd Th 7c"), &parse_cards("9s 8d 2c")).unwrap();
        assert_eq!(f_wrap.straight_ranks, 5);
        assert_eq!(f_wrap.category, PostflopCategory::Draw);

        // 5) 4-dead-card guard: holding 4 Eights (8s 8h 8d 8c 7s 6d on 9c Tc 2s)
        // Live outs are {6, 7, J} = 3; dead rank 8 MUST NOT be counted as a 4th out!
        let f_dead4 = classify_omaha_hand(&parse_cards("8s 8h 8d 8c 7s 6d"), &parse_cards("9c Tc 2s")).unwrap();
        assert_eq!(f_dead4.straight_ranks, 3);

        // 6) PLO6 cards #5 and #6 make Set + Flush + TopPair
        let f_plo6_set = classify_omaha_hand(&parse_cards("2c 3h 4s 5c Ks Kd"), &parse_cards("Kh 9d 6s")).unwrap();
        assert_eq!(f_plo6_set.hand_class, HandClass::Set);
        let f_plo6_fl = classify_omaha_hand(&parse_cards("2c 3h 4s 5c Ad 9d"), &parse_cards("Kd Td 6d")).unwrap();
        assert_eq!(f_plo6_fl.hand_class, HandClass::Flush);
    }

    #[test]
    fn bb_ante_mtt_allin_does_not_create_uncontested_sidepot() {
        // SB puts 1000 (`PostSb + AllIn 950`), BB posts 100 `PostAnte` + 100 `PostBb` + Calls 900.
        // Total put in: SB = 1000, BB = 1100, dead ante = 100.
        // Both are all-in for the same live bet (1000) -> SINGLE layer gross 2100, eligible [0, 1].
        let raw = RawParsedHand {
            room: Room::PokerStars,
            room_hand_id: "mtt_bb_ante_1".into(),
            tournament_id: Some("999".into()),
            table_name: "T".into(),
            game_type: GameType::Nlh,
            format: GameFormat::Mtt,
            currency: Currency::Chips,
            table_max: 2,
            button_seat: 1,
            timestamp_utc: 1_700_000_000,
            sb_units: units_from_f64(50.0),
            bb_units: units_from_f64(100.0),
            ante_units: units_from_f64(100.0),
            straddle_units: 0,
            buyin_cents: 1000,
            bounty_pool_cents: 0,
            tournament_level: 1,
            rake_units: 0,
            splash_fee_units: 0,
            splash_dropped_units: 0,
            jackpot_units: 0,
            cashout_fee_units: 0,
            total_pot_reported: Some(units_from_f64(2100.0)),
            is_rit: false,
            is_two_boards: false,
            is_bomb_pot: false,
            buyin_currency: pd_model::Currency::Chips,
            buyin_known: false,
            fixed_short_bb: false,
            seats: vec![
                RawSeat {
                    seat_no: 1,
                    player_name: "HeroSB".into(),
                    starting_stack: units_from_f64(1000.0),
                    bounty: 0,
                    hole_cards: HoleCards::parse_tokens("As Ah"),
                    is_hero: true,
                    is_sitting_out: false,
                    showed_hand: true,
                    mucked_hand: false,
                },
                RawSeat {
                    seat_no: 2,
                    player_name: "VillainBB".into(),
                    starting_stack: units_from_f64(1100.0),
                    bounty: 0,
                    hole_cards: HoleCards::parse_tokens("Ac Ad"),
                    is_hero: false,
                    is_sitting_out: false,
                    showed_hand: true,
                    mucked_hand: false,
                },
            ],
            events: vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostAnte, units_from_f64(100.0)),
                RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, units_from_f64(50.0)),
                RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, units_from_f64(100.0)),
                RawEvent {
                    actor_seat: 1,
                    street: Street::Preflop,
                    action: ActionKind::AllIn,
                    amount: units_from_f64(950.0),
                    is_raise_to: false,
                    is_allin_marked: true,
                    board_idx: 0,
                    time_ms: 0,
                    synthesized: false,
                },
                RawEvent::simple(2, Street::Preflop, ActionKind::Call, units_from_f64(900.0)),
                RawEvent::simple(1, Street::Showdown, ActionKind::Collect, units_from_f64(1050.0)),
                RawEvent::simple(2, Street::Showdown, ActionKind::Collect, units_from_f64(1050.0)),
            ],
            boards: {
                let mut bs = BoardSet::EMPTY;
                bs.set_board(0, &parse_cards("2c 7d 9h Js 4c"));
                bs
            },
            raw_text: "mtt_bb_ante".into(),
        };
        let mut hs = canonicalize_and_verify(raw, 42, 1).unwrap();
        let res = compute_allin_ev(&mut hs);
        assert!(res.applied);
        assert_eq!(res.layers.len(), 1, "BB-ante must merge into main pot");
        assert_eq!(res.layers[0].gross_units, units_from_f64(2100.0));
        assert_eq!(res.layers[0].eligible_seats, vec![0, 1]);
        assert!((units_to_f64(res.expected_collected[0]) - 1050.0).abs() < 0.01);
        assert!((units_to_f64(res.expected_collected[1]) - 1050.0).abs() < 0.01);
    }

    #[test]
    fn per_layer_street_closure_multiway_sidepots_and_non_allin_checkdown() {
        let make_base_raw = |id: &str, stacks: [f64; 3], events: Vec<RawEvent>, board: &str| RawParsedHand {
            room: Room::PokerStars,
            room_hand_id: id.into(),
            tournament_id: None,
            table_name: "T".into(),
            game_type: GameType::Nlh,
            format: GameFormat::Cash,
            currency: Currency::Usd,
            table_max: 3,
            button_seat: 1,
            timestamp_utc: 1_700_000_000,
            sb_units: units_from_f64(1.0),
            bb_units: units_from_f64(2.0),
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
            buyin_currency: pd_model::Currency::Chips,
            buyin_known: false,
            fixed_short_bb: false,
            seats: vec![
                RawSeat {
                    seat_no: 1,
                    player_name: "P0".into(),
                    starting_stack: units_from_f64(stacks[0]),
                    bounty: 0,
                    hole_cards: HoleCards::parse_tokens("As Ah"),
                    is_hero: true,
                    is_sitting_out: false,
                    showed_hand: true,
                    mucked_hand: false,
                },
                RawSeat {
                    seat_no: 2,
                    player_name: "P1".into(),
                    starting_stack: units_from_f64(stacks[1]),
                    bounty: 0,
                    hole_cards: HoleCards::parse_tokens("Ks Kh"),
                    is_hero: false,
                    is_sitting_out: false,
                    showed_hand: true,
                    mucked_hand: false,
                },
                RawSeat {
                    seat_no: 3,
                    player_name: "P2".into(),
                    starting_stack: units_from_f64(stacks[2]),
                    bounty: 0,
                    hole_cards: HoleCards::parse_tokens("2c 3d"),
                    is_hero: false,
                    is_sitting_out: false,
                    showed_hand: true,
                    mucked_hand: false,
                },
            ],
            events,
            boards: {
                let mut bs = BoardSet::EMPTY;
                bs.set_board(0, &parse_cards(board));
                bs
            },
            raw_text: id.into(),
        };

        // Scenario (b): 3-way P0 short PF all-in $20; P1 & P2 check Flop/Turn then bet/call $30 on River.
        // Board gives P2 (2c3d) trips on flop/river (Kc ignored -> 2s 2d 9h 7c 4s => P2 wins pot on river).
        // L0 ($60) closed at k=0 (PF EV); L1 ($60) closed at k=5 (realized to P2 = $60).
        let ev_b = vec![
            RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, units_from_f64(1.0)),
            RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, units_from_f64(2.0)),
            RawEvent {
                actor_seat: 1,
                street: Street::Preflop,
                action: ActionKind::AllIn,
                amount: units_from_f64(20.0),
                is_raise_to: false,
                is_allin_marked: true,
                board_idx: 0,
                time_ms: 0,
                synthesized: false,
            },
            RawEvent::simple(2, Street::Preflop, ActionKind::Call, units_from_f64(19.0)),
            RawEvent::simple(3, Street::Preflop, ActionKind::Call, units_from_f64(18.0)),
            RawEvent::simple(2, Street::Flop, ActionKind::Check, 0),
            RawEvent::simple(3, Street::Flop, ActionKind::Check, 0),
            RawEvent::simple(2, Street::Turn, ActionKind::Check, 0),
            RawEvent::simple(3, Street::Turn, ActionKind::Check, 0),
            RawEvent::simple(2, Street::River, ActionKind::Bet, units_from_f64(30.0)),
            RawEvent::simple(3, Street::River, ActionKind::Call, units_from_f64(30.0)),
            RawEvent::simple(3, Street::Showdown, ActionKind::Collect, units_from_f64(120.0)),
        ];
        let mut hb = canonicalize_and_verify(
            make_base_raw("sc_b", [20.0, 200.0, 200.0], ev_b, "2s 2d 9h 7c 4s"),
            101,
            1,
        )
        .unwrap();
        let rb = compute_allin_ev(&mut hb);
        assert!(rb.applied, "L0 PF all-in must still receive EV despite River bet");
        assert_eq!(rb.allin_board_len, 0);
        assert_eq!(rb.layers.len(), 2);
        // P2 (2c3d) gets L1 ($60 realized) + L0 PF share (~$8+) => strictly > $60, while P0 gets ~70% of $60
        assert!(units_to_f64(rb.expected_collected[0]) > 35.0);
        assert!(units_to_f64(rb.expected_collected[2]) > 60.0);
        let sum_b: i64 = rb.expected_collected.iter().sum();
        assert!((sum_b - units_from_f64(120.0)).abs() <= 2);

        // Scenario (c): 3-way P0 short PF all-in $20; P1 & P2 check Flop, then P1 shoves $80 all-in on Turn and P2 calls.
        // L0 ($60) closes at k=0 (PF), L1 ($160) closes at k=4 (Turn EV), method stays Exact? No, L0 is 3-way PF -> DeterministicMc, L1 is Turn Exact!
        let ev_c = vec![
            RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, units_from_f64(1.0)),
            RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, units_from_f64(2.0)),
            RawEvent {
                actor_seat: 1,
                street: Street::Preflop,
                action: ActionKind::AllIn,
                amount: units_from_f64(20.0),
                is_raise_to: false,
                is_allin_marked: true,
                board_idx: 0,
                time_ms: 0,
                synthesized: false,
            },
            RawEvent::simple(2, Street::Preflop, ActionKind::Call, units_from_f64(19.0)),
            RawEvent::simple(3, Street::Preflop, ActionKind::Call, units_from_f64(18.0)),
            RawEvent::simple(2, Street::Flop, ActionKind::Check, 0),
            RawEvent::simple(3, Street::Flop, ActionKind::Check, 0),
            RawEvent {
                actor_seat: 2,
                street: Street::Turn,
                action: ActionKind::AllIn,
                amount: units_from_f64(80.0),
                is_raise_to: false,
                is_allin_marked: true,
                board_idx: 0,
                time_ms: 0,
                synthesized: false,
            },
            RawEvent::simple(3, Street::Turn, ActionKind::Call, units_from_f64(80.0)),
            // River brings 6d giving P2 a 6-high straight to scoop $220 realized, while KK was ~85.7% vs 23o on Turn!
            RawEvent::simple(3, Street::Showdown, ActionKind::Collect, units_from_f64(220.0)),
        ];
        let mut hc = canonicalize_and_verify(
            make_base_raw("sc_c", [20.0, 100.0, 200.0], ev_c, "9s 7d 5c 4s 6d"),
            102,
            1,
        )
        .unwrap();
        let rc = compute_allin_ev(&mut hc);
        assert!(rc.applied);
        assert_eq!(rc.allin_board_len, 0);
        // On Turn [9s 7d 5c 4s], KsKh beats 2c3d on 36/42 rivers of $160 L1 (~$137.14) + ~18% of $60 L0 (~$10.8) => ~$147.9!
        // Realized at river is $0; PF 3-way KK equity would give lower L1 (~82% -> ~$131 + $11 = ~$142). Verify exact Turn+PF blend in (144..152).
        let p1_ev_c = units_to_f64(rc.expected_collected[1]);
        assert!(
            p1_ev_c > 144.0 && p1_ev_c < 152.0,
            "expected Turn L1 + PF L0 EV in (144..152), got {p1_ev_c}"
        );
        let sum_c: i64 = rc.expected_collected.iter().sum();
        assert!((sum_c - units_from_f64(220.0)).abs() <= 2);

        // Scenario (d): P0 short PF all-in $20, P1 & P2 call $20 PF, then P1 bets $10 Flop and P2 folds on Flop -> L0 closes at k=3 (Flop), NOT k=0!
        let ev_d = vec![
            RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, units_from_f64(1.0)),
            RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, units_from_f64(2.0)),
            RawEvent {
                actor_seat: 1,
                street: Street::Preflop,
                action: ActionKind::AllIn,
                amount: units_from_f64(20.0),
                is_raise_to: false,
                is_allin_marked: true,
                board_idx: 0,
                time_ms: 0,
                synthesized: false,
            },
            RawEvent::simple(2, Street::Preflop, ActionKind::Call, units_from_f64(19.0)),
            RawEvent::simple(3, Street::Preflop, ActionKind::Call, units_from_f64(18.0)),
            RawEvent::simple(2, Street::Flop, ActionKind::Bet, units_from_f64(10.0)),
            RawEvent::simple(3, Street::Flop, ActionKind::Fold, 0),
            RawEvent::simple(2, Street::Flop, ActionKind::UncalledReturn, units_from_f64(10.0)),
            RawEvent::simple(2, Street::Showdown, ActionKind::Collect, units_from_f64(60.0)),
        ];
        let mut hd = canonicalize_and_verify(
            make_base_raw("sc_d", [20.0, 200.0, 200.0], ev_d, "Kd Kc 7s 2d 3c"),
            103,
            1,
        )
        .unwrap();
        let rd = compute_allin_ev(&mut hd);
        assert!(rd.applied);
        assert_eq!(rd.allin_board_len, 3, "flop fold must push L0 closure to Flop (k=3)");
        assert_eq!(rd.method, EvMethod::Exact);
        // On Flop [Kd Kc 7s], KK holds quads/trips vs AA -> KK has > 90% of $60
        assert!(units_to_f64(rd.expected_collected[1]) > 54.0);

        // Scenario (e): 3-way deep check-down with NO all-in -> NotAllin (must NOT apply EV!)
        let ev_e = vec![
            RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, units_from_f64(1.0)),
            RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, units_from_f64(2.0)),
            RawEvent::simple(1, Street::Preflop, ActionKind::Call, units_from_f64(2.0)),
            RawEvent::simple(2, Street::Preflop, ActionKind::Call, units_from_f64(1.0)),
            RawEvent::simple(3, Street::Preflop, ActionKind::Check, 0),
            RawEvent::simple(2, Street::Flop, ActionKind::Check, 0),
            RawEvent::simple(3, Street::Flop, ActionKind::Check, 0),
            RawEvent::simple(1, Street::Flop, ActionKind::Check, 0),
            RawEvent::simple(2, Street::Turn, ActionKind::Check, 0),
            RawEvent::simple(3, Street::Turn, ActionKind::Check, 0),
            RawEvent::simple(1, Street::Turn, ActionKind::Check, 0),
            RawEvent::simple(2, Street::River, ActionKind::Check, 0),
            RawEvent::simple(3, Street::River, ActionKind::Check, 0),
            RawEvent::simple(1, Street::River, ActionKind::Check, 0),
            RawEvent::simple(2, Street::Showdown, ActionKind::Collect, units_from_f64(6.0)),
        ];
        let mut he = canonicalize_and_verify(
            make_base_raw("sc_e", [200.0, 200.0, 200.0], ev_e, "Kd Qc 7s 2d 3c"),
            104,
            1,
        )
        .unwrap();
        let re = compute_allin_ev(&mut he);
        assert!(!re.applied);
        assert_eq!(re.method, EvMethod::NotAllin);

        // Scenario (f): Wave 2 NEW-P1 15 — `PostDead` dead blinds stay in main pot without creating
        // unequal-ante caps or distorting all-in layer ceilings.
        let ev_f = vec![
            RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, units_from_f64(1.0)),
            RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, units_from_f64(2.0)),
            RawEvent::simple(3, Street::Preflop, ActionKind::PostDead, units_from_f64(2.0)),
            RawEvent {
                actor_seat: 1,
                street: Street::Preflop,
                action: ActionKind::AllIn,
                amount: units_from_f64(19.0),
                is_raise_to: false,
                is_allin_marked: true,
                board_idx: 0,
                time_ms: 0,
                synthesized: false,
            },
            RawEvent::simple(2, Street::Preflop, ActionKind::Call, units_from_f64(18.0)),
            RawEvent::simple(3, Street::Preflop, ActionKind::Fold, 0),
            RawEvent::simple(1, Street::Showdown, ActionKind::Collect, units_from_f64(42.0)),
        ];
        let mut hf = canonicalize_and_verify(
            make_base_raw("sc_f", [20.0, 200.0, 200.0], ev_f, "Ad Qc 7s 5d 9c"),
            105,
            1,
        )
        .unwrap();
        let rf = compute_allin_ev(&mut hf);
        assert!(rf.applied);
        assert_eq!(rf.layers.len(), 1);
        assert_eq!(rf.layers[0].gross_units, units_from_f64(42.0));
        let sum_f: i64 = rf.expected_collected.iter().sum();
        assert!((sum_f - units_from_f64(42.0)).abs() <= 2);

        // Scenario (g): Wave 2 NEW-P1 15 — conflicting declared `Main pot` fails closed with `EvMethod::ConflictingMainPot`
        let mut hg = hb.clone();
        hg.raw_text = "*** SUMMARY ***\nTotal pot $120.00 | Main pot $5.00. Side pot $115.00.\n".to_string();
        let rg = compute_allin_ev(&mut hg);
        assert!(!rg.applied);
        assert_eq!(rg.method, EvMethod::ConflictingMainPot);
        assert_ne!(hg.hand_rec.flags & hand_flags::ALLIN_EV_CONFLICTING_POT, 0);
        assert_eq!(hg.players[0].rec.ev_net_units, hg.players[0].rec.net_units);

        // Scenario (h): Wave 3 — `Side pot 1 $...` index-skip + layer count/amount mismatch check
        let ev_h = vec![
            RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, units_from_f64(1.0)),
            RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, units_from_f64(2.0)),
            RawEvent {
                actor_seat: 1,
                street: Street::Preflop,
                action: ActionKind::AllIn,
                amount: units_from_f64(19.0),
                is_raise_to: false,
                is_allin_marked: true,
                board_idx: 0,
                time_ms: 0,
                synthesized: false,
            },
            RawEvent::simple(2, Street::Preflop, ActionKind::Call, units_from_f64(18.0)),
            RawEvent {
                actor_seat: 3,
                street: Street::Preflop,
                action: ActionKind::AllIn,
                amount: units_from_f64(50.0),
                is_raise_to: false,
                is_allin_marked: true,
                board_idx: 0,
                time_ms: 0,
                synthesized: false,
            },
            RawEvent::simple(2, Street::Preflop, ActionKind::Call, units_from_f64(30.0)),
            RawEvent::simple(1, Street::Showdown, ActionKind::Collect, units_from_f64(60.0)),
            RawEvent::simple(3, Street::Showdown, ActionKind::Collect, units_from_f64(60.0)),
        ];
        let mut hh = canonicalize_and_verify(
            make_base_raw("sc_h", [20.0, 200.0, 50.0], ev_h, "Ad 2s 2h 7s 9c"),
            106,
            1,
        )
        .unwrap();
        hh.raw_text = "*** SUMMARY ***\nTotal pot $120.00 | Main pot $60.00 | Side pot 1 $60.00\n".to_string();
        let rh_ok = compute_allin_ev(&mut hh);
        assert!(rh_ok.applied, "matching Main=60 + Side 1=60 must apply EV: {:?}", rh_ok.method);
        assert_eq!(hh.hand_rec.flags & hand_flags::ALLIN_EV_CONFLICTING_POT, 0);

        hh.raw_text = "*** SUMMARY ***\nTotal pot $120.00 | Main pot $60.00 | Side pot 1 $30.00 Side pot 2 $30.00\n".to_string();
        let rh_bad = compute_allin_ev(&mut hh);
        assert!(!rh_bad.applied);
        assert_eq!(rh_bad.method, EvMethod::ConflictingMainPot);
        assert_ne!(hh.hand_rec.flags & hand_flags::ALLIN_EV_CONFLICTING_POT, 0);
    }

    #[test]
    fn v5100_wave4_allin_ev_pot_layers_and_conflicting_main_pot() {
        // 1. 1/110/110 unequal individual ante with conflicting Summary `Main pot 21 | Side pot 200`
        let make_mtt = |id: &str, stacks: [f64; 3], events: Vec<RawEvent>, raw_text: String| RawParsedHand {
            room: Room::PokerStars,
            room_hand_id: id.into(),
            tournament_id: Some("88001".to_string()),
            table_name: "MTTAnte".into(),
            game_type: GameType::Nlh,
            format: GameFormat::Mtt,
            currency: Currency::Chips,
            table_max: 3,
            button_seat: 1,
            timestamp_utc: 1_797_100_100,
            sb_units: units_from_f64(50.0),
            bb_units: units_from_f64(100.0),
            ante_units: units_from_f64(10.0),
            straddle_units: 0,
            buyin_cents: 1000,
            bounty_pool_cents: 0,
            tournament_level: 1,
            rake_units: 0,
            splash_fee_units: 0,
            splash_dropped_units: 0,
            jackpot_units: 0,
            cashout_fee_units: 0,
            total_pot_reported: Some(units_from_f64(221.0)),
            is_rit: false,
            is_two_boards: false,
            is_bomb_pot: false,
            buyin_currency: Currency::Usd,
            buyin_known: true,
            fixed_short_bb: false,
            seats: vec![
                RawSeat {
                    seat_no: 1,
                    player_name: "Short".into(),
                    starting_stack: units_from_f64(stacks[0]),
                    bounty: 0,
                    hole_cards: HoleCards::parse_tokens("As Ah"),
                    is_hero: true,
                    is_sitting_out: false,
                    showed_hand: true,
                    mucked_hand: false,
                },
                RawSeat {
                    seat_no: 2,
                    player_name: "DeepA".into(),
                    starting_stack: units_from_f64(stacks[1]),
                    bounty: 0,
                    hole_cards: HoleCards::parse_tokens("Qc Qd"),
                    is_hero: false,
                    is_sitting_out: false,
                    showed_hand: true,
                    mucked_hand: false,
                },
                RawSeat {
                    seat_no: 3,
                    player_name: "DeepB".into(),
                    starting_stack: units_from_f64(stacks[2]),
                    bounty: 0,
                    hole_cards: HoleCards::parse_tokens("Kc Kd"),
                    is_hero: false,
                    is_sitting_out: false,
                    showed_hand: true,
                    mucked_hand: false,
                },
            ],
            events,
            boards: {
                let mut bs = BoardSet::EMPTY;
                bs.set_board(0, &parse_cards("2c 7d 9h Jc 4s"));
                bs
            },
            raw_text,
        };
        let ev_110 = vec![
            RawEvent {
                actor_seat: 1,
                street: Street::Preflop,
                action: ActionKind::PostAnte,
                amount: units_from_f64(1.0),
                is_raise_to: false,
                is_allin_marked: true,
                board_idx: 0,
                time_ms: 0,
                synthesized: false,
            },
            RawEvent::simple(2, Street::Preflop, ActionKind::PostAnte, units_from_f64(10.0)),
            RawEvent::simple(3, Street::Preflop, ActionKind::PostAnte, units_from_f64(10.0)),
            RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, units_from_f64(50.0)),
            RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, units_from_f64(100.0)),
            RawEvent::simple(2, Street::Preflop, ActionKind::Call, units_from_f64(50.0)),
            RawEvent::simple(1, Street::Showdown, ActionKind::Collect, units_from_f64(3.0)),
            RawEvent::simple(3, Street::Showdown, ActionKind::Collect, units_from_f64(218.0)),
        ];
        assert!(
            matches!(
                canonicalize_and_verify(
                    make_mtt(
                        "ante_conflict",
                        [1.0, 110.0, 110.0],
                        ev_110.clone(),
                        "*** SUMMARY ***\nTotal pot 221 | Main pot 21 | Side pot 200 | Rake 0\n"
                            .to_string(),
                    ),
                    201,
                    1,
                ),
                Err(pd_model::QuarantineReason::ChipImbalance { .. })
            ),
            "mismatched declared Main pot 21 / Side pot 200 must quarantine at canonicalization"
        );

        // Matching Summary `Main pot 3 | Side pot 218` succeeds and caps Short's equity at <= 3 chips
        let mut h_ok = canonicalize_and_verify(
            make_mtt(
                "ante_ok",
                [1.0, 110.0, 110.0],
                ev_110,
                "*** SUMMARY ***\nTotal pot 221 | Main pot 3 | Side pot 218 | Rake 0\n".to_string(),
            ),
            202,
            1,
        )
        .unwrap();
        let mut h_bad = h_ok.clone();
        h_bad.raw_text =
            "*** SUMMARY ***\nTotal pot 221 | Main pot 21 | Side pot 200 | Rake 0\n".to_string();
        let r_bad = compute_allin_ev(&mut h_bad);
        assert!(!r_bad.applied);
        assert_eq!(r_bad.method, EvMethod::ConflictingMainPot);
        assert_ne!(h_bad.hand_rec.flags & hand_flags::ALLIN_EV_CONFLICTING_POT, 0);
        assert_eq!(h_bad.players[0].rec.ev_net_units, h_bad.players[0].rec.net_units);
        let r_ok = compute_allin_ev(&mut h_ok);
        assert!(r_ok.applied);
        assert!(r_ok.expected_collected[0] <= units_from_f64(3.0));

        // 2. Zero-fee hand gets exact 0 layer tolerance (45.01 + 49.99 vs Main 45 + Side 50 -> ConflictingMainPot)
        let mut h_zero_fee = h_ok.clone();
        h_zero_fee.raw_text = "*** SUMMARY ***\nTotal pot 221 | Main pot 3.05 | Side pot 217.95 | Rake 0\n".to_string();
        let r_zf = compute_allin_ev(&mut h_zero_fee);
        assert!(!r_zf.applied);
        assert_eq!(r_zf.method, EvMethod::ConflictingMainPot);

        // 3. After-Rake & reversed Side pot 2 | Side pot 1 parsed accurately; dup/gap/Main ??? rejected
        let mut h_rev = h_ok.clone();
        h_rev.raw_text = "*** SUMMARY ***\nTotal pot 221 | Main pot 3 | Rake 0 | Side pot 1 218\n".to_string();
        assert!(compute_allin_ev(&mut h_rev).applied);
        let mut h_bad_main = h_ok.clone();
        h_bad_main.raw_text = "*** SUMMARY ***\nTotal pot 221 | Main pot ??? | Side pot 218 | Rake 0\n".to_string();
        assert_eq!(compute_allin_ev(&mut h_bad_main).method, EvMethod::ConflictingMainPot);

        // 4. HU GGPoker all-in-on-ante 686/900 keeps single 1586 main pot and computes exact All-in EV
        let ev_hu_ante = vec![
            RawEvent {
                actor_seat: 1,
                street: Street::Preflop,
                action: ActionKind::PostAnte,
                amount: units_from_f64(686.0),
                is_raise_to: false,
                is_allin_marked: true,
                board_idx: 0,
                time_ms: 0,
                synthesized: false,
            },
            RawEvent::simple(2, Street::Preflop, ActionKind::PostAnte, units_from_f64(900.0)),
            RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, units_from_f64(1000.0)),
            RawEvent::simple(2, Street::Preflop, ActionKind::UncalledReturn, units_from_f64(1000.0)),
            RawEvent::simple(1, Street::Showdown, ActionKind::Collect, units_from_f64(1586.0)),
        ];
        let mut hu_raw = make_mtt(
            "gg_hu_ante",
            [686.0, 5000.0, 1.0],
            ev_hu_ante,
            "*** SUMMARY ***\nTotal pot 1586 | Rake 0\n".to_string(),
        );
        hu_raw.bb_units = units_from_f64(1000.0);
        hu_raw.ante_units = units_from_f64(900.0);
        hu_raw.seats.pop();
        hu_raw.table_max = 2;
        let mut ch_hu = canonicalize_and_verify(hu_raw, 203, 1).unwrap();
        let r_hu = compute_allin_ev(&mut ch_hu);
        assert!(r_hu.applied, "HU 686/900 all-in-on-ante must apply EV: {:?}", r_hu.method);
        assert_eq!(r_hu.layers.len(), 1);
        assert_eq!(r_hu.layers[0].gross_units, units_from_f64(1586.0));
    }

    #[test]
    fn r8_p1_04_declared_net_layers_match_with_and_without_raw_text() {
        // 4 seats: Dead ($100 folds), Short ($100 all-in), DeepA ($250 all-in), DeepB ($250 call).
        // Gross layers: Main $400 (Short, DeepA, DeepB + dead $100), Side $300 (DeepA, DeepB).
        // Rake = $10; Summary declares net Main $392 | Side $298 (distinct from proportional $394 / $296!).
        let u = units_from_f64(1.0);
        let mut bs = BoardSet::EMPTY;
        bs.set_board(0, &parse_cards("2c 7d 9h Js 4s"));
        let raw_events = vec![
            RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, 50 * u),
            RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, 100 * u),
            RawEvent {
                actor_seat: 3,
                street: Street::Preflop,
                action: ActionKind::AllIn,
                amount: 100 * u,
                is_raise_to: false,
                is_allin_marked: true,
                board_idx: 0,
                time_ms: 0,
                synthesized: false,
            },
            RawEvent::simple(4, Street::Preflop, ActionKind::Call, 100 * u),
            RawEvent::simple(1, Street::Preflop, ActionKind::Call, 50 * u),
            RawEvent::simple(2, Street::Preflop, ActionKind::Check, 0),
            RawEvent::simple(1, Street::Flop, ActionKind::Check, 0),
            RawEvent {
                actor_seat: 2,
                street: Street::Flop,
                action: ActionKind::AllIn,
                amount: 150 * u,
                is_raise_to: false,
                is_allin_marked: true,
                board_idx: 0,
                time_ms: 0,
                synthesized: false,
            },
            RawEvent::simple(4, Street::Flop, ActionKind::Call, 150 * u),
            RawEvent::simple(1, Street::Flop, ActionKind::Fold, 0),
            RawEvent::simple(3, Street::Showdown, ActionKind::Collect, 392 * u),
            RawEvent::simple(2, Street::Showdown, ActionKind::Collect, 298 * u),
        ];
        let raw_summary = "*** SUMMARY ***\nTotal pot $700.00 | Main pot $392.00 | Side pot $298.00 | Rake $10.00\n".to_string();
        let make_raw = |rt: String| RawParsedHand {
            room: Room::PokerStars,
            room_hand_id: "r8_p104".to_string(),
            tournament_id: None,
            table_name: "DeclNetT".to_string(),
            game_type: GameType::Nlh,
            format: GameFormat::Cash,
            currency: Currency::Usd,
            table_max: 6,
            button_seat: 3,
            timestamp_utc: 1_797_200_100,
            sb_units: 50 * u,
            bb_units: 100 * u,
            ante_units: 0,
            straddle_units: 0,
            buyin_cents: 0,
            bounty_pool_cents: 0,
            buyin_currency: Currency::Usd,
            buyin_known: false,
            tournament_level: 0,
            rake_units: 10 * u,
            splash_fee_units: 0,
            splash_dropped_units: 0,
            jackpot_units: 0,
            cashout_fee_units: 0,
            total_pot_reported: Some(700 * u),
            is_rit: false,
            is_two_boards: false,
            is_bomb_pot: false,
            fixed_short_bb: false,
            seats: vec![
                RawSeat {
                    seat_no: 1,
                    player_name: "Dead".to_string(),
                    starting_stack: 500 * u,
                    bounty: 0,
                    hole_cards: HoleCards::EMPTY,
                    is_hero: false,
                    is_sitting_out: false,
                    showed_hand: false,
                    mucked_hand: false,
                },
                RawSeat {
                    seat_no: 2,
                    player_name: "DeepA".to_string(),
                    starting_stack: 250 * u,
                    bounty: 0,
                    hole_cards: HoleCards::parse_tokens("Kh Kd"),
                    is_hero: false,
                    is_sitting_out: false,
                    showed_hand: true,
                    mucked_hand: false,
                },
                RawSeat {
                    seat_no: 3,
                    player_name: "Short".to_string(),
                    starting_stack: 100 * u,
                    bounty: 0,
                    hole_cards: HoleCards::parse_tokens("As Ac"),
                    is_hero: true,
                    is_sitting_out: false,
                    showed_hand: true,
                    mucked_hand: false,
                },
                RawSeat {
                    seat_no: 4,
                    player_name: "DeepB".to_string(),
                    starting_stack: 250 * u,
                    bounty: 0,
                    hole_cards: HoleCards::parse_tokens("Qh Qd"),
                    is_hero: false,
                    is_sitting_out: false,
                    showed_hand: true,
                    mucked_hand: false,
                },
            ],
            events: raw_events.clone(),
            boards: bs.clone(),
            raw_text: rt,
        };

        let mut h_raw = canonicalize_and_verify(make_raw(raw_summary), 801, 1).unwrap();
        assert_eq!(h_raw.accounting.declared_net_layers, vec![392 * u, 298 * u]);
        let r_raw = compute_allin_ev(&mut h_raw);
        assert!(r_raw.applied);
        assert_ne!(h_raw.hand_rec.flags & hand_flags::HAS_ALLIN_EQUITY, 0);

        let mut h_rawless_decl = canonicalize_and_verify(make_raw(String::new()), 801, 1).unwrap();
        assert!(h_rawless_decl.accounting.declared_net_layers.is_empty());
        h_rawless_decl.accounting.declared_net_layers = vec![392 * u, 298 * u];
        let r_rawless = compute_allin_ev(&mut h_rawless_decl);
        assert!(r_rawless.applied);
        assert_ne!(h_rawless_decl.hand_rec.flags & hand_flags::HAS_ALLIN_EQUITY, 0);

        let mut h_prop_fallback = canonicalize_and_verify(make_raw(String::new()), 801, 1).unwrap();
        let r_prop = compute_allin_ev(&mut h_prop_fallback);
        assert!(r_prop.applied);

        for i in 0..h_raw.players.len() {
            assert_eq!(
                h_raw.players[i].rec.ev_net_units,
                h_rawless_decl.players[i].rec.ev_net_units,
                "R7-P1-04 rawless declared_net_layers EV must match raw_text EV for seat idx {i}"
            );
        }
        assert_ne!(
            h_raw.players[2].rec.ev_net_units,
            h_prop_fallback.players[2].rec.ev_net_units,
            "R7-P1-04 declared 392/298 EV must strictly differ from proportional 394/296 fallback"
        );
    }

    #[test]
    fn r8_p1_01_03_partial_and_missing_main_ev_parity_plus_single_layer() {
        let u = units_from_f64(1.0);
        let mut bs = BoardSet::EMPTY;
        bs.set_board(0, &parse_cards("2c 7d 9h Js 4s"));

        // 1) Missing Main pot + Side pot $298 (distinct from proportional $296) -> raw & rawless EV match
        let raw_events = vec![
            RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, 50 * u),
            RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, 100 * u),
            RawEvent {
                actor_seat: 3,
                street: Street::Preflop,
                action: ActionKind::AllIn,
                amount: 100 * u,
                is_raise_to: false,
                is_allin_marked: true,
                board_idx: 0,
                time_ms: 0,
                synthesized: false,
            },
            RawEvent::simple(4, Street::Preflop, ActionKind::Call, 100 * u),
            RawEvent::simple(1, Street::Preflop, ActionKind::Call, 50 * u),
            RawEvent::simple(2, Street::Preflop, ActionKind::Check, 0),
            RawEvent::simple(1, Street::Flop, ActionKind::Check, 0),
            RawEvent {
                actor_seat: 2,
                street: Street::Flop,
                action: ActionKind::AllIn,
                amount: 150 * u,
                is_raise_to: false,
                is_allin_marked: true,
                board_idx: 0,
                time_ms: 0,
                synthesized: false,
            },
            RawEvent::simple(4, Street::Flop, ActionKind::Call, 150 * u),
            RawEvent::simple(1, Street::Flop, ActionKind::Fold, 0),
            RawEvent::simple(3, Street::Showdown, ActionKind::Collect, 392 * u),
            RawEvent::simple(2, Street::Showdown, ActionKind::Collect, 298 * u),
        ];
        let seats4 = vec![
            RawSeat {
                seat_no: 1,
                player_name: "Dead".into(),
                starting_stack: 500 * u,
                bounty: 0,
                hole_cards: HoleCards::EMPTY,
                is_hero: false,
                is_sitting_out: false,
                showed_hand: false,
                mucked_hand: false,
            },
            RawSeat {
                seat_no: 2,
                player_name: "DeepA".into(),
                starting_stack: 250 * u,
                bounty: 0,
                hole_cards: HoleCards::parse_tokens("Kh Kd"),
                is_hero: false,
                is_sitting_out: false,
                showed_hand: true,
                mucked_hand: false,
            },
            RawSeat {
                seat_no: 3,
                player_name: "Short".into(),
                starting_stack: 100 * u,
                bounty: 0,
                hole_cards: HoleCards::parse_tokens("As Ac"),
                is_hero: true,
                is_sitting_out: false,
                showed_hand: true,
                mucked_hand: false,
            },
            RawSeat {
                seat_no: 4,
                player_name: "DeepB".into(),
                starting_stack: 250 * u,
                bounty: 0,
                hole_cards: HoleCards::parse_tokens("Qh Qd"),
                is_hero: false,
                is_sitting_out: false,
                showed_hand: true,
                mucked_hand: false,
            },
        ];
        let make_4 = |rt: String, rake_u: pd_model::Units, evs: Vec<RawEvent>, st: Vec<RawSeat>| RawParsedHand {
            room: Room::PokerStars,
            room_hand_id: "r8_p101".into(),
            tournament_id: None,
            table_name: "PartialNetT".into(),
            game_type: GameType::Nlh,
            format: GameFormat::Cash,
            currency: Currency::Usd,
            table_max: 6,
            button_seat: 3,
            timestamp_utc: 1_797_200_200,
            sb_units: 50 * u,
            bb_units: 100 * u,
            ante_units: 0,
            straddle_units: 0,
            buyin_cents: 0,
            bounty_pool_cents: 0,
            buyin_currency: Currency::Usd,
            buyin_known: false,
            tournament_level: 0,
            rake_units: rake_u,
            splash_fee_units: 0,
            splash_dropped_units: 0,
            jackpot_units: 0,
            cashout_fee_units: 0,
            total_pot_reported: Some(700 * u),
            is_rit: false,
            is_two_boards: false,
            is_bomb_pot: false,
            fixed_short_bb: false,
            seats: st,
            events: evs,
            boards: bs.clone(),
            raw_text: rt,
        };
        let mut h_miss_raw = canonicalize_and_verify(
            make_4(
                "*** SUMMARY ***\nTotal pot $700.00 Side pot $298.00 | Rake $10.00\n".into(),
                10 * u,
                raw_events,
                seats4,
            ),
            810,
            1,
        )
        .unwrap();
        assert_eq!(h_miss_raw.accounting.declared_net_layers, vec![392 * u, 298 * u]);
        let mut h_miss_rawless = h_miss_raw.clone();
        h_miss_rawless.raw_text.clear();
        assert!(compute_allin_ev(&mut h_miss_raw).applied);
        assert!(compute_allin_ev(&mut h_miss_rawless).applied);
        for i in 0..h_miss_raw.players.len() {
            assert_eq!(
                h_miss_raw.players[i].rec.ev_net_units,
                h_miss_rawless.players[i].rec.ev_net_units,
                "missing-main Net raw vs rawless EV parity at seat {i}"
            );
        }

        // 2) 3-layer PartialNet (`Main $392` on [400, 450, 300], rake $30 -> [392, 437, 291])
        let ev3 = vec![
            RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, 50 * u),
            RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, 100 * u),
            RawEvent {
                actor_seat: 3,
                street: Street::Preflop,
                action: ActionKind::AllIn,
                amount: 400 * u,
                is_raise_to: false,
                is_allin_marked: true,
                board_idx: 0,
                time_ms: 0,
                synthesized: false,
            },
            RawEvent::simple(4, Street::Preflop, ActionKind::Call, 400 * u),
            RawEvent {
                actor_seat: 1,
                street: Street::Preflop,
                action: ActionKind::AllIn,
                amount: 50 * u,
                is_raise_to: false,
                is_allin_marked: true,
                board_idx: 0,
                time_ms: 0,
                synthesized: false,
            },
            RawEvent {
                actor_seat: 2,
                street: Street::Preflop,
                action: ActionKind::AllIn,
                amount: 150 * u,
                is_raise_to: false,
                is_allin_marked: true,
                board_idx: 0,
                time_ms: 0,
                synthesized: false,
            },
            RawEvent::simple(1, Street::Showdown, ActionKind::Collect, 392 * u),
            RawEvent::simple(2, Street::Showdown, ActionKind::Collect, 4_368_000),
            RawEvent::simple(3, Street::Showdown, ActionKind::Collect, 2_912_000),
        ];
        let st3 = vec![
            RawSeat {
                seat_no: 1,
                player_name: "P1".into(),
                starting_stack: 100 * u,
                bounty: 0,
                hole_cards: HoleCards::parse_tokens("As Ac"),
                is_hero: true,
                is_sitting_out: false,
                showed_hand: true,
                mucked_hand: false,
            },
            RawSeat {
                seat_no: 2,
                player_name: "P2".into(),
                starting_stack: 250 * u,
                bounty: 0,
                hole_cards: HoleCards::parse_tokens("Ks Kd"),
                is_hero: false,
                is_sitting_out: false,
                showed_hand: true,
                mucked_hand: false,
            },
            RawSeat {
                seat_no: 3,
                player_name: "P3".into(),
                starting_stack: 400 * u,
                bounty: 0,
                hole_cards: HoleCards::parse_tokens("Qs Qd"),
                is_hero: false,
                is_sitting_out: false,
                showed_hand: true,
                mucked_hand: false,
            },
            RawSeat {
                seat_no: 4,
                player_name: "P4".into(),
                starting_stack: 400 * u,
                bounty: 0,
                hole_cards: HoleCards::parse_tokens("Tc Th"),
                is_hero: false,
                is_sitting_out: false,
                showed_hand: true,
                mucked_hand: false,
            },
        ];
        let mut h3_raw_req = make_4(
            "*** SUMMARY ***\nTotal pot $1150.00 Main pot $392.00 | Rake $30.00\n".into(),
            30 * u,
            ev3,
            st3,
        );
        h3_raw_req.total_pot_reported = Some(1150 * u);
        let mut h3_raw = canonicalize_and_verify(h3_raw_req, 811, 1).unwrap();
        assert_eq!(
            h3_raw.accounting.declared_net_layers,
            vec![392 * u, 4_368_000, 2_912_000]
        );
        let mut h3_rawless = h3_raw.clone();
        h3_rawless.raw_text.clear();
        assert!(compute_allin_ev(&mut h3_raw).applied);
        assert!(compute_allin_ev(&mut h3_rawless).applied);
        for i in 0..h3_raw.players.len() {
            assert_eq!(
                h3_raw.players[i].rec.ev_net_units,
                h3_rawless.players[i].rec.ev_net_units,
                "3-layer PartialNet raw vs rawless EV parity at seat {i}"
            );
        }

        // 3) Single-layer $3.89 on $4.00 pot / $0.10 rake -> ConflictingMainPot
        let r_ev = vec![
            RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, 10_000),
            RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, 20_000),
            RawEvent {
                actor_seat: 1,
                street: Street::Preflop,
                action: ActionKind::Call,
                amount: 10_000,
                is_raise_to: false,
                is_allin_marked: true,
                board_idx: 0,
                time_ms: 0,
                synthesized: false,
            },
            RawEvent::simple(1, Street::Showdown, ActionKind::Collect, 39_000),
        ];
        let r_st = vec![
            RawSeat {
                seat_no: 1,
                player_name: "H1".into(),
                starting_stack: 20_000,
                bounty: 0,
                hole_cards: HoleCards::parse_tokens("As Ac"),
                is_hero: true,
                is_sitting_out: false,
                showed_hand: true,
                mucked_hand: false,
            },
            RawSeat {
                seat_no: 2,
                player_name: "V2".into(),
                starting_stack: 20_000,
                bounty: 0,
                hole_cards: HoleCards::parse_tokens("Qc Qd"),
                is_hero: false,
                is_sitting_out: false,
                showed_hand: true,
                mucked_hand: false,
            },
        ];
        let mut single_ok = make_4(
            "*** SUMMARY ***\nTotal pot $4.00 Main pot $3.90 | Rake $0.10\n".into(),
            1_000,
            r_ev,
            r_st,
        );
        single_ok.total_pot_reported = Some(40_000);
        let mut h_389 = canonicalize_and_verify(single_ok, 812, 1).unwrap();
        h_389.raw_text = "*** SUMMARY ***\nTotal pot $4.00 Main pot $3.89 | Rake $0.10\n".into();
        let res_389 = compute_allin_ev(&mut h_389);
        assert_eq!(res_389.method, EvMethod::ConflictingMainPot);
    }

    #[test]
    fn r8_p2_04_eleven_way_too_many_players_vs_not_allin() {
        let hole_strs = [
            "2s 3s", "2h 3h", "2d 3d", "4c 5c", "4h 5h", "4d 5d", "6c 6s", "6h 6d", "7c 7s",
            "8c 8s", "As Ac",
        ];
        let u = units_from_f64(1.0);
        let mut bs = BoardSet::EMPTY;
        bs.set_board(0, &parse_cards("Ad Kc Qh Jd 9c"));

        let build_11 = |short_11th_allin: bool| {
            let mut seats = Vec::with_capacity(11);
            let mut events = Vec::new();
            for (i, hc) in hole_strs.iter().enumerate() {
                let s = (i + 1) as u8;
                let st_stack = if short_11th_allin && i == 10 { 5 * u } else { 100 * u };
                seats.push(RawSeat {
                    seat_no: s,
                    player_name: format!("P{s}"),
                    starting_stack: st_stack,
                    bounty: 0,
                    hole_cards: HoleCards::parse_tokens(hc),
                    is_hero: i == 0,
                    is_sitting_out: false,
                    showed_hand: true,
                    mucked_hand: false,
                });
            }
            events.push(RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, 5 * u));
            events.push(RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, 10 * u));
            for i in 2..11 {
                let s = (i + 1) as u8;
                if short_11th_allin && i == 10 {
                    events.push(RawEvent {
                        actor_seat: s,
                        street: Street::Preflop,
                        action: ActionKind::AllIn,
                        amount: 5 * u,
                        is_raise_to: false,
                        is_allin_marked: true,
                        board_idx: 0,
                        time_ms: 0,
                        synthesized: false,
                    });
                } else {
                    events.push(RawEvent::simple(s, Street::Preflop, ActionKind::Call, 10 * u));
                }
            }
            events.push(RawEvent::simple(1, Street::Preflop, ActionKind::Call, 5 * u));
            events.push(RawEvent::simple(2, Street::Preflop, ActionKind::Check, 0));
            let active_post = if short_11th_allin { 10 } else { 11 };
            for st in [Street::Flop, Street::Turn, Street::River] {
                for i in 0..active_post {
                    events.push(RawEvent::simple((i + 1) as u8, st, ActionKind::Check, 0));
                }
            }
            if short_11th_allin {
                events.push(RawEvent::simple(11, Street::Showdown, ActionKind::Collect, 55 * u));
                events.push(RawEvent::simple(10, Street::Showdown, ActionKind::Collect, 50 * u));
            } else {
                events.push(RawEvent::simple(11, Street::Showdown, ActionKind::Collect, 110 * u));
            }
            RawParsedHand {
                room: Room::PokerStars,
                room_hand_id: if short_11th_allin { "11way_ai" } else { "11way_chk" }.into(),
                tournament_id: None,
                table_name: "11Max".into(),
                game_type: GameType::Nlh,
                format: GameFormat::Cash,
                currency: Currency::Usd,
                table_max: 11,
                button_seat: 11,
                timestamp_utc: 1_797_200_300,
                sb_units: 5 * u,
                bb_units: 10 * u,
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
                total_pot_reported: Some(if short_11th_allin { 105 * u } else { 110 * u }),
                is_rit: false,
                is_two_boards: false,
                is_bomb_pot: false,
                fixed_short_bb: false,
                seats,
                events,
                boards: bs.clone(),
                raw_text: String::new(),
            }
        };

        let mut h_non_allin = canonicalize_and_verify(build_11(false), 820, 1).unwrap();
        let res_non = compute_allin_ev(&mut h_non_allin);
        assert!(!res_non.applied);
        assert_eq!(res_non.method, EvMethod::NotAllin);
        assert_eq!(res_non.n_alive, 11);
        assert_eq!(
            h_non_allin.hand_rec.flags & hand_flags::ALLIN_EV_TOO_MANY_PLAYERS,
            0
        );

        let mut h_allin = canonicalize_and_verify(build_11(true), 821, 1).unwrap();
        let res_allin = compute_allin_ev(&mut h_allin);
        assert!(!res_allin.applied);
        assert_eq!(res_allin.method, EvMethod::TooManyPlayers);
        assert_eq!(res_allin.n_alive, 11);
        assert_ne!(
            h_allin.hand_rec.flags & hand_flags::ALLIN_EV_TOO_MANY_PLAYERS,
            0,
            "R9-P2-01: compute_allin_ev_in_place must set ALLIN_EV_TOO_MANY_PLAYERS"
        );
    }

    #[test]
    fn r9_p1_04_and_r9_p2_01_partial_net_parity_and_flag_reset() {
        let u = units_from_f64(1.0);
        let mut bs = BoardSet::EMPTY;
        bs.set_board(0, &parse_cards("2c 7d 9h Js 4s"));
        let raw_txt = "S1: collected $55.00 from main pot\n\
                       S2: collected $135.00 from side pot\n\
                       *** SUMMARY ***\n\
                       Total pot $200.00 | Main pot $55.00 | Rake $10.00\n";
        let raw = RawParsedHand {
            room: Room::PokerStars,
            room_hand_id: "r9_p1_04_partial".into(),
            tournament_id: None,
            table_name: "PartNet".into(),
            game_type: GameType::Nlh,
            format: GameFormat::Cash,
            currency: Currency::Usd,
            table_max: 6,
            button_seat: 1,
            timestamp_utc: 1_797_200_400,
            sb_units: u,
            bb_units: 2 * u,
            ante_units: 0,
            straddle_units: 0,
            buyin_cents: 0,
            bounty_pool_cents: 0,
            buyin_currency: Currency::Usd,
            buyin_known: false,
            tournament_level: 0,
            rake_units: 10 * u,
            splash_fee_units: 0,
            splash_dropped_units: 0,
            jackpot_units: 0,
            cashout_fee_units: 0,
            total_pot_reported: Some(200 * u),
            is_rit: false,
            is_two_boards: false,
            is_bomb_pot: false,
            fixed_short_bb: false,
            seats: vec![
                RawSeat {
                    seat_no: 1,
                    player_name: "S1".into(),
                    starting_stack: 20 * u,
                    bounty: 0,
                    hole_cards: HoleCards::parse_tokens("9c 9s"),
                    is_hero: true,
                    is_sitting_out: false,
                    showed_hand: true,
                    mucked_hand: false,
                },
                RawSeat {
                    seat_no: 2,
                    player_name: "S2".into(),
                    starting_stack: 90 * u,
                    bounty: 0,
                    hole_cards: HoleCards::parse_tokens("Ah Ad"),
                    is_hero: false,
                    is_sitting_out: false,
                    showed_hand: true,
                    mucked_hand: false,
                },
                RawSeat {
                    seat_no: 3,
                    player_name: "S3".into(),
                    starting_stack: 90 * u,
                    bounty: 0,
                    hole_cards: HoleCards::parse_tokens("Kh Kd"),
                    is_hero: false,
                    is_sitting_out: false,
                    showed_hand: true,
                    mucked_hand: false,
                },
            ],
            events: vec![
                RawEvent {
                    actor_seat: 1,
                    street: Street::Preflop,
                    action: ActionKind::AllIn,
                    amount: 20 * u,
                    is_raise_to: false,
                    is_allin_marked: true,
                    board_idx: 0,
                    time_ms: 0,
                    synthesized: false,
                },
                RawEvent {
                    actor_seat: 2,
                    street: Street::Preflop,
                    action: ActionKind::AllIn,
                    amount: 90 * u,
                    is_raise_to: false,
                    is_allin_marked: true,
                    board_idx: 0,
                    time_ms: 0,
                    synthesized: false,
                },
                RawEvent {
                    actor_seat: 3,
                    street: Street::Preflop,
                    action: ActionKind::AllIn,
                    amount: 90 * u,
                    is_raise_to: false,
                    is_allin_marked: true,
                    board_idx: 0,
                    time_ms: 0,
                    synthesized: false,
                },
                RawEvent::simple(1, Street::Showdown, ActionKind::Collect, 55 * u),
                RawEvent::simple(2, Street::Showdown, ActionKind::Collect, 135 * u),
            ],
            boards: bs,
            raw_text: raw_txt.into(),
        };
        let mut h_raw = canonicalize_and_verify(raw, 822, 1).expect("canonicalize partial net");
        assert_eq!(h_raw.accounting.declared_net_layers, vec![55 * u, 135 * u]);
        let mut h_rawless = h_raw.clone();
        h_rawless.raw_text.clear();

        let r_raw = compute_allin_ev(&mut h_raw);
        let r_rawless = compute_allin_ev(&mut h_rawless);
        assert!(r_raw.applied && r_rawless.applied);
        assert_eq!(r_raw.method, r_rawless.method);
        for (a, b) in h_raw.players.iter().zip(h_rawless.players.iter()) {
            assert_eq!(
                a.rec.ev_net_units, b.rec.ev_net_units,
                "R9-P1-04: raw vs rawless EV mismatch on seat {}",
                a.rec.seat_no
            );
        }

        // R9-P2-01: pre-existing ALLIN_EV_TOO_MANY_PLAYERS clears when recomputed on normal hand
        h_rawless.hand_rec.flags |= hand_flags::ALLIN_EV_TOO_MANY_PLAYERS;
        let _ = compute_allin_ev_in_place(&mut h_rawless);
        assert_eq!(
            h_rawless.hand_rec.flags & hand_flags::ALLIN_EV_TOO_MANY_PLAYERS,
            0,
            "recompute on 3-way hand must clear ALLIN_EV_TOO_MANY_PLAYERS"
        );
    }

    #[test]
    fn r10_p1_08_partial_net_tied_three_layer_ev_parity() {
        let u = units_from_f64(1.0); // 10_000 units = $1.00
        let mut bs = BoardSet::EMPTY;
        bs.set_board(0, &parse_cards("As Ks Qh 8d 6c"));
        let raw_txt = "P1 collected $3.90 from main pot\n\
                       P2 collected $1.30 from side pot\n\
                       P3 collected $3.30 from pot\n\
                       *** SUMMARY ***\n\
                       Total pot $9.00 Main pot $3.90. | Rake $0.50\n";
        let raw = RawParsedHand {
            room: Room::PokerStars,
            room_hand_id: "r10_p1_08_three_layer_tie".into(),
            tournament_id: None,
            table_name: "ThreeLayerTie".into(),
            game_type: GameType::Nlh,
            format: GameFormat::Cash,
            currency: Currency::Usd,
            table_max: 6,
            button_seat: 1,
            timestamp_utc: 1_797_200_500,
            sb_units: 100,
            bb_units: 200,
            ante_units: 0,
            straddle_units: 0,
            buyin_cents: 0,
            bounty_pool_cents: 0,
            buyin_currency: Currency::Usd,
            buyin_known: false,
            tournament_level: 0,
            rake_units: 5_000,
            splash_fee_units: 0,
            splash_dropped_units: 0,
            jackpot_units: 0,
            cashout_fee_units: 0,
            total_pot_reported: Some(90_000),
            is_rit: false,
            is_two_boards: false,
            is_bomb_pot: false,
            fixed_short_bb: false,
            seats: vec![
                RawSeat {
                    seat_no: 1,
                    player_name: "P1".into(),
                    starting_stack: 10_000,
                    bounty: 0,
                    hole_cards: HoleCards::parse_tokens("Ah Ad"),
                    is_hero: true,
                    is_sitting_out: false,
                    showed_hand: true,
                    mucked_hand: false,
                },
                RawSeat {
                    seat_no: 2,
                    player_name: "P2".into(),
                    starting_stack: 25_000,
                    bounty: 0,
                    hole_cards: HoleCards::parse_tokens("Kc Qc"),
                    is_hero: false,
                    is_sitting_out: false,
                    showed_hand: true,
                    mucked_hand: false,
                },
                RawSeat {
                    seat_no: 3,
                    player_name: "P3".into(),
                    starting_stack: 45_000,
                    bounty: 0,
                    hole_cards: HoleCards::parse_tokens("Kd Qd"),
                    is_hero: false,
                    is_sitting_out: false,
                    showed_hand: true,
                    mucked_hand: false,
                },
                RawSeat {
                    seat_no: 4,
                    player_name: "P4".into(),
                    starting_stack: 10_000,
                    bounty: 0,
                    hole_cards: HoleCards::parse_tokens("7d 4c"),
                    is_hero: false,
                    is_sitting_out: false,
                    showed_hand: true,
                    mucked_hand: false,
                },
            ],
            events: vec![
                RawEvent {
                    actor_seat: 1,
                    street: Street::Flop,
                    action: ActionKind::AllIn,
                    amount: 10_000,
                    is_raise_to: false,
                    is_allin_marked: true,
                    board_idx: 0,
                    time_ms: 0,
                    synthesized: false,
                },
                RawEvent {
                    actor_seat: 4,
                    street: Street::Flop,
                    action: ActionKind::AllIn,
                    amount: 10_000,
                    is_raise_to: false,
                    is_allin_marked: true,
                    board_idx: 0,
                    time_ms: 0,
                    synthesized: false,
                },
                RawEvent {
                    actor_seat: 2,
                    street: Street::Flop,
                    action: ActionKind::AllIn,
                    amount: 25_000,
                    is_raise_to: false,
                    is_allin_marked: true,
                    board_idx: 0,
                    time_ms: 0,
                    synthesized: false,
                },
                RawEvent {
                    actor_seat: 3,
                    street: Street::Flop,
                    action: ActionKind::AllIn,
                    amount: 45_000,
                    is_raise_to: false,
                    is_allin_marked: true,
                    board_idx: 0,
                    time_ms: 0,
                    synthesized: false,
                },
                RawEvent::simple(1, Street::Showdown, ActionKind::Collect, 39_000),
                RawEvent::simple(2, Street::Showdown, ActionKind::Collect, 13_000),
                RawEvent::simple(3, Street::Showdown, ActionKind::Collect, 33_000),
            ],
            boards: bs,
            raw_text: raw_txt.into(),
        };
        let mut h_raw = canonicalize_and_verify(raw, 823, 1).expect("canonicalize R10-P1-08");
        assert_eq!(h_raw.accounting.declared_net_layers, vec![39_000, 26_000, 20_000]);

        let mut h_rawless = h_raw.clone();
        h_rawless.raw_text.clear();

        let mut h_reopened = h_raw.clone();
        h_reopened.accounting.declared_net_layers.clear();
        for p in &mut h_reopened.players {
            p.rec.ev_net_units = 0;
        }

        let r_raw = compute_allin_ev(&mut h_raw);
        let r_rawless = compute_allin_ev(&mut h_rawless);
        let r_reopen = compute_allin_ev(&mut h_reopened);
        assert!(r_raw.applied && r_rawless.applied && r_reopen.applied);
        assert_eq!(r_raw.method, r_rawless.method);
        assert_eq!(r_raw.method, r_reopen.method);
        let layer_nets: Vec<i64> = r_raw.layers.iter().map(|l| l.net_units.round() as i64).collect();
        assert_eq!(layer_nets, vec![39_000, 26_000, 20_000]);
        assert_eq!(r_raw.layers, r_rawless.layers);
        assert_eq!(r_raw.layers, r_reopen.layers);
        for i in 0..4 {
            assert_eq!(
                h_raw.players[i].rec.ev_net_units,
                h_rawless.players[i].rec.ev_net_units,
                "R10-P1-08 raw vs rawless EV mismatch on seat {}",
                i + 1
            );
            assert_eq!(
                h_raw.players[i].rec.ev_net_units,
                h_reopened.players[i].rec.ev_net_units,
                "R10-P1-08 raw vs reopened EV mismatch on seat {}",
                i + 1
            );
        }
        let _ = u;
    }

    #[test]
    fn v5109_clubgg_pot_idx_net_layers_allin_ev() {
        let u = units_from_f64(1.0); // 10_000 units = $1.00
        let mut bs = BoardSet::EMPTY;
        bs.set_board(0, &parse_cards("Kh 4c Jd 5h 7s"));
        let raw_txt = "*** SUMMARY ***\n\
                       Total pot:210.40 Rake:5.00 Pot Count:2 Bad Beat Jackpot fee:0.25\n\
                       Pot Idx 0 - Pot:96.80 Rake:2.31 Bad Beat Jackpot fee:0.25\n\
                       Pot Idx 1 - Pot:113.60 Rake:2.69\n";
        let mk_fold_seat = |seat_no: u8, name: &str| RawSeat {
            seat_no,
            player_name: name.into(),
            starting_stack: 100 * u,
            bounty: 0,
            hole_cards: HoleCards::EMPTY,
            is_hero: false,
            is_sitting_out: false,
            showed_hand: false,
            mucked_hand: false,
        };
        let rto = |actor_seat: u8, amount: pd_model::Units| RawEvent {
            actor_seat,
            street: Street::Preflop,
            action: ActionKind::Raise,
            amount,
            is_raise_to: true,
            is_allin_marked: false,
            board_idx: 0,
            time_ms: 0,
            synthesized: false,
        };
        let raw = RawParsedHand {
            room: Room::ClubGG,
            room_hand_id: "9300002".into(),
            tournament_id: None,
            table_name: "TestPLO5".into(),
            game_type: GameType::Plo5,
            format: GameFormat::Cash,
            currency: Currency::Usd,
            table_max: 6,
            button_seat: 4,
            timestamp_utc: 1_797_200_600,
            sb_units: 5_000,
            bb_units: 10_000,
            ante_units: 2_000,
            straddle_units: 0,
            buyin_cents: 0,
            bounty_pool_cents: 0,
            buyin_currency: Currency::Usd,
            buyin_known: false,
            tournament_level: 0,
            rake_units: 50_000,
            splash_fee_units: 0,
            splash_dropped_units: 0,
            jackpot_units: 2_500,
            cashout_fee_units: 0,
            total_pot_reported: Some(2_104_000),
            is_rit: false,
            is_two_boards: false,
            is_bomb_pot: false,
            fixed_short_bb: false,
            seats: vec![
                RawSeat {
                    seat_no: 1,
                    player_name: "CgP1".into(),
                    starting_stack: 3_145_500,
                    bounty: 0,
                    hole_cards: HoleCards::parse_tokens("As Ad 8s 7d 3c"),
                    is_hero: false,
                    is_sitting_out: false,
                    showed_hand: true,
                    mucked_hand: false,
                },
                mk_fold_seat(2, "CgP2"),
                mk_fold_seat(3, "CgP3"),
                RawSeat {
                    seat_no: 4,
                    player_name: "CgP4".into(),
                    starting_stack: 319_000,
                    bounty: 0,
                    hole_cards: HoleCards::parse_tokens("Jc 9h 8d 5s 5c"),
                    is_hero: true,
                    is_sitting_out: false,
                    showed_hand: true,
                    mucked_hand: false,
                },
                mk_fold_seat(5, "CgP5"),
                RawSeat {
                    seat_no: 6,
                    player_name: "CgP6".into(),
                    starting_stack: 887_000,
                    bounty: 0,
                    hole_cards: HoleCards::parse_tokens("Ah Ac Qs 6d 2h"),
                    is_hero: false,
                    is_sitting_out: false,
                    showed_hand: true,
                    mucked_hand: false,
                },
            ],
            events: vec![
                RawEvent::simple(5, Street::Preflop, ActionKind::PostAnte, 2_000),
                RawEvent::simple(6, Street::Preflop, ActionKind::PostAnte, 2_000),
                RawEvent::simple(1, Street::Preflop, ActionKind::PostAnte, 2_000),
                RawEvent::simple(2, Street::Preflop, ActionKind::PostAnte, 2_000),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostAnte, 2_000),
                RawEvent::simple(4, Street::Preflop, ActionKind::PostAnte, 2_000),
                RawEvent::simple(5, Street::Preflop, ActionKind::PostSb, 5_000),
                RawEvent::simple(6, Street::Preflop, ActionKind::PostBb, 10_000),
                rto(1, 47_000),
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(4, Street::Preflop, ActionKind::Call, 47_000),
                RawEvent::simple(5, Street::Preflop, ActionKind::Fold, 0),
                rto(6, 205_000),
                rto(1, 679_000),
                RawEvent {
                    actor_seat: 4,
                    street: Street::Preflop,
                    action: ActionKind::AllIn,
                    amount: 270_000,
                    is_raise_to: false,
                    is_allin_marked: true,
                    board_idx: 0,
                    time_ms: 0,
                    synthesized: false,
                },
                RawEvent {
                    actor_seat: 6,
                    street: Street::Preflop,
                    action: ActionKind::AllIn,
                    amount: 680_000,
                    is_raise_to: false,
                    is_allin_marked: true,
                    board_idx: 0,
                    time_ms: 0,
                    synthesized: false,
                },
                RawEvent::simple(1, Street::Preflop, ActionKind::Call, 206_000),
                // Nets match ClubGG Pot Idx 0 ($94.24) and Pot Idx 1 ($110.91 = 55.46 + 55.45)
                RawEvent::simple(4, Street::Showdown, ActionKind::Collect, 942_400),
                RawEvent::simple(1, Street::Showdown, ActionKind::Collect, 554_500),
                RawEvent::simple(6, Street::Showdown, ActionKind::Collect, 554_600),
            ],
            boards: bs,
            raw_text: raw_txt.into(),
        };
        let mut h_raw = canonicalize_and_verify(raw, 930_002, 1).expect("canonicalize ClubGG PLO5");
        assert_eq!(h_raw.accounting.declared_net_layers, vec![942_400, 1_109_100]);

        let mut h_reopen = h_raw.clone();
        h_reopen.accounting.declared_net_layers.clear();
        for p in &mut h_reopen.players {
            p.rec.ev_net_units = 0;
        }

        let r_raw = compute_allin_ev(&mut h_raw);
        let r_reopen = compute_allin_ev(&mut h_reopen);
        assert!(r_raw.applied && r_reopen.applied);
        let layer_nets: Vec<i64> = r_raw.layers.iter().map(|l| l.net_units.round() as i64).collect();
        assert_eq!(layer_nets, vec![942_400, 1_109_100]);
        assert_eq!(r_raw.layers, r_reopen.layers);
        for (i, (pr, po)) in h_raw.players.iter().zip(h_reopen.players.iter()).enumerate() {
            assert_eq!(pr.rec.ev_net_units, po.rec.ev_net_units, "seat {i} EV mismatch");
        }
    }
}
