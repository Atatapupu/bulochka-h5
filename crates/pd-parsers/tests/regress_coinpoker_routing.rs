use pd_model::{canonicalize_and_verify, Room, UNIT_SCALE};
use pd_parsers::{
    detect_room_hint,
    group_a::{coinpoker::CoinPokerParser, ggpoker::GGPokerParser, pokerstars::PokerStarsParser},
    parse_hand_auto, RoomParser,
};

const NUMERIC_TABLE_MTT: &str = r#"PokerStars Hand #201248400060: Tournament #109601, $11 Mini Event PKO Hold'em No Limit - Level I (125/250) - 2026/10/07 20:10:28 UTC
Table '109601' 7-max Seat #1 is the button
Seat 1: abcd1234 (1,000 in chips)
Seat 2: Hero (1,000 in chips)
Hero: posts small blind 125
abcd1234: posts big blind 250
*** HOLE CARDS ***
Dealt to Hero [As Kd]
Hero: folds
abcd1234 collected 375 from pot
*** SUMMARY ***
Total pot 375 | Rake 0
Seat 1: abcd1234 (big blind) collected (375)
Seat 2: Hero (small blind) (button) folded before Flop
"#;

fn assert_coinpoker(text: &str) {
    assert!(CoinPokerParser.can_parse(text));
    assert_eq!(detect_room_hint(text), "coinpoker");
    let raw = parse_hand_auto(text).expect("parse converted CoinPoker MTT");
    assert_eq!(raw.room, Room::CoinPoker);
    assert_eq!(raw.tournament_id.as_deref(), Some("109601"));
    let canonical = canonicalize_and_verify(raw, 1, 1).expect("verify converted CoinPoker MTT");
    assert_eq!(canonical.accounting.imbalance_units, 0);
    assert_eq!(canonical.accounting.total_collected, 375 * UNIT_SCALE);
}

#[test]
fn numeric_table_matching_tournament_routes_to_coinpoker() {
    assert_coinpoker(NUMERIC_TABLE_MTT);
}

#[test]
fn gg_style_footer_does_not_override_numeric_coinpoker_identity() {
    let hand = NUMERIC_TABLE_MTT.replace(
        "Total pot 375 | Rake 0",
        "Total pot 375 | Rake 0 | Jackpot 0 | Bingo 0 | Fortune 0 | Tax 0",
    );
    assert!(GGPokerParser::new().can_parse(&hand));
    assert_coinpoker(&hand);
}

#[test]
fn numeric_rule_rejects_regular_pokerstars_and_non_tournaments() {
    let regular_ps = NUMERIC_TABLE_MTT.replace("Table '109601'", "Table '109601 1'");
    assert!(!CoinPokerParser.can_parse(&regular_ps));
    assert_eq!(parse_hand_auto(&regular_ps).unwrap().room, Room::PokerStars);

    let marked = NUMERIC_TABLE_MTT.replace("Hero", "Player_GG");
    assert!(!CoinPokerParser.can_parse(&marked));

    let cash = NUMERIC_TABLE_MTT.replace(
        "Tournament #109601, $11 Mini Event PKO Hold'em No Limit - Level I (125/250)",
        "Hold'em No Limit ($0.50/$1.00 USD)",
    );
    assert!(!CoinPokerParser.can_parse(&cash));
    assert!(PokerStarsParser.can_parse(&cash));
    assert_eq!(parse_hand_auto(&cash).unwrap().room, Room::PokerStars);
}
