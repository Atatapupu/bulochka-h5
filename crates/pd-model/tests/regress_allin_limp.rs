use pd_model::*;

const BB: i64 = 10_000;

fn hand(limp: RawEvent) -> CanonicalHand {
    let seats = [(1u8, 50 * BB), (2, 50 * BB), (3, 50 * BB), (4, BB)];
    let events = vec![
        RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, BB / 2),
        RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, BB),
        limp,
        RawEvent::simple(1, Street::Preflop, ActionKind::Fold, 0),
        RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
        RawEvent::simple(3, Street::Preflop, ActionKind::Check, 0),
        RawEvent::simple(3, Street::Showdown, ActionKind::Collect, 2 * BB + BB / 2),
    ];
    let mut bs = BoardSet::EMPTY;
    let cs: Vec<Card> = ["2c", "7d", "9h", "Jc", "Qs"]
        .iter()
        .map(|s| Card::parse(s).unwrap())
        .collect();
    bs.set_board(0, &cs);
    canonicalize_and_verify(
        RawParsedHand {
            room: Room::PokerStars,
            room_hand_id: "1".into(),
            tournament_id: None,
            table_name: "T".into(),
            game_type: GameType::Nlh,
            format: GameFormat::Cash,
            currency: Currency::Usd,
            table_max: 10,
            button_seat: 1,
            timestamp_utc: 1_745_000_000,
            sb_units: BB / 2,
            bb_units: BB,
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
            seats: seats
                .iter()
                .map(|&(no, st)| RawSeat {
                    seat_no: no,
                    player_name: format!("P{no}"),
                    starting_stack: st,
                    bounty: 0,
                    hole_cards: HoleCards::EMPTY,
                    is_hero: false,
                    is_sitting_out: false,
                    showed_hand: false,
                    mucked_hand: false,
                })
                .collect(),
            events,
            boards: bs,
            raw_text: "x".into(),
        },
        1,
        1,
    )
    .expect("hand canonicalizes")
}

fn flags(h: &CanonicalHand, seat: u8) -> u64 {
    h.players
        .iter()
        .find(|p| p.rec.seat_no == seat)
        .unwrap()
        .rec
        .preflop_flags
}

fn check(h: &CanonicalHand) {
    assert_ne!(flags(h, 4) & pf_flags::LIMP, 0, "limper must have LIMP");
    for seat in [1u8, 2] {
        let f = flags(h, seat);
        assert_eq!(f & (pf_flags::RFI_OPP | pf_flags::LIMP_OPP), 0, "seat {seat}");
    }
}

// MOD-1: an all-in that only matches the BB is a limp, like a Call
#[test]
fn allin_equal_to_bb_is_limp() {
    let mut e = RawEvent::simple(4, Street::Preflop, ActionKind::AllIn, BB);
    e.is_allin_marked = true;
    check(&hand(e));
}

// MOD-1: control, the Call spelling of the same action
#[test]
fn call_allin_equal_to_bb_is_limp() {
    let mut e = RawEvent::simple(4, Street::Preflop, ActionKind::Call, BB);
    e.is_allin_marked = true;
    check(&hand(e));
}
