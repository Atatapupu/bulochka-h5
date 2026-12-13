use pd_model::{Room, canonicalize_and_verify};
use pd_parsers::{archive::split_hands_and_summaries_stream, detect_room_hint, parse_hand_auto};

const HAND: &str = "Poker Hand #TM12: Tournament #990, Daily $11 Hold'em No Limit - Level I (50/100) - 2026/06/01 12:00:00 UTC
Table '990 1' 8-max Seat #1 is the button
Seat 1: Hero (2000 in chips)
Seat 2: Opp (2000 in chips)
Hero: posts small blind 50
Opp: posts big blind 100
*** HOLE CARDS ***
Hero: folds
Uncalled bet (50) returned to Opp
Opp collected 100 from pot
*** SUMMARY ***
Total pot 100 | Rake 0";

const SUMMARY: &str = "Tournament #990, Daily $11, Hold'em No Limit
Buy-in: $10 + $1
10 Players
Total Prize Pool: $100
1st : Hero, $65
You finished in 1st place.";

const CLUB_ROUND: &str = "ROUND #101: PLO5 - 2026-06-01 12:00:00
PLO5, SB:0.50 BB:1.00
Table:PLO5: 50-100, 6-max Seat #1 is the dealer.
Seat 1 SB Alpha (100.00 in chips)
Seat 2 BB Bravo (100.00 in chips)
Seat 1 posts small blind 0.50
Seat 2 posts big blind 1.00
*** HOLE CARDS ***
Dealt to Seat 1 [As Ks Qs Js Ts]
Seat 1 folds
Seat 2: returned 0.50
*** SUMMARY ***
Total pot:1.00 Rake:0.00 Pot Count:1
Seat 2 Collects 1.00 from pot";

#[test]
fn audit_clubgg_like_names_are_not_hand_boundaries() {
    for nick in ["ROUND #7", "#7 · A", "#7 · PLO5"] {
        for player in ["Hero", "Opp"] {
            let hand = HAND.replace(player, nick);
            let input = format!("{hand}\n{CLUB_ROUND}\n{hand}");
            let mut hands = Vec::new();
            split_hands_and_summaries_stream(
                input.as_bytes(),
                |h| hands.push(h),
                |_| unreachable!(),
            )
            .unwrap();
            assert_eq!(hands, [hand.as_str(), CLUB_ROUND, hand.as_str()], "{nick} {player}");
            let raw = parse_hand_auto(&hands[0]).unwrap();
            assert_eq!(raw.room, Room::GGPoker);
            assert_eq!(raw.room_hand_id, "TM12");
            assert!(raw.seats.iter().any(|s| s.player_name == nick));
            assert_eq!(canonicalize_and_verify(raw, 1, 1).unwrap().accounting.imbalance_units, 0);
        }
    }
}

#[test]
fn native_clubgg_rounds_survive_streaming_with_or_without_the_preamble() {
    let mut expected = Vec::new();
    for (i, prefix) in [
        "",
        "#101 · PLO5: 50-100\n",
        "Hand Detail\n",
        "========== 101 ==========\nHand Detail\n#101 · PLO5\n",
        "",
    ]
    .iter()
    .enumerate()
    {
        let id = (101 + i).to_string();
        let raw = format!("{prefix}{CLUB_ROUND}").replace("101", &id);
        let parsed = parse_hand_auto(&raw).unwrap();
        assert_eq!(parsed.room, Room::ClubGG);
        assert_eq!(parsed.room_hand_id, id);
        let verified = canonicalize_and_verify(parsed, 1, 1).unwrap();
        assert_eq!(verified.accounting.imbalance_units, 0);
        expected.push(raw);
    }
    let input = expected.join("\n\n");
    let mut hands = Vec::new();
    let n =
        split_hands_and_summaries_stream(input.as_bytes(), |h| hands.push(h), |_| unreachable!())
            .unwrap();
    assert_eq!(n, expected.len());
    assert_eq!(hands, expected);
}

#[test]
fn gg_summary_after_hand_is_emitted_separately_in_both_stream_orders() {
    for input in [
        format!("{HAND}\n\n{SUMMARY}"),
        format!("{SUMMARY}\n\n{HAND}"),
        format!("{HAND}\r\n\u{feff}{SUMMARY}\r\n{HAND}"),
    ] {
        let mut hands = Vec::new();
        let mut summaries = Vec::new();
        let n = split_hands_and_summaries_stream(
            input.as_bytes(),
            |h| hands.push(h),
            |s| summaries.push(s),
        )
        .unwrap();
        assert_eq!(n, input.matches("Poker Hand #TM12").count());
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].tournament_id, "990");
        assert_eq!(summaries[0].hero_prize_cents, Some(6500));
        assert!(hands.iter().all(|h| h == HAND));
    }
}

#[test]
fn in_hand_tournament_lines_do_not_start_summaries() {
    let raw = "#Game No : 123\n***** 888poker Hand History for Game 123 *****\nTournament #990, $11 - Table #1\nSeat 1: Ann (5000)\n";
    let mut hands = Vec::new();
    split_hands_and_summaries_stream(
        raw.as_bytes(),
        |h| hands.push(h),
        |_| panic!("888 tournament metadata is part of the hand"),
    )
    .unwrap();
    assert_eq!(hands, [raw.trim_end()]);
}

#[test]
fn ps_dialect_room_prefix_wins_over_generic_headers_and_fee_columns() {
    for (prefix, room) in [
        ("ppP_", Room::PPPoker),
        ("PDOM_", Room::Pokerdom),
        ("xpk_", Room::XPoker),
        ("Vbet_", Room::VBet),
        ("wPtG_", Room::WptGlobal),
    ] {
        for header in [
            "PokerStars Hand #12",
            "PokerStars Game #12",
            "Poker Hand #12",
        ] {
            for table in ["Table", "Table:"] {
                let raw = HAND
                    .replace("Poker Hand #TM12", header)
                    .replace("Table '990", &format!("{table} '{prefix}990"));
                assert_eq!(
                    detect_room_hint(&raw),
                    room.as_str(),
                    "{header} / {table} / {prefix}"
                );
                let parsed = parse_hand_auto(&raw).unwrap();
                assert_eq!(parsed.room, room);
                let verified = canonicalize_and_verify(parsed, 1, 1).unwrap();
                assert_eq!(verified.accounting.imbalance_units, 0);
            }
        }
    }

    let converted = HAND.replace("Poker Hand #TM12", "PokerStars Hand #12") + " | Jackpot 0";
    assert_eq!(detect_room_hint(&converted), Room::GGPoker.as_str());
    let pdom = converted.replace("Table '990", "Table 'PDOM_990");
    assert_eq!(detect_room_hint(&pdom), Room::Pokerdom.as_str());
}

#[test]
fn usdt_symbol_does_not_override_a_converted_room_prefix() {
    let converted = HAND
        .replace("Poker Hand #TM12", "PokerStars Hand #12")
        .replace("Table '990", "Table 'PPP_990")
        .replace("Daily $11", "Daily ₮11");
    assert_eq!(detect_room_hint(&converted), Room::PPPoker.as_str());
    assert_eq!(parse_hand_auto(&converted).unwrap().room, Room::PPPoker);
}

#[test]
fn converted_game_headers_route_to_the_same_room_as_hand_headers() {
    let mut wrong_rooms = Vec::new();
    for (prefix, room) in [
        ("GG ", Room::GGPoker),
        ("CPR_", Room::CoinPoker),
        ("CGG_", Room::ClubGG),
        ("SPMA_", Room::Suprema),
        ("WPN_", Room::Wpn),
        ("IP_", Room::IPoker),
        ("CHC_", Room::Chico),
    ] {
        for header in ["PokerStars Hand #12", "PokerStars Game #12"] {
            let raw = HAND
                .replace("Poker Hand #TM12", header)
                .replace("Table '990", &format!("Table '{prefix}990"));
            let hint = detect_room_hint(&raw);
            if hint != room.as_str() {
                wrong_rooms.push((header, prefix, hint));
                continue;
            }
            let parsed = parse_hand_auto(&raw).unwrap();
            assert_eq!(parsed.room, room, "{header} / {prefix}");
            assert_eq!(parsed.room_hand_id, "12");
        }
    }
    assert!(wrong_rooms.is_empty(), "{wrong_rooms:?}");
}

#[test]
fn ps_dialect_table_colon_preserves_name_size_and_button() {
    for prefix in [
        "Poker Hand #TM12",
        "PokerStars Hand #12",
        "CoinPoker Hand #12",
    ] {
        let raw = HAND.replace("Poker Hand #TM12", prefix).replace(
            "Table '990 1' 8-max Seat #1",
            "Table: 'Pat's' 6-max Seat #2",
        );
        let parsed = parse_hand_auto(&raw).unwrap();
        assert_eq!(parsed.table_name, "Pat's", "{prefix}");
        assert_eq!((parsed.table_max, parsed.button_seat), (6, 2), "{prefix}");
    }
}

#[test]
fn table_name_can_contain_quotes_and_seat_metadata() {
    let raw = HAND
        .replace("Poker Hand #TM12", "Pokerdom Hand #12")
        .replace("Table '990 1'", "Table 'Pat's 6-max Seat #3'");
    let parsed = parse_hand_auto(&raw).unwrap();
    assert_eq!(parsed.table_name, "Pat's 6-max Seat #3");
    assert_eq!((parsed.table_max, parsed.button_seat), (8, 1));
}

#[test]
fn non_ascii_space_before_table_size_is_safe() {
    let raw = HAND
        .replace("Poker Hand #TM12", "VBet Hand #12")
        .replace("' 8-max", "'\u{00a0}8-max");
    let parsed = parse_hand_auto(&raw).unwrap();
    assert_eq!((parsed.table_max, parsed.button_seat), (8, 1));
}

#[test]
fn large_gg_payout_list_does_not_hide_the_hero_result() {
    use std::fmt::Write;
    let mut text = String::from("Tournament #771, Daily $11\nBuy-in: $10+$1\n30000 Players\n");
    for rank in 1..4000 {
        writeln!(text, "{rank}th : Player{rank}, $20.00").unwrap();
    }
    text.push_str("4000th : Hero, $12.50\nYou finished in 4000th place.\n");
    let mut summaries = Vec::new();
    let n = split_hands_and_summaries_stream(
        text.as_bytes(),
        |_| panic!("standalone summary is not a hand"),
        |s| summaries.push(s),
    )
    .unwrap();
    assert_eq!(n, 0);
    assert_eq!(summaries.len(), 1);
    assert_eq!(summaries[0].hero_place, Some(4000));
    assert_eq!(summaries[0].hero_prize_cents, Some(1250));

    // If the only matching payout row was dropped, never invent an unpaid finish.
    let alias = text.replace("Hero,", "SomeOtherName,");
    let input = format!("{alias}\n{SUMMARY}");
    let mut summaries = Vec::new();
    split_hands_and_summaries_stream(input.as_bytes(), |_| unreachable!(), |s| summaries.push(s))
        .unwrap();
    assert_eq!(summaries.len(), 2);
    assert_eq!(summaries[0].hero_place, Some(4000));
    assert_eq!(summaries[0].hero_prize_cents, None);
    assert_eq!(summaries[1].hero_prize_cents, Some(6500));
}

#[test]
fn clubgg_round_action_verbs_and_table_calls_bets_do_not_mis_split() {
    for line_nick in [
        "ROUND #7: doesn't show hand",
        "ROUND #7: sits out",
        "ROUND #7: STRADDLE $2",
    ] {
        let hand = format!("{HAND}\n{line_nick}");
        let input = format!("{hand}\n{CLUB_ROUND}\n{hand}");
        let mut hands = Vec::new();
        split_hands_and_summaries_stream(
            input.as_bytes(),
            |h| hands.push(h),
            |_| unreachable!(),
        )
        .unwrap();
        assert_eq!(hands, [hand.as_str(), CLUB_ROUND, hand.as_str()], "{line_nick}");
    }

    let cgg_hand = format!(
        "#1894398830 · calls & bets: 50-100\n{CLUB_ROUND}"
    );
    let mut split_cgg = Vec::new();
    split_hands_and_summaries_stream(
        cgg_hand.as_bytes(),
        |h| split_cgg.push(h),
        |_| unreachable!(),
    )
    .unwrap();
    assert_eq!(split_cgg.len(), 1);
    assert!(split_cgg[0].starts_with("#1894398830 · calls & bets: 50-100"));

    // Parenthesized blinds after bare game words never fabricate a tournament buy-in.
    let pb = pd_parsers::tournament_meta::parse_tournament_buyin(
        "Tournament #991, Hold'em No Limit ($1 / $2)",
    );
    assert!(!pb.known, "blinds-only title must keep buyin unknown: {pb:?}");
}
