use pd_equity::classify::enrich_hand;
use pd_model::{
    canonicalize_and_verify, ActionKind, BoardSet, CanonicalHand, Card, Currency, GameFormat,
    GameType, HoleCards, Position, RawEvent, RawParsedHand, RawSeat, Room, Street, UNIT_SCALE,
};
use pd_stats::builtin_pack::canonical_pack;
use pd_stats::distributions::{
    compute_plain_cell_distribution_with_hands_cancellable, CellDistribution,
    CellDistributionRequest, InlineDrilldownSpec, SizingBasis,
};
use pd_stats::pot_report::{compute_pot_report_with_index_cancellable, PotReportSpec};
use pd_stats::query::{AliasMember, QueryFilter, StackBasis, StackFilter, Subject};
use pd_stats::vm::{
    pos_bit, ActionMask, ExpressionStatDef, LineAnchor, LinePattern, PlainStatDef, PotType, Pred,
    StatEngine, StatRegistry, StatResult, StatScope,
};
use pd_stats::{collect_stat_sample_uids_batch_cancellable, HandSet, StatsError};
use pd_storage::Database;
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "pd_v5098_stats_{tag}_{}_{nanos}.pddb",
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

fn raise_to(seat: u8, street: Street, amount: i64) -> RawEvent {
    RawEvent {
        actor_seat: seat,
        street,
        action: ActionKind::Raise,
        amount,
        is_raise_to: true,
        is_allin_marked: false,
        board_idx: 0,
        time_ms: 800,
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

/// Build rich corpus covering every VM/Dist edge case:
/// - 6-max Cash SRP / 3bet / 4bet / CBet F/T/R / Check-Raise
/// - 6-max Straddle + incomplete short all-in + early folder + later 3bet (`fold_pfa_seat`)
/// - 4-max DEAD_SB_HAND (`PostSb` on button)
/// - Forced `SYNTHESIZED_FOLD` on 0-stack all-in BB post
/// - Preflop all-in runout to river (`ev_from_street_bb_total` backfill)
/// - BB Walk (`BB_WALK` / `HANDS_NO_WALK`)
/// - 2-player HU (`SB`/`BB` positions, `RFI_HU`, `AggrPosIn`/`OppPosIn`/`IsIpAll`/`IsOopAll`)
/// - PLO4, PLO5, PLO6 + 2x BOARD (RIT)
/// - BattleRoyale 5-max Rush (no bounty) + 9-max Mystery FT (`has_bounty()`)
/// - Tied `net_bb`, `pot_bb`, and `ev_diff` hands for Pots report determinism
fn build_edge_case_batches() -> Vec<Vec<CanonicalHand>> {
    let bb = UNIT_SCALE * 100; // 1bb = 1_000_000 (100.00 chips/units; easy bb arithmetic)
    let sb = bb / 2;

    // Batch 1 (Segment 1): 6-max Cash SRP, CBet Flop/Turn/River, Check-Raise
    let h1 = verify(RawParsedHand {
        room: Room::PokerStars,
        room_hand_id: "h1_6max_cbet".into(),
        tournament_id: None,
        table_name: "C1".into(),
        game_type: GameType::Nlh,
        format: GameFormat::Cash,
        currency: Currency::Usd,
        table_max: 6,
        button_seat: 3, // LJ=1, HJ=2, CO/BTN=3? Wait: 6-max seats 1..=6 clockwise: BTN=3 -> SB=4, BB=5, LJ=6, HJ=1, CO=2
        timestamp_utc: 1_700_000_100,
        sb_units: sb,
        bb_units: bb,
        ante_units: 0,
        straddle_units: 0,
        buyin_cents: 0,
        bounty_pool_cents: 0,
        buyin_currency: Currency::Usd,
        buyin_known: false,
        tournament_level: 0,
        rake_units: bb / 10,
        splash_fee_units: 0,
        splash_dropped_units: 0,
        jackpot_units: 0,
        cashout_fee_units: 0,
        total_pot_reported: None,
        is_rit: false,
        is_two_boards: false,
        is_bomb_pot: false,
        fixed_short_bb: false,
        seats: vec![
            seat(1, "HeroA", 80 * bb, "As Kd"),
            seat(2, "VillB", 45 * bb, ""),
            seat(3, "VillC", 120 * bb, "Ah Qh"),
            seat(4, "VillD", 90 * bb, ""),
            seat(5, "VillE", 100 * bb, "9s 9c"),
            seat(6, "VillF", 25 * bb, ""),
        ],
        events: vec![
            RawEvent::simple(4, Street::Preflop, ActionKind::PostSb, sb),
            RawEvent::simple(5, Street::Preflop, ActionKind::PostBb, bb),
            RawEvent::simple(6, Street::Preflop, ActionKind::Fold, 0),
            RawEvent::simple(1, Street::Preflop, ActionKind::Fold, 0),
            RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
            raise_to(3, Street::Preflop, 25 * bb / 10),
            RawEvent::simple(4, Street::Preflop, ActionKind::Fold, 0),
            RawEvent::simple(5, Street::Preflop, ActionKind::Call, 15 * bb / 10),
            RawEvent::simple(5, Street::Flop, ActionKind::Check, 0),
            RawEvent::simple(3, Street::Flop, ActionKind::Bet, 3 * bb),
            RawEvent::simple(5, Street::Flop, ActionKind::Call, 3 * bb),
            RawEvent::simple(5, Street::Turn, ActionKind::Check, 0),
            RawEvent::simple(3, Street::Turn, ActionKind::Bet, 6 * bb),
            RawEvent::simple(5, Street::Turn, ActionKind::Call, 6 * bb),
            RawEvent::simple(5, Street::River, ActionKind::Check, 0),
            RawEvent::simple(3, Street::River, ActionKind::Bet, 12 * bb),
            RawEvent::simple(5, Street::River, ActionKind::Fold, 0),
            RawEvent::simple(3, Street::River, ActionKind::UncalledReturn, 12 * bb),
            RawEvent::simple(3, Street::Showdown, ActionKind::Collect, 234 * bb / 10),
        ],
        boards: {
            let mut bs = BoardSet::EMPTY;
            bs.set_board(0, &parse_cards("Ad 7c 2s Jh 4d"));
            bs
        },
        raw_text: String::new(),
    });

    // Check-raise flop hand + earlier fold before CO open (`need_after_hero_fold = true` vs `false`)
    let h2 = verify(RawParsedHand {
        room: Room::PokerStars,
        room_hand_id: "h2_xr_later_open".into(),
        tournament_id: None,
        table_name: "C2".into(),
        game_type: GameType::Nlh,
        format: GameFormat::Cash,
        currency: Currency::Usd,
        table_max: 6,
        button_seat: 3,
        timestamp_utc: 1_700_000_200,
        sb_units: sb,
        bb_units: bb,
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
        total_pot_reported: None,
        is_rit: false,
        is_two_boards: false,
        is_bomb_pot: false,
        fixed_short_bb: false,
        seats: vec![
            seat(1, "HeroA", 50 * bb, ""),
            seat(2, "VillB", 70 * bb, "Ks Qc"),
            seat(3, "VillC", 60 * bb, ""),
            seat(4, "VillD", 90 * bb, ""),
            seat(5, "VillE", 100 * bb, "Jc Js"),
            seat(6, "VillF", 40 * bb, ""),
        ],
        events: vec![
            RawEvent::simple(4, Street::Preflop, ActionKind::PostSb, sb),
            RawEvent::simple(5, Street::Preflop, ActionKind::PostBb, bb),
            RawEvent::simple(6, Street::Preflop, ActionKind::Fold, 0),
            RawEvent::simple(1, Street::Preflop, ActionKind::Fold, 0), // early folder BEFORE CO opens!
            raise_to(2, Street::Preflop, 3 * bb),                      // CO opens!
            RawEvent::simple(3, Street::Preflop, ActionKind::Fold, 0),
            RawEvent::simple(4, Street::Preflop, ActionKind::Fold, 0),
            RawEvent::simple(5, Street::Preflop, ActionKind::Call, 2 * bb),
            RawEvent::simple(5, Street::Flop, ActionKind::Check, 0),
            RawEvent::simple(2, Street::Flop, ActionKind::Bet, 3 * bb),
            raise_to(5, Street::Flop, 9 * bb),
            RawEvent::simple(2, Street::Flop, ActionKind::Fold, 0),
            RawEvent::simple(5, Street::Flop, ActionKind::UncalledReturn, 6 * bb),
            RawEvent::simple(5, Street::Showdown, ActionKind::Collect, 125 * bb / 10),
        ],
        boards: {
            let mut bs = BoardSet::EMPTY;
            bs.set_board(0, &parse_cards("Jd 6c 2h"));
            bs
        },
        raw_text: String::new(),
    });

    // Batch 2 (Segment 2): Straddle + incomplete short all-in + early fold + later 3-bet (`fold_pfa_seat`)
    let h3 = verify(RawParsedHand {
        room: Room::GGPoker,
        room_hand_id: "h3_straddle_short_ai".into(),
        tournament_id: None,
        table_name: "G1".into(),
        game_type: GameType::Nlh,
        format: GameFormat::Cash,
        currency: Currency::Usd,
        table_max: 6,
        button_seat: 1,
        timestamp_utc: 1_700_000_300,
        sb_units: sb,
        bb_units: bb,
        ante_units: 0,
        straddle_units: 2 * bb,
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
        total_pot_reported: None,
        is_rit: false,
        is_two_boards: false,
        is_bomb_pot: false,
        fixed_short_bb: false,
        seats: vec![
            seat(1, "HeroA", 100 * bb, "Kd Td"),
            seat(2, "VillB", 100 * bb, ""),
            seat(3, "VillC", 100 * bb, "Qc Qs"),
            seat(4, "VillD", 25 * bb / 10, "7c 7d"), // 2.5bb stack -> short all-in!
            seat(5, "VillE", 100 * bb, "Ac Kc"),
            seat(6, "VillF", 100 * bb, ""),
        ],
        events: vec![
            RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, sb),
            RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, bb),
            RawEvent::simple(4, Street::Preflop, ActionKind::PostStraddle, 2 * bb),
            raise_to(5, Street::Preflop, 4 * bb),
            RawEvent::simple(6, Street::Preflop, ActionKind::Fold, 0),
            RawEvent::simple(1, Street::Preflop, ActionKind::Fold, 0), // HeroA folds before VillC 3-bets!
            RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
            raise_to(3, Street::Preflop, 12 * bb), // 3bet -> pfa_seat becomes 3!
            allin_raise_to(4, Street::Preflop, 25 * bb / 10),
            RawEvent::simple(5, Street::Preflop, ActionKind::Fold, 0),
            RawEvent::simple(3, Street::Preflop, ActionKind::UncalledReturn, 8 * bb),
            RawEvent::simple(3, Street::Showdown, ActionKind::Collect, 11 * bb),
        ],
        boards: {
            let mut bs = BoardSet::EMPTY;
            bs.set_board(0, &parse_cards("Ad 9d 4c 2s 8h"));
            bs
        },
        raw_text: String::new(),
    });

    // Batch 3 (Segment 3): Preflop All-in runout to River + Forced SYNTHESIZED_FOLD on 0-stack BB
    let h4 = verify(RawParsedHand {
        room: Room::GGPoker,
        room_hand_id: "h4_ai_runout_synth_fold".into(),
        tournament_id: Some("777".into()),
        table_name: "MTT1".into(),
        game_type: GameType::Nlh,
        format: GameFormat::Pko,
        currency: Currency::Chips,
        table_max: 6,
        button_seat: 1,
        timestamp_utc: 1_700_000_400,
        sb_units: sb,
        bb_units: bb,
        ante_units: bb / 10,
        straddle_units: 0,
        buyin_cents: 2200,
        bounty_pool_cents: 500,
        buyin_currency: Currency::Usd,
        buyin_known: true,
        tournament_level: 4,
        rake_units: 0,
        splash_fee_units: 0,
        splash_dropped_units: 0,
        jackpot_units: 0,
        cashout_fee_units: 0,
        total_pot_reported: None,
        is_rit: false,
        is_two_boards: false,
        is_bomb_pot: false,
        fixed_short_bb: false,
        seats: vec![
            seat(1, "HeroA", 30 * bb, "Ah As"),
            seat(2, "VillB", 30 * bb, "Kh Ks"),
            seat(3, "VillC", bb / 2, "4c 5c"), // Only 0.5bb before ante (0.1bb) + 0.4bb forced post -> all-in!
        ],
        events: vec![
            RawEvent::simple(1, Street::Preflop, ActionKind::PostAnte, bb / 10),
            RawEvent::simple(2, Street::Preflop, ActionKind::PostAnte, bb / 10),
            RawEvent::simple(3, Street::Preflop, ActionKind::PostAnte, bb / 10),
            RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, sb),
            RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, 4 * bb / 10),
            allin_raise_to(1, Street::Preflop, 299 * bb / 10),
            RawEvent::simple(2, Street::Preflop, ActionKind::Call, 299 * bb / 10 - sb),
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
            RawEvent::simple(1, Street::Showdown, ActionKind::Collect, 605 * bb / 10),
        ],
        boards: {
            let mut bs = BoardSet::EMPTY;
            bs.set_board(0, &parse_cards("Ac 7d 2s 9h 3c"));
            bs
        },
        raw_text: String::new(),
    });

    // Batch 4 (Segment 4): 4-max DEAD_SB_HAND + BB Walk + 2-player HU
    let h5_dead_sb = verify(RawParsedHand {
        room: Room::Poker888,
        room_hand_id: "h5_dead_sb".into(),
        tournament_id: None,
        table_name: "DeadSB".into(),
        game_type: GameType::Nlh,
        format: GameFormat::Cash,
        currency: Currency::Usd,
        table_max: 4,
        button_seat: 1,
        timestamp_utc: 1_700_000_500,
        sb_units: sb,
        bb_units: bb,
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
        total_pot_reported: None,
        is_rit: false,
        is_two_boards: false,
        is_bomb_pot: false,
        fixed_short_bb: false,
        seats: vec![
            seat(1, "HeroA", 50 * bb, "Qh Qc"),
            seat(2, "VillB", 50 * bb, ""),
            seat(3, "VillC", 50 * bb, ""),
            seat(4, "VillD", 50 * bb, "Jd 9d"),
        ],
        events: vec![
            RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, sb), // SB on BTN -> DEAD_SB_HAND!
            RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, bb),
            RawEvent::simple(3, Street::Preflop, ActionKind::Fold, 0),
            raise_to(4, Street::Preflop, 25 * bb / 10),
            RawEvent::simple(1, Street::Preflop, ActionKind::Call, 2 * bb),
            RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
            RawEvent::simple(4, Street::Flop, ActionKind::Check, 0),
            RawEvent::simple(1, Street::Flop, ActionKind::Bet, 4 * bb),
            RawEvent::simple(4, Street::Flop, ActionKind::Fold, 0),
            RawEvent::simple(1, Street::Flop, ActionKind::UncalledReturn, 4 * bb),
            RawEvent::simple(1, Street::Showdown, ActionKind::Collect, 6 * bb),
        ],
        boards: {
            let mut bs = BoardSet::EMPTY;
            bs.set_board(0, &parse_cards("Qs 4c 2h"));
            bs
        },
        raw_text: String::new(),
    });

    let h6_hu_and_walk = verify(RawParsedHand {
        room: Room::PokerStars,
        room_hand_id: "h6_hu".into(),
        tournament_id: None,
        table_name: "HU".into(),
        game_type: GameType::Nlh,
        format: GameFormat::Cash,
        currency: Currency::Usd,
        table_max: 2,
        button_seat: 1,
        timestamp_utc: 1_700_000_600,
        sb_units: sb,
        bb_units: bb,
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
        total_pot_reported: None,
        is_rit: false,
        is_two_boards: false,
        is_bomb_pot: false,
        fixed_short_bb: false,
        seats: vec![seat(1, "HeroA", 40 * bb, "As Ts"), seat(2, "VillB", 40 * bb, "Kc 8d")],
        events: vec![
            RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, sb),
            RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, bb),
            raise_to(1, Street::Preflop, 25 * bb / 10),
            RawEvent::simple(2, Street::Preflop, ActionKind::Call, 15 * bb / 10),
            RawEvent::simple(2, Street::Flop, ActionKind::Check, 0),
            RawEvent::simple(1, Street::Flop, ActionKind::Bet, 3 * bb),
            RawEvent::simple(2, Street::Flop, ActionKind::Call, 3 * bb),
            RawEvent::simple(2, Street::Turn, ActionKind::Check, 0),
            RawEvent::simple(1, Street::Turn, ActionKind::Check, 0),
            RawEvent::simple(2, Street::River, ActionKind::Bet, 5 * bb),
            RawEvent::simple(1, Street::River, ActionKind::Call, 5 * bb),
            RawEvent::simple(1, Street::Showdown, ActionKind::Collect, 21 * bb),
        ],
        boards: {
            let mut bs = BoardSet::EMPTY;
            bs.set_board(0, &parse_cards("Ad 7h 2s 9c 4c"));
            bs
        },
        raw_text: String::new(),
    });

    let h7_walk = verify(RawParsedHand {
        room: Room::PokerStars,
        room_hand_id: "h7_walk".into(),
        tournament_id: None,
        table_name: "HU2".into(),
        game_type: GameType::Nlh,
        format: GameFormat::Cash,
        currency: Currency::Usd,
        table_max: 2,
        button_seat: 2,
        timestamp_utc: 1_700_000_700,
        sb_units: sb,
        bb_units: bb,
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
        total_pot_reported: None,
        is_rit: false,
        is_two_boards: false,
        is_bomb_pot: false,
        fixed_short_bb: false,
        seats: vec![seat(1, "HeroA", 40 * bb, "2c 7d"), seat(2, "VillB", 40 * bb, "")],
        events: vec![
            RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, sb),
            RawEvent::simple(1, Street::Preflop, ActionKind::PostBb, bb),
            RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
            RawEvent::simple(1, Street::Preflop, ActionKind::UncalledReturn, bb - sb),
            RawEvent::simple(1, Street::Showdown, ActionKind::Collect, bb),
        ],
        boards: BoardSet::EMPTY,
        raw_text: String::new(),
    });

    // Batch 5 (Segment 5): PLO4, PLO5, PLO6 + 2x BOARD RIT
    let mk_plo = |id: &str, gt: GameType, ts: i64, c1: &str, c2: &str, two_b: bool| -> CanonicalHand {
        let mut bs = BoardSet::EMPTY;
        bs.set_board(0, &parse_cards("Th 6d 2d 4h 8s"));
        if two_b {
            bs.set_board(1, &parse_cards("Qc 9s 3c Jd 5h"));
        }
        let mut evs = vec![
            RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, sb),
            RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, bb),
            allin_raise_to(1, Street::Preflop, 20 * bb),
            RawEvent::simple(2, Street::Preflop, ActionKind::Call, 19 * bb),
        ];
        if two_b {
            evs.push(RawEvent::simple(1, Street::Showdown, ActionKind::Collect, 20 * bb));
            evs.push(RawEvent {
                actor_seat: 2,
                street: Street::Showdown,
                action: ActionKind::Collect,
                amount: 20 * bb,
                is_raise_to: false,
                is_allin_marked: false,
                board_idx: 1,
                time_ms: 0,
                synthesized: false,
            });
        } else {
            evs.push(RawEvent::simple(1, Street::Showdown, ActionKind::Collect, 40 * bb));
        }
        verify(RawParsedHand {
            room: Room::GGPoker,
            room_hand_id: id.into(),
            tournament_id: None,
            table_name: "PLO".into(),
            game_type: gt,
            format: GameFormat::Cash,
            currency: Currency::Usd,
            table_max: 6,
            button_seat: 1,
            timestamp_utc: ts,
            sb_units: sb,
            bb_units: bb,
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
            total_pot_reported: None,
            is_rit: two_b,
            is_two_boards: two_b,
            is_bomb_pot: false,
            fixed_short_bb: false,
            seats: vec![seat(1, "HeroA", 20 * bb, c1), seat(2, "VillB", 20 * bb, c2)],
            events: evs,
            boards: bs,
            raw_text: String::new(),
        })
    };
    let h8_plo4_rit = mk_plo("h8_plo4_rit", GameType::Plo4, 1_700_000_800, "As Kh Td 9d", "Ah Kc 5s 5c", true);
    let h9_plo5 = mk_plo("h9_plo5", GameType::Plo5, 1_700_000_850, "6c 3h 4s Kd Ad", "2s 2c 9h 8c 7s", false);
    let h10_plo6 = mk_plo("h10_plo6", GameType::Plo6, 1_700_000_900, "2c 3h 4s 5c Ks Kd", "As Qh Jc Ts 9d 8h", false);

    // Batch 6 (Segment 6): BattleRoyale 5-max Rush (NO bounty!) + 9-max Mystery FT (`has_bounty() == true`)
    let h11_br_rush = verify(RawParsedHand {
        room: Room::GGPoker,
        room_hand_id: "h11_br_rush".into(),
        tournament_id: Some("BR55".into()),
        table_name: "Rush".into(),
        game_type: GameType::Nlh,
        format: GameFormat::BattleRoyale,
        currency: Currency::Chips,
        table_max: 5,
        button_seat: 1,
        timestamp_utc: 1_700_001_000,
        sb_units: sb,
        bb_units: bb,
        ante_units: 0,
        straddle_units: 0,
        buyin_cents: 1000,
        bounty_pool_cents: 0,
        buyin_currency: Currency::Usd,
        buyin_known: true,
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
        fixed_short_bb: false,
        seats: vec![
            seat(1, "HeroA", 20 * bb, "Ac Ad"),
            seat(2, "VillB", 20 * bb, ""),
            seat(3, "VillC", 20 * bb, ""),
        ],
        events: vec![
            RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, sb),
            RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, bb),
            raise_to(1, Street::Preflop, 25 * bb / 10),
            RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
            RawEvent::simple(3, Street::Preflop, ActionKind::Fold, 0),
            RawEvent::simple(1, Street::Preflop, ActionKind::UncalledReturn, 15 * bb / 10),
            RawEvent::simple(1, Street::Showdown, ActionKind::Collect, 25 * bb / 10),
        ],
        boards: BoardSet::EMPTY,
        raw_text: String::new(),
    });

    let h12_br_ft = verify(RawParsedHand {
        room: Room::GGPoker,
        room_hand_id: "h12_br_ft".into(),
        tournament_id: Some("BR55".into()),
        table_name: "MysteryFT".into(),
        game_type: GameType::Nlh,
        format: GameFormat::BattleRoyale,
        currency: Currency::Chips,
        table_max: 9,
        button_seat: 1,
        timestamp_utc: 1_700_001_100,
        sb_units: sb,
        bb_units: bb,
        ante_units: 0,
        straddle_units: 0,
        buyin_cents: 1000,
        bounty_pool_cents: 500,
        buyin_currency: Currency::Usd,
        buyin_known: true,
        tournament_level: 5,
        rake_units: 0,
        splash_fee_units: 0,
        splash_dropped_units: 0,
        jackpot_units: 0,
        cashout_fee_units: 0,
        total_pot_reported: None,
        is_rit: false,
        is_two_boards: false,
        is_bomb_pot: false,
        fixed_short_bb: false,
        seats: vec![
            seat(1, "HeroA", 20 * bb, "Kc Kd"),
            seat(2, "VillB", 20 * bb, "Qs Qd"),
            seat(3, "VillC", 20 * bb, ""),
        ],
        events: vec![
            RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, sb),
            RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, bb),
            allin_raise_to(1, Street::Preflop, 20 * bb),
            RawEvent::simple(2, Street::Preflop, ActionKind::Call, 20 * bb - sb),
            RawEvent::simple(3, Street::Preflop, ActionKind::Fold, 0),
            RawEvent::simple(1, Street::Showdown, ActionKind::Collect, 41 * bb),
        ],
        boards: {
            let mut bs = BoardSet::EMPTY;
            bs.set_board(0, &parse_cards("2c 5d 8h 9s Js"));
            bs
        },
        raw_text: String::new(),
    });

    // Batch 7 (Segment 7): Identical-metric tied hands at same timestamp for Pots report determinism & Dist DD tie-breaking
    let mk_tied = |id: &str, ts: i64| -> CanonicalHand {
        verify(RawParsedHand {
            room: Room::PokerStars,
            room_hand_id: id.into(),
            tournament_id: None,
            table_name: "Tied".into(),
            game_type: GameType::Nlh,
            format: GameFormat::Cash,
            currency: Currency::Usd,
            table_max: 6,
            button_seat: 1,
            timestamp_utc: ts,
            sb_units: sb,
            bb_units: bb,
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
            total_pot_reported: None,
            is_rit: false,
            is_two_boards: false,
            is_bomb_pot: false,
            fixed_short_bb: false,
            seats: vec![
                seat(1, "HeroA", 50 * bb, "As Ks"),
                seat(2, "VillB", 50 * bb, "7d 2c"),
                seat(3, "VillC", 50 * bb, "Qh Jd"),
            ],
            events: vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, sb),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, bb),
                raise_to(1, Street::Preflop, 3 * bb),
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Preflop, ActionKind::Call, 2 * bb),
                RawEvent::simple(3, Street::Flop, ActionKind::Bet, 4 * bb),
                RawEvent::simple(1, Street::Flop, ActionKind::Call, 4 * bb),
                RawEvent::simple(3, Street::Turn, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Turn, ActionKind::Bet, 8 * bb),
                RawEvent::simple(3, Street::Turn, ActionKind::Call, 8 * bb),
                RawEvent::simple(3, Street::River, ActionKind::Check, 0),
                RawEvent::simple(1, Street::River, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Showdown, ActionKind::Collect, 305 * bb / 10),
            ],
            boards: {
                let mut bs = BoardSet::EMPTY;
                bs.set_board(0, &parse_cards("Ad Td 4c 9h 2s"));
                bs
            },
            raw_text: String::new(),
        })
    };
    let h13_t1 = mk_tied("h13_tied_1", 1_700_001_200);
    let h14_t2 = mk_tied("h14_tied_2", 1_700_001_200);
    let h15_t3 = mk_tied("h15_tied_3", 1_700_001_200);

    vec![
        vec![h1, h2],
        vec![h3],
        vec![h4],
        vec![h5_dead_sb, h6_hu_and_walk, h7_walk],
        vec![h8_plo4_rit, h9_plo5, h10_plo6],
        vec![h11_br_rush, h12_br_ft],
        vec![h13_t1, h14_t2, h15_t3],
    ]
}

fn build_extended_registry() -> StatRegistry {
    let mut reg = canonical_pack();
    reg.register_plain(
        PlainStatDef::freq(
            "TEST_OPENER_HAND",
            StatScope::Hand,
            Pred::OpenerPosIn(pos_bit(Position::Co) | pos_bit(Position::Btn)),
            Pred::Pfr,
            "Hand-scope OpenerPosIn test",
        )
        .with_group("Test"),
    );
    reg.register_plain(
        PlainStatDef::freq(
            "TEST_OPENER_FOLD",
            StatScope::Preflop,
            Pred::OpenerPosIn(pos_bit(Position::Co) | pos_bit(Position::Btn)),
            Pred::ActionIs(ActionMask::FOLD),
            "Preflop-scope OpenerPosIn test",
        )
        .with_group("Test"),
    );
    reg.register_plain(
        PlainStatDef::freq(
            "TEST_POT_SRP",
            StatScope::Hand,
            Pred::PotTypeIs(PotType::Srp),
            Pred::WonAnyPot,
            "SRP test",
        )
        .with_group("Test"),
    );
    reg.register_plain(
        PlainStatDef::freq(
            "TEST_OPEN_FIRST_IN",
            StatScope::Hand,
            Pred::OpenFirstIn,
            Pred::WonAnyPot,
            "OpenFirstIn test",
        )
        .with_group("Test"),
    );
    reg.register_plain(
        PlainStatDef::freq(
            "TEST_LINE_XST",
            StatScope::AnyDecision,
            Pred::LineMatch(
                LinePattern::parse_dsl("pre:H.r -> flop:O.x", None, LineAnchor::Subsequence)
                    .unwrap(),
            ),
            Pred::ActionIs(ActionMask::BET),
            "Cross-street line test",
        )
        .with_group("Test"),
    );
    reg.register_expression(
        ExpressionStatDef::parse("TEST_EV_FLOP", "EVTotalNetBB(HANDS, flop)")
            .unwrap()
            .with_group("Test"),
    );
    reg.register_expression(
        ExpressionStatDef::parse("TEST_EV_TURN", "EVTotalNetBB(HANDS, turn)")
            .unwrap()
            .with_group("Test"),
    );
    reg.register_expression(
        ExpressionStatDef::parse("TEST_EV_RIVER", "EVTotalNetBB(HANDS, river)")
            .unwrap()
            .with_group("Test"),
    );
    reg.register_plain(
        PlainStatDef::freq(
            "TEST_BB_WALK",
            StatScope::Hand,
            Pred::True,
            Pred::Walk,
            "BB Walk count",
        )
        .with_group("Test"),
    );
    reg.register_plain(
        PlainStatDef::freq(
            "TEST_PKO",
            StatScope::Hand,
            Pred::IsPko,
            Pred::WonAnyPot,
            "BattleRoyale & PKO has_bounty test",
        )
        .with_group("Test"),
    );
    reg.register_plain(
        PlainStatDef::freq(
            "TEST_HU_OPP",
            StatScope::Preflop,
            Pred::and(vec![Pred::OppPosIn(pos_bit(Position::Sb)), Pred::IsOopAll]),
            Pred::ActionIs(ActionMask::CALL.union(ActionMask::BET_OR_RAISE)),
            "HU OppPosIn + IsOopAll test",
        )
        .with_group("Test"),
    );
    reg
}

fn all_player_ids(db: &Database) -> Vec<u64> {
    let mut ids = Vec::new();
    for seg in db.segments() {
        for ph in seg.player_hands() {
            let p = ph.player_id;
            if !ids.contains(&p) {
                ids.push(p);
            }
        }
    }
    ids.sort_unstable();
    ids
}

fn assert_stat_results_equal(
    label: &str,
    stat_ids: &[&str],
    pool: &HashMap<String, StatResult>,
    sum_ref: &BTreeMap<String, StatResult>,
) {
    for &id in stat_ids {
        let p = &pool[id];
        let r = &sum_ref[id];
        assert_eq!(p.opps, r.opps, "{label} {id}: opps mismatch");
        assert_eq!(p.actions, r.actions, "{label} {id}: actions mismatch");
        assert!(
            (p.net_bb_total - r.net_bb_total).abs() < 1e-9,
            "{label} {id}: net_bb_total pool={} ref={}",
            p.net_bb_total,
            r.net_bb_total
        );
        assert!(
            (p.ev_net_bb_total - r.ev_net_bb_total).abs() < 1e-9,
            "{label} {id}: ev_net_bb_total pool={} ref={}",
            p.ev_net_bb_total,
            r.ev_net_bb_total
        );
        assert!(
            (p.ev_from_node_bb_total - r.ev_from_node_bb_total).abs() < 1e-9,
            "{label} {id}: ev_from_node_bb_total pool={} ref={}",
            p.ev_from_node_bb_total,
            r.ev_from_node_bb_total
        );
        for st in 0..4 {
            assert!(
                (p.ev_from_street_bb_total[st] - r.ev_from_street_bb_total[st]).abs() < 1e-9,
                "{label} {id}: ev_from_street_bb_total[{st}] pool={} ref={}",
                p.ev_from_street_bb_total[st],
                r.ev_from_street_bb_total[st]
            );
        }
        assert_eq!(p.won_any_pot_cases, r.won_any_pot_cases, "{label} {id}: won_any");
        assert_eq!(p.went_to_sd_cases, r.went_to_sd_cases, "{label} {id}: went_sd");
        assert_eq!(p.won_at_sd_cases, r.won_at_sd_cases, "{label} {id}: won_sd");
        assert_eq!(p.lost_at_sd_cases, r.lost_at_sd_cases, "{label} {id}: lost_sd");
        match (p.value, r.value) {
            (Some(a), Some(b)) => assert!(
                (a - b).abs() < 1e-9,
                "{label} {id}: value pool={a} ref={b}"
            ),
            (None, None) => {}
            _ => panic!("{label} {id}: value presence pool={:?} ref={:?}", p.value, r.value),
        }
    }
}

fn sum_single_player_results(
    db: &Database,
    reg: &StatRegistry,
    query: &QueryFilter,
    stat_ids: &[&str],
    pids: &[u64],
) -> BTreeMap<String, StatResult> {
    let mut sum_ref: BTreeMap<String, StatResult> = BTreeMap::new();
    for &pid in pids {
        let single = StatEngine::compute_cancellable(
            db,
            reg,
            &Subject::SinglePlayer(pid),
            query,
            stat_ids,
            &|| false,
        )
        .unwrap();
        for (&k, v) in stat_ids.iter().zip(std::iter::repeat(())) {
            let _ = v;
            let sr = &single[k];
            sum_ref
                .entry(k.to_string())
                .and_modify(|acc| {
                    acc.actions += sr.actions;
                    acc.opps += sr.opps;
                    acc.net_bb_total += sr.net_bb_total;
                    acc.ev_net_bb_total += sr.ev_net_bb_total;
                    acc.ev_from_node_bb_total += sr.ev_from_node_bb_total;
                    acc.net_from_node_bb_total += sr.net_from_node_bb_total;
                    for st in 0..4 {
                        acc.ev_from_street_bb_total[st] += sr.ev_from_street_bb_total[st];
                    }
                    acc.net_currency_total += sr.net_currency_total;
                    acc.ev_currency_total += sr.ev_currency_total;
                    acc.won_any_pot_cases += sr.won_any_pot_cases;
                    acc.went_to_sd_cases += sr.went_to_sd_cases;
                    acc.won_at_sd_cases += sr.won_at_sd_cases;
                    acc.lost_at_sd_cases += sr.lost_at_sd_cases;
                    if let Some(sv) = sr.value {
                        if matches!(k, "HANDS" | "HANDS_NO_WALK" | "TEST_EV_FLOP" | "TEST_EV_TURN" | "TEST_EV_RIVER") {
                            acc.value = Some(acc.value.unwrap_or(0.0) + sv);
                        }
                    }
                })
                .or_insert_with(|| sr.clone());
        }
    }
    // Recompute pool frequency / ratio / bb100 for summed ref
    for (k, acc) in sum_ref.iter_mut() {
        if k == "BB_PER_100" {
            acc.value = (acc.opps > 0).then(|| acc.net_bb_total * 100.0 / acc.opps as f64);
        } else if k == "EV_BB_PER_100" {
            acc.value = (acc.opps > 0).then(|| acc.ev_net_bb_total * 100.0 / acc.opps as f64);
        } else if matches!(
            k.as_str(),
            "HANDS" | "HANDS_NO_WALK" | "TEST_EV_FLOP" | "TEST_EV_TURN" | "TEST_EV_RIVER"
        ) {
            // Already summed linearly over `sr.value == Some(x)` from players with opps > 0; stays `None` if all were `None`.
        } else {
            let pct = (acc.opps > 0).then(|| acc.actions as f64 * 100.0 / acc.opps as f64);
            acc.pct = pct;
            acc.value = pct;
        }
    }
    sum_ref
}

fn assert_dist_equal(label: &str, a: &CellDistribution, b: &CellDistribution) {
    assert_eq!(a.stat.opps, b.stat.opps, "{label} stat.opps");
    assert_eq!(a.stat.actions, b.stat.actions, "{label} stat.actions");
    assert!((a.stat.net_bb_total - b.stat.net_bb_total).abs() < 1e-9, "{label} net_bb");
    assert!((a.stat.ev_net_bb_total - b.stat.ev_net_bb_total).abs() < 1e-9, "{label} ev_net");
    assert!(
        (a.stat.ev_from_node_bb_total - b.stat.ev_from_node_bb_total).abs() < 1e-9,
        "{label} ev_node"
    );
    assert_eq!(a.extended.won_hand_cases, b.extended.won_hand_cases, "{label} ext won");
    assert_eq!(a.extended.went_to_sd_cases, b.extended.went_to_sd_cases, "{label} ext wtsd");
    assert_eq!(a.extended.won_at_sd_cases, b.extended.won_at_sd_cases, "{label} ext wsd");
    assert_eq!(a.extended.weak_count, b.extended.weak_count, "{label} weak_count");
    assert_eq!(a.matrix.known_hands, b.matrix.known_hands, "{label} known_hands");
    assert_eq!(a.matrix.unknown_hands, b.matrix.unknown_hands, "{label} unknown_hands");
    for idx in 0..169 {
        assert_eq!(a.matrix.cells[idx].opps, b.matrix.cells[idx].opps, "{label} cell[{idx}].opps");
        assert_eq!(a.matrix.cells[idx].actions, b.matrix.cells[idx].actions, "{label} cell[{idx}].actions");
    }
    assert_eq!(a.histograms.len(), b.histograms.len(), "{label} histograms len");
    for (hi, (ha, hb)) in a.histograms.iter().zip(b.histograms.iter()).enumerate() {
        assert_eq!(ha.total_sized_actions, hb.total_sized_actions, "{label} hist[{hi}] total");
        assert_eq!(ha.buckets.len(), hb.buckets.len(), "{label} hist[{hi}] buckets");
        for (bi, (ba, bb)) in ha.buckets.iter().zip(hb.buckets.iter()).enumerate() {
            assert_eq!(ba.count, bb.count, "{label} hist[{hi}].b[{bi}].count");
        }
    }
    assert_eq!(a.categories.classified_count, b.categories.classified_count, "{label} cat");
    assert_eq!(
        a.postflop_diagram.classified_count, b.postflop_diagram.classified_count,
        "{label} diag"
    );
}

#[test]
fn v5098_pool_parity_across_paths_overlays_tombstones_dist_compare_and_pots() {
    let tmp = TempDir::new("main");
    let mut db = Database::open_or_create(&tmp.0).unwrap();
    for (idx, batch) in build_edge_case_batches().into_iter().enumerate() {
        db.ingest_hands(&format!("batch_{idx}.txt"), batch, vec![])
            .unwrap();
    }

    // Add duplicate hand with NEW hole cards -> live card overlay!
    let bb = UNIT_SCALE * 100;
    let sb = bb / 2;
    let h1_overlay = verify(RawParsedHand {
        room: Room::PokerStars,
        room_hand_id: "h1_6max_cbet".into(),
        tournament_id: None,
        table_name: "C1".into(),
        game_type: GameType::Nlh,
        format: GameFormat::Cash,
        currency: Currency::Usd,
        table_max: 6,
        button_seat: 3,
        timestamp_utc: 1_700_000_100,
        sb_units: sb,
        bb_units: bb,
        ante_units: 0,
        straddle_units: 0,
        buyin_cents: 0,
        bounty_pool_cents: 0,
        buyin_currency: Currency::Usd,
        buyin_known: false,
        tournament_level: 0,
        rake_units: bb / 10,
        splash_fee_units: 0,
        splash_dropped_units: 0,
        jackpot_units: 0,
        cashout_fee_units: 0,
        total_pot_reported: None,
        is_rit: false,
        is_two_boards: false,
        is_bomb_pot: false,
        fixed_short_bb: false,
        seats: vec![
            seat(1, "HeroA", 80 * bb, ""),
            seat(2, "VillB", 45 * bb, "2d 3d"), // revealed via overlay!
            seat(3, "VillC", 120 * bb, ""),
            seat(4, "VillD", 90 * bb, ""),
            seat(5, "VillE", 100 * bb, ""),
            seat(6, "VillF", 25 * bb, ""),
        ],
        events: vec![
            RawEvent::simple(4, Street::Preflop, ActionKind::PostSb, sb),
            RawEvent::simple(5, Street::Preflop, ActionKind::PostBb, bb),
            RawEvent::simple(6, Street::Preflop, ActionKind::Fold, 0),
            RawEvent::simple(1, Street::Preflop, ActionKind::Fold, 0),
            RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
            raise_to(3, Street::Preflop, 25 * bb / 10),
            RawEvent::simple(4, Street::Preflop, ActionKind::Fold, 0),
            RawEvent::simple(5, Street::Preflop, ActionKind::Call, 15 * bb / 10),
            RawEvent::simple(5, Street::Flop, ActionKind::Check, 0),
            RawEvent::simple(3, Street::Flop, ActionKind::Bet, 3 * bb),
            RawEvent::simple(5, Street::Flop, ActionKind::Call, 3 * bb),
            RawEvent::simple(5, Street::Turn, ActionKind::Check, 0),
            RawEvent::simple(3, Street::Turn, ActionKind::Bet, 6 * bb),
            RawEvent::simple(5, Street::Turn, ActionKind::Call, 6 * bb),
            RawEvent::simple(5, Street::River, ActionKind::Check, 0),
            RawEvent::simple(3, Street::River, ActionKind::Bet, 12 * bb),
            RawEvent::simple(5, Street::River, ActionKind::Fold, 0),
            RawEvent::simple(3, Street::River, ActionKind::UncalledReturn, 12 * bb),
            RawEvent::simple(3, Street::Showdown, ActionKind::Collect, 234 * bb / 10),
        ],
        boards: {
            let mut bs = BoardSet::EMPTY;
            bs.set_board(0, &parse_cards("Ad 7c 2s Jh 4d"));
            bs
        },
        raw_text: String::new(),
    });
    let r_ov = db.ingest_hands("overlay.txt", vec![h1_overlay], vec![]).unwrap();
    assert!(r_ov.cards_merged >= 1);

    // Add an 8th segment and rollback its upload -> creates a tombstoned segment!
    let extra_doom = verify(RawParsedHand {
        room: Room::PokerStars,
        room_hand_id: "h_tombstoned".into(),
        tournament_id: None,
        table_name: "Doom".into(),
        game_type: GameType::Nlh,
        format: GameFormat::Cash,
        currency: Currency::Usd,
        table_max: 6,
        button_seat: 1,
        timestamp_utc: 1_700_002_000,
        sb_units: sb,
        bb_units: bb,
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
        total_pot_reported: None,
        is_rit: false,
        is_two_boards: false,
        is_bomb_pot: false,
        fixed_short_bb: false,
        seats: vec![seat(1, "HeroA", 50 * bb, "As Ks"), seat(2, "VillB", 50 * bb, "")],
        events: vec![
            RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, sb),
            RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, bb),
            RawEvent::simple(1, Street::Preflop, ActionKind::Fold, 0),
            RawEvent::simple(2, Street::Preflop, ActionKind::UncalledReturn, bb - sb),
            RawEvent::simple(2, Street::Showdown, ActionKind::Collect, bb),
        ],
        boards: BoardSet::EMPTY,
        raw_text: String::new(),
    });
    let r_tomb = db.ingest_hands("tomb.txt", vec![extra_doom], vec![]).unwrap();
    assert!(db.rollback_upload(r_tomb.upload_id).unwrap());

    assert!(db.segments().len() >= 7);
    let pids = all_player_ids(&db);
    let reg = build_extended_registry();

    // 1A. Path 1 (Zero-replay batch)
    let zero_ids = ["HANDS", "HANDS_NO_WALK", "BB_PER_100", "EV_BB_PER_100", "WTSD", "WWSF", "WSD", "TEST_BB_WALK", "TEST_PKO"];
    // 1B. Path 2 (Selective single-pos, pre_pf, pre_board batches — separated AND combined!)
    let sel_rfi_btn = ["RFI_BTN"];
    let sel_cbet_flop = ["CBET_FLOP"];
    let sel_cbet_river = ["CBET_RIVER"];
    // 1C. Path 3A (Full/broad replay + mixed HANDS + custom Opener/PotType/LineMatch/EV_street/HU)
    let full_ids = [
        "HANDS", "HANDS_NO_WALK", "VPIP", "PFR", "RFI_BTN", "RFI_HU", "THREEBET",
        "CBET_FLOP", "CBET_TURN", "CBET_RIVER", "CHECK_RAISE_FLOP", "AFQ",
        "BB_PER_100", "EV_BB_PER_100", "TEST_OPENER_HAND", "TEST_OPENER_FOLD",
        "TEST_POT_SRP", "TEST_OPEN_FIRST_IN", "TEST_LINE_XST", "TEST_EV_FLOP",
        "TEST_EV_TURN", "TEST_EV_RIVER", "TEST_BB_WALK", "TEST_PKO", "TEST_HU_OPP",
    ];
    let mixed_hands_sel = ["HANDS", "RFI_BTN", "CBET_FLOP"];

    let filters = [
        ("unfiltered", QueryFilter::default()),
        (
            "only_hole_cards",
            QueryFilter {
                only_with_hole_cards: true,
                ..QueryFilter::default()
            },
        ),
        (
            "dec_stack_15_80bb",
            QueryFilter {
                stack_filters: vec![StackFilter::between(
                    StackBasis::EffStackAtDecision,
                    Some(15.0),
                    Some(80.0),
                )],
                ..QueryFilter::default()
            },
        ),
    ];

    for (fname, qf) in &filters {
        for (bname, sids) in [
            ("zero", &zero_ids[..]),
            ("sel_rfi_btn", &sel_rfi_btn[..]),
            ("sel_cbet_flop", &sel_cbet_flop[..]),
            ("sel_cbet_river", &sel_cbet_river[..]),
            ("mixed_hands_sel", &mixed_hands_sel[..]),
            ("full", &full_ids[..]),
        ] {
            let pool = StatEngine::compute_cancellable(&db, &reg, &Subject::AllPlayers, qf, sids, &|| false).unwrap();
            let sref = sum_single_player_results(&db, &reg, qf, sids, &pids);
            assert_stat_results_equal(&format!("7seg/{fname}/{bname}"), sids, &pool, &sref);
        }
    }

    // Also verify compacted 1-segment DB (triggers Path 3B!) matches exact multi-segment pool & ref!
    let tmp_1seg = TempDir::new("1seg");
    let mut db1 = Database::open_or_create(&tmp_1seg.0).unwrap();
    let all_hands: Vec<CanonicalHand> = build_edge_case_batches().into_iter().flatten().collect();
    db1.ingest_hands("single_seg.txt", all_hands, vec![]).unwrap();
    assert_eq!(db1.segments().len(), 1);
    for (fname, qf) in [
        ("unfiltered", QueryFilter::default()),
        (
            "dec_stack_15_80bb",
            QueryFilter {
                stack_filters: vec![StackFilter::between(
                    StackBasis::EffStackAtDecision,
                    Some(15.0),
                    Some(80.0),
                )],
                ..QueryFilter::default()
            },
        ),
    ] {
        let pool1 = StatEngine::compute_cancellable(&db1, &reg, &Subject::AllPlayers, &qf, &full_ids, &|| false).unwrap();
        let pids1 = all_player_ids(&db1);
        let ref1 = sum_single_player_results(&db1, &reg, &qf, &full_ids, &pids1);
        assert_stat_results_equal(&format!("1seg/{fname}"), &full_ids, &pool1, &ref1);
    }

    // 2. Distributions parity + `can_skip_dd_entry` at limit=1, limit=5, limit=0 with tied timestamps & AFQ
    let req_dist = CellDistributionRequest {
        max_sample_hands: 0,
        ..CellDistributionRequest::default()
    };
    for stat_id in ["VPIP", "RFI_BTN", "CBET_FLOP", "AFQ", "TEST_OPEN_FIRST_IN"] {
        let def = match reg.get(stat_id).unwrap() {
            pd_stats::StatDef::Plain(d) => d.clone(),
            _ => unreachable!(),
        };
        for qf in [
            QueryFilter::default(),
            QueryFilter {
                stack_filters: vec![StackFilter::between(
                    StackBasis::EffStackAtDecision,
                    Some(15.0),
                    Some(80.0),
                )],
                ..QueryFilter::default()
            },
        ] {
            let dd0 = InlineDrilldownSpec {
                set: HandSet::Opportunity,
                only_with_hole_cards: false,
                sizing_basis: SizingBasis::AmountToPot,
                is_facing_bet: None,
                limit: 0,
                offset: 0,
            };
            let (d_pool0, h_pool0) = compute_plain_cell_distribution_with_hands_cancellable(
                &db,
                &Subject::AllPlayers,
                &qf,
                &def,
                &req_dist,
                Some(&dd0),
                &|| false,
            )
            .unwrap();
            let h_pool0 = h_pool0.unwrap();

            // Check limit=1 (dd_cap=1) and limit=5 parity against limit=0
            for lim in [1usize, 5usize] {
                let dd_lim = InlineDrilldownSpec { limit: lim, ..dd0 };
                let (d_lim, h_lim) = compute_plain_cell_distribution_with_hands_cancellable(
                    &db,
                    &Subject::AllPlayers,
                    &qf,
                    &def,
                    &req_dist,
                    Some(&dd_lim),
                    &|| false,
                )
                .unwrap();
                let h_lim = h_lim.unwrap();
                assert_dist_equal(&format!("dist/{stat_id}/lim={lim}"), &d_pool0, &d_lim);
                assert_eq!(
                    h_lim.total_count, h_pool0.total_count,
                    "dist/{stat_id}/lim={lim}: dd_matched_total mismatch (double-count or skip bug!)"
                );
                let exp_len = lim.min(h_pool0.hands.len());
                assert_eq!(
                    h_lim.hands.len(),
                    exp_len,
                    "dist/{stat_id}/lim={lim}: returned len"
                );
                for i in 0..exp_len {
                    assert_eq!(
                        (
                            h_lim.hands[i].hand_uid,
                            h_lim.hands[i].player_id,
                            h_lim.hands[i].seat_idx
                        ),
                        (
                            h_pool0.hands[i].hand_uid,
                            h_pool0.hands[i].player_id,
                            h_pool0.hands[i].seat_idx
                        ),
                        "dist/{stat_id}/lim={lim} entry[{i}] order mismatch"
                    );
                }
            }

            // Verify dist matches VM StatEngine identically on stat summary
            let vm_res = StatEngine::compute_cancellable(
                &db,
                &reg,
                &Subject::AllPlayers,
                &qf,
                &[stat_id],
                &|| false,
            )
            .unwrap();
            assert_eq!(d_pool0.stat.opps, vm_res[stat_id].opps, "dist vs vm opps {stat_id}");
            assert_eq!(
                d_pool0.stat.actions, vm_res[stat_id].actions,
                "dist vs vm actions {stat_id}"
            );
        }
    }

    // 3. Cooperative cancellation on both VM and distributions
    let hits_vm = AtomicUsize::new(0);
    let cancelled_vm = AtomicBool::new(false);
    let err_vm = StatEngine::compute_cancellable(&db, &reg, &Subject::AllPlayers, &QueryFilter::default(), &full_ids, &|| {
        if hits_vm.fetch_add(1, Ordering::Relaxed) >= 1 {
            cancelled_vm.store(true, Ordering::Relaxed);
            true
        } else {
            false
        }
    })
    .unwrap_err();
    assert!(matches!(err_vm, StatsError::Cancelled));

    let vpip_def = match reg.get("VPIP").unwrap() {
        pd_stats::StatDef::Plain(d) => d.clone(),
        _ => unreachable!(),
    };
    let hits_dist = AtomicUsize::new(0);
    let err_dist = compute_plain_cell_distribution_with_hands_cancellable(
        &db,
        &Subject::AllPlayers,
        &QueryFilter::default(),
        &vpip_def,
        &req_dist,
        None,
        &|| hits_dist.fetch_add(1, Ordering::Relaxed) >= 1,
    )
    .unwrap_err();
    assert!(matches!(err_dist, StatsError::Cancelled));

    // 4. Parallel Compare sample-hand picking parity: Alias with 2 members in the SAME hand, deterministic across 5 runs
    let hero_a = db.resolve_player_id(Room::PokerStars, "HeroA").unwrap().unwrap();
    let vill_b = db.resolve_player_id(Room::PokerStars, "VillB").unwrap().unwrap();
    let alias_subj = Subject::alias(
        "SameHandDuo",
        vec![AliasMember::unbounded(hero_a), AliasMember::unbounded(vill_b)],
    );
    let sample_stats = ["VPIP", "PFR", "CBET_FLOP"];
    let baseline_samples = collect_stat_sample_uids_batch_cancellable(
        &db,
        &reg,
        &alias_subj,
        &QueryFilter::default(),
        &sample_stats,
        5,
        &|| false,
    )
    .unwrap();
    for run in 0..5 {
        let got = collect_stat_sample_uids_batch_cancellable(
            &db,
            &reg,
            &alias_subj,
            &QueryFilter::default(),
            &sample_stats,
            5,
            &|| false,
        )
        .unwrap();
        assert_eq!(got, baseline_samples, "compare sample run {run} must be deterministic");
    }

    // 5. Pots report 10x repeated determinism across tied hands (`h13_t1`, `h14_t2`, `h15_t3`)
    let mut pots_spec = PotReportSpec::default();
    pots_spec.top_hands_limit = 20;
    let (p0, _) =
        compute_pot_report_with_index_cancellable(&db, &Subject::AllPlayers, "All", &pots_spec, None, &|| false)
            .unwrap();
    let hand_keys = |xs: &[pd_stats::PotTopHand]| -> Vec<(u64, u64, u8, i64)> {
        xs.iter()
            .map(|h| (h.hand_uid, h.player_id, h.seat_idx, h.net_units))
            .collect()
    };
    for run in 1..10 {
        let (pn, _) = compute_pot_report_with_index_cancellable(
            &db,
            &Subject::AllPlayers,
            "All",
            &pots_spec,
            None,
            &|| false,
        )
        .unwrap();
        assert_eq!(hand_keys(&pn.top_won), hand_keys(&p0.top_won), "pots run {run} top_won");
        assert_eq!(hand_keys(&pn.top_lost), hand_keys(&p0.top_lost), "pots run {run} top_lost");
        assert_eq!(
            hand_keys(&pn.largest_pots),
            hand_keys(&p0.largest_pots),
            "pots run {run} largest_pots"
        );
        assert_eq!(
            hand_keys(&pn.biggest_ev_diff),
            hand_keys(&p0.biggest_ev_diff),
            "pots run {run} biggest_ev_diff"
        );
    }
}
