use chrono::NaiveDate;
use pd_model::{canonicalize_and_verify, Currency, GameFormat, Room, UNIT_SCALE};
use pd_parsers::{
    detect_room_hint,
    group_a::{ggpoker::GGPokerParser, pokerstars::PokerStarsParser},
    group_b::wpt::WptParser,
    parse_hand_auto, RoomParser,
};

const WPTG_HAND: &str = r#"PokerStars Hand #6590210111788027636: Tournament #659021, ¥11 Midnight Bounty Baby Hold'em No Limit - Level X (500/1000) - 2026/08/29 21:20:36 MSK [2026/08/29 14:20:36 ET]
Table 'WPTG_239021 11' 8-max Seat #6 is the button
Seat 1: Player1 (18061 in chips, ¥5.00 bounty)
Seat 2: Player2 (41173 in chips, ¥10.00 bounty)
Seat 3: Player3 (144554 in chips, ¥13.75 bounty)
Seat 4: Player4 (35176 in chips, ¥5.00 bounty)
Seat 5: Player5 (100406 in chips, ¥7.50 bounty)
Seat 6: Player6 (209624 in chips, ¥15.00 bounty)
Seat 7: Player7 (21877 in chips, ¥5.00 bounty)
Seat 8: Player8 (52411 in chips, ¥7.50 bounty)
Player1: posts the ante 150
Player2: posts the ante 150
Player3: posts the ante 150
Player4: posts the ante 150
Player5: posts the ante 150
Player6: posts the ante 150
Player7: posts the ante 150
Player8: posts the ante 150
Player7: posts small blind 500
Player8: posts big blind 1000
*** HOLE CARDS ***
Player1: folds
Player2: folds
Player3: raises 1258 to 2258
Player4: folds
Player5: folds
Player6: calls 2258
Player7: folds
Player8: calls 1258
*** FLOP *** [2d Qd Kh]
Player8: checks
Player3: checks
Player6: checks
*** TURN *** [2d Qd Kh] [Kd]
Player8: bets 4830
Player3: calls 4830
Player6: folds
*** RIVER *** [2d Qd Kh Kd] [Td]
Player8: bets 13963
Player3: raises 46060 to 60023
Player8: calls 31210 and is all-in
Uncalled bet (14850) returned to Player3
*** SHOW DOWN ***
Player3: shows [Ts Th]
Player8: shows [Ad 5c]
Player3 collected 108480 from pot
Player3 wins ¥3.75 for eliminating Player8 and their own bounty increases by ¥3.75 to ¥17.50
Player8 finished the tournament in 348th place
*** SUMMARY ***
Total pot 108480 | Rake 0
Board [2d Qd Kh Kd Td]
Seat 1: Player1 folded before Flop
Seat 2: Player2 folded before Flop
Seat 3: Player3 showed [Ts Th] and won (108480)
Seat 4: Player4 folded before Flop
Seat 5: Player5 folded before Flop
Seat 6: Player6 (button) folded on the Turn
Seat 7: Player7 (small blind) folded before Flop
Seat 8: Player8 (big blind) showed [Ad 5c] and lost
"#;

#[test]
fn wptg_table_routes_to_wpt_with_exact_pko_metadata_and_accounting() {
    assert_eq!(detect_room_hint(WPTG_HAND), "wpt");
    assert!(!PokerStarsParser.can_parse(WPTG_HAND));
    assert!(!GGPokerParser::new().can_parse(WPTG_HAND));
    assert!(WptParser.can_parse(WPTG_HAND));

    let raw = parse_hand_auto(WPTG_HAND).expect("parse WPTG hand");
    assert_eq!(raw.room, Room::WptGlobal);
    assert_eq!(raw.room_hand_id, "6590210111788027636");
    assert_eq!(raw.tournament_id.as_deref(), Some("659021"));
    assert_eq!(raw.format, GameFormat::Pko);
    assert_eq!(raw.tournament_level, 10);
    assert_eq!(raw.buyin_cents, 1100);
    assert_eq!(raw.buyin_currency, Currency::Cny);
    assert_eq!(raw.seats.len(), 8);
    assert_eq!(raw.seats[0].bounty, 5 * UNIT_SCALE);
    assert_eq!(raw.seats[2].bounty, 137_500);

    let expected_utc = NaiveDate::from_ymd_opt(2026, 8, 29)
        .unwrap()
        .and_hms_opt(18, 20, 36)
        .unwrap()
        .and_utc()
        .timestamp();
    assert_eq!(raw.timestamp_utc, expected_utc);

    let canonical = canonicalize_and_verify(raw, 1, 1).expect("verify WPTG hand");
    assert_eq!(canonical.accounting.imbalance_units, 0);
    assert_eq!(canonical.accounting.total_collected, 108_480 * UNIT_SCALE);
    assert_eq!(canonical.accounting.total_returned, 14_850 * UNIT_SCALE);
    assert_eq!(canonical.players.len(), 8);
}

#[test]
fn wpt_prefixes_do_not_change_pokerstars_routing() {
    for prefix in ["WPTG_", "WPT_", "PKNG_"] {
        let hand = WPTG_HAND.replace("WPTG_", prefix);
        assert_eq!(parse_hand_auto(&hand).unwrap().room, Room::WptGlobal, "{prefix}");
    }

    let regular_ps = WPTG_HAND.replace("WPTG_239021 11", "659021 94");
    assert_eq!(detect_room_hint(&regular_ps), "pokerstars");
    assert_eq!(parse_hand_auto(&regular_ps).unwrap().room, Room::PokerStars);
}
