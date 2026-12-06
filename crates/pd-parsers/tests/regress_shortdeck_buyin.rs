use pd_model::GameType;
use pd_parsers::group_b::common::detect_game_type;

fn ps_tourney(id: u32, header_mid: &str, table: &str) -> String {
    format!(
        "PokerStars Hand #{id}: Tournament #7701, {header_mid} - Level I (100/200) - 2026/01/15 10:00:00 UTC
Table '{table} 1' 6-max Seat #1 is the button
Seat 1: Ann (5000 in chips)
Seat 2: Bob (5000 in chips)
Bob: posts small blind 100
Ann: posts big blind 200
*** HOLE CARDS ***
Dealt to Ann [Ah Ad]
Bob: folds
Uncalled bet (100) returned to Ann
Ann collected 200 from pot
*** SUMMARY ***
Total pot 200 | Rake 0
"
    )
}

// PWC-1: a buy-in such as $16+$1.60 must not make a Hold'em hand Short Deck.
#[test]
fn buyin_with_six_plus_is_not_short_deck() {
    for s in [
        "Tournament #7701, $16+$1.60 USD Hold'em No Limit",
        "Tournament #7702, $6+$0.60 USD Hold'em No Limit",
        "Tournament #7703, 26+2.50 Hold'em No Limit",
    ] {
        assert_eq!(detect_game_type(s), GameType::Nlh, "{s}");
    }
}

// PWC-1: the same through the full parse path of a Chico and a WPT table.
#[test]
fn chico_and_wpt_buyin_hands_parse_as_nlh() {
    let a = pd_parsers::parse_hand_auto(&ps_tourney(8101, "$16+$1.60 USD Hold'em No Limit", "CHC_7701")).unwrap();
    assert_eq!(a.game_type, GameType::Nlh);
    let b = pd_parsers::parse_hand_auto(&ps_tourney(8102, "$6+$0.60 USD Hold'em No Limit", "WPT_7702")).unwrap();
    assert_eq!(b.game_type, GameType::Nlh);
}

// PWC-1: real short deck markers are still detected.
#[test]
fn real_short_deck_names_are_still_detected() {
    for s in [
        "Short Deck Hold'em No Limit",
        "6+ Hold'em No Limit ($1/$2)",
        "Six Plus Hold'em",
        "Tournament #7704, $16+$1.60 USD 6+ Hold'em No Limit",
    ] {
        assert_eq!(detect_game_type(s), GameType::ShortDeck, "{s}");
    }
}

// PWC-1: other buy-in spellings where 6+ is part of the amount.
#[test]
fn six_plus_inside_an_amount_is_not_short_deck() {
    for s in [
        "Tournament #7705, \u{20ac}6+\u{20ac}0.60 EUR Hold'em No Limit",
        "Tournament #7706, 6+0.60 Hold'em No Limit",
        "Tournament #7707, 106+9 Hold'em No Limit",
    ] {
        assert_eq!(detect_game_type(s), GameType::Nlh, "{s}");
    }
}

// PWC-1: 6+ as a game marker keeps meaning Short Deck without the word Hold'em after it.
#[test]
fn six_plus_as_a_game_marker_is_still_short_deck() {
    for s in [
        "6+ No Limit ($1/$2)",
        "NLH 6+ Ante 0.25",
        "Hold'em 6+, No Limit",
        "Tournament #7708, $11+$1 USD 6+ No Limit",
    ] {
        assert_eq!(detect_game_type(s), GameType::ShortDeck, "{s}");
    }
}
