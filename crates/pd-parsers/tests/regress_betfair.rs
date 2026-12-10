use chrono::NaiveDate;
use pd_model::{canonicalize_and_verify, Currency, GameFormat, Room, UNIT_SCALE};
use pd_parsers::{
    archive::split_hands_str, detect_room_hint, group_a::pokerstars::PokerStarsParser,
    parse_hand_auto, RoomParser,
};

const HAND_1: &str = r#"Betfair Hand #262646722181: Tournament #4037367671, $2.45+$2.45+$0.60 USD Hold'em No Limit - Level I (50/100) - 2026/11/08 16:30:01 UTC [2026/11/08 11:30:01 ET]
Table '4037367671 94' 8-max Seat #1 is the button
Seat 1: Player1 (15000 in chips)
Seat 2: Player2 (15000 in chips)
Seat 3: Player3 (15000 in chips)
Seat 4: Player4 (15000 in chips)
Seat 5: Player5 (15000 in chips)
Seat 6: Player6 (15000 in chips)
Seat 7: Hero (15000 in chips)
Seat 8: Player8 (15000 in chips)
Player1: posts the ante 12
Player2: posts the ante 12
Player3: posts the ante 12
Player4: posts the ante 12
Player5: posts the ante 12
Player6: posts the ante 12
Hero: posts the ante 12
Player8: posts the ante 12
Player2: posts small blind 50
Player3: posts big blind 100
*** HOLE CARDS ***
Dealt to Hero [8c 3h]
Player4: folds
Player5: folds
Player6: folds
Hero: folds
Player8: raises 140 to 240
Player1: folds
Player2: folds
Player3: folds
Uncalled bet (140) returned to Player8
Player8 collected 346 from pot
Player8: doesn't show hand
*** SUMMARY ***
Total pot 346 | Rake 0
Seat 1: Player1 (button) folded before Flop (didn't bet)
Seat 2: Player2 (small blind) folded before Flop
Seat 3: Player3 (big blind) folded before Flop
Seat 4: Player4 folded before Flop (didn't bet)
Seat 5: Player5 folded before Flop (didn't bet)
Seat 6: Player6 folded before Flop (didn't bet)
Seat 7: Hero folded before Flop (didn't bet)
Seat 8: Player8 collected (346)
"#;

const HAND_2: &str = r#"Betfair Hand #262646729084: Tournament #4037367671, $2.45+$2.45+$0.60 USD Hold'em No Limit - Level I (50/100) - 2026/11/08 16:30:43 UTC [2026/11/08 11:30:43 ET]
Table '4037367671 94' 8-max Seat #2 is the button
Seat 1: Player1 (14988 in chips)
Seat 2: Player2 (14938 in chips)
Seat 3: Player3 (14888 in chips)
Seat 4: Player4 (14988 in chips)
Seat 5: Player5 (14988 in chips)
Seat 6: Player6 (14988 in chips)
Seat 7: Hero (14988 in chips)
Seat 8: Player8 (15234 in chips)
Player1: posts the ante 12
Player2: posts the ante 12
Player3: posts the ante 12
Player4: posts the ante 12
Player5: posts the ante 12
Player6: posts the ante 12
Hero: posts the ante 12
Player8: posts the ante 12
Player3: posts small blind 50
Player4: posts big blind 100
*** HOLE CARDS ***
Dealt to Hero [8c 7d]
Player5: folds
Player6: folds
Hero: folds
Player8: raises 140 to 240
Player1: folds
Player2: calls 240
Player3: folds
Player4: folds
*** FLOP *** [As Ac 6h]
Player8: bets 400
Player2: folds
Uncalled bet (400) returned to Player8
Player8 collected 726 from pot
Player8: doesn't show hand
*** SUMMARY ***
Total pot 726 | Rake 0
Board [As Ac 6h]
Seat 1: Player1 folded before Flop
Seat 2: Player2 (button) folded on the Flop
Seat 3: Player3 (small blind) folded before Flop
Seat 4: Player4 (big blind) folded before Flop
Seat 5: Player5 folded before Flop
Seat 6: Player6 folded before Flop
Seat 7: Hero folded before Flop
Seat 8: Player8 collected (726)
"#;

#[test]
fn betfair_file_preserves_pko_metadata_and_balances_as_pokerstars() {
    let file = format!("\u{feff}{HAND_1}\n\n{HAND_2}");
    let hands = split_hands_str(&file);
    assert_eq!(hands.len(), 2);

    for (index, hand) in hands.iter().enumerate() {
        assert_eq!(detect_room_hint(hand), "pokerstars");
        assert!(PokerStarsParser.can_parse(hand));
        let raw = parse_hand_auto(hand).expect("parse Betfair hand");
        assert_eq!(raw.room, Room::PokerStars);
        assert_eq!(raw.room_hand_id, ["262646722181", "262646729084"][index]);
        assert_eq!(raw.tournament_id.as_deref(), Some("4037367671"));
        assert_eq!(raw.format, GameFormat::Pko);
        assert_eq!(raw.buyin_cents, 550);
        assert_eq!(raw.bounty_pool_cents, 245);
        assert_eq!(raw.buyin_currency, Currency::Usd);
        assert_eq!(raw.seats.len(), 8);

        let expected_utc = NaiveDate::from_ymd_opt(2026, 11, 8)
            .unwrap()
            .and_hms_opt(16, 30, [1, 43][index])
            .unwrap()
            .and_utc()
            .timestamp();
        assert_eq!(raw.timestamp_utc, expected_utc);

        let canonical = canonicalize_and_verify(raw, (index + 1) as u64, 1).unwrap();
        assert_eq!(canonical.accounting.imbalance_units, 0);
        assert_eq!(
            canonical.accounting.total_collected,
            [346, 726][index] * UNIT_SCALE
        );
        assert_eq!(canonical.players.len(), 8);
    }
}

#[test]
fn betfair_detection_requires_the_complete_header() {
    assert!(!PokerStarsParser.can_parse("BetOnline Hand #1: x"));
    assert!(!PokerStarsParser.can_parse("Player1: Betfair Hand #1"));
    assert!(PokerStarsParser.parse_hand("Betfair Hand #1").is_err());
    assert!(PokerStarsParser.can_parse(HAND_1));
}
