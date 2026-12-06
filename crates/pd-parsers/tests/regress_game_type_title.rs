use pd_model::GameType;
use pd_parsers::group_a::ps_common::detect_game_type;

// PSG-3: "plo" inside another word of the tournament title must not make Omaha.
#[test]
fn title_with_plo_inside_word_stays_holdem() {
    let h = "Tournament #555001, Sunday Explosion $10 Hold'em No Limit - Level5(100/200(25))";
    assert_eq!(detect_game_type(h), GameType::Nlh);
    let h = "Tournament #555002, Deploy Series $5 Hold'em No Limit - Level1(10/20)";
    assert_eq!(detect_game_type(h), GameType::Nlh);
    let h = "Tournament #555003, Sunday Explosion $10 Hold'em No Limit - Level5(100/200(25))";
    assert_eq!(detect_game_type(&h.to_uppercase()), GameType::Nlh);
}

// PSG-3: real Omaha headers keep their detection.
#[test]
fn real_omaha_headers_still_detected() {
    assert_eq!(detect_game_type("Hand #1: Omaha Pot Limit ($0.50/$1)"), GameType::Plo4);
    assert_eq!(detect_game_type("Hand #1: PLO ($0.50/$1)"), GameType::Plo4);
    assert_eq!(detect_game_type("Hand #1: PLO4 ($0.50/$1)"), GameType::Plo4);
    assert_eq!(detect_game_type("Tournament #1, Sunday PLO $10 Pot Limit - Level1"), GameType::Plo4);
    assert_eq!(detect_game_type("Hand #1: Omaha Hi/Lo Pot Limit ($1/$2)"), GameType::Plo4);
    assert_eq!(detect_game_type("Hand #1: PLO5 ($1/$2)"), GameType::Plo5);
    assert_eq!(detect_game_type("Hand #1: 5 Card Omaha Pot Limit"), GameType::Plo5);
    assert_eq!(detect_game_type("Hand #1: PLO6 ($1/$2)"), GameType::Plo6);
    assert_eq!(detect_game_type("Hand #1: 6-Card Omaha Pot Limit"), GameType::Plo6);
    assert_eq!(detect_game_type("Hand #1: 6+ Hold'em No Limit"), GameType::ShortDeck);
}

fn winamax_tourney(title: &str) -> String {
    format!(
        "Winamax Poker - Tournament \"{title}\" buyIn: 0.90\u{20ac} + 0.10\u{20ac} level: 1 - HandId: #7001-5-1768471200 - Holdem no limit (10/20) - 2026/01/15 10:00:00 UTC
Table: '{title}(7001)#005' 6-max (real money) Seat #1 is the button
Seat 1: Ann (5000)
Seat 2: Bob (5000)
Seat 3: Cat (5000)
*** ANTE/BLINDS ***
Bob posts small blind 10
Cat posts big blind 20
Dealt to Ann [Ah Ad]
*** PRE-FLOP ***
Ann raises 20 to 40
Bob folds
Cat folds
Ann collected 70 from pot
*** SUMMARY ***
Total pot 70 | No rake
Seat 1: Ann (button) won 70
"
    )
}

// PSG-3, same check in the shared detector of the other rooms: a Winamax tournament named
// "Explosion" is still a Hold'em tournament.
#[test]
fn winamax_title_with_plo_inside_word_stays_holdem() {
    use pd_parsers::group_b::common::detect_game_type as detect_b;
    let control = pd_parsers::parse_hand_auto(&winamax_tourney("Sunday Special")).unwrap();
    assert_eq!(control.game_type, GameType::Nlh);
    let hand = pd_parsers::parse_hand_auto(&winamax_tourney("Sunday Explosion")).unwrap();
    assert_eq!(hand.game_type, GameType::Nlh);
    assert_eq!(
        detect_b("Tournament \"Deploy Series\" buyIn: 9\u{20ac} + 1\u{20ac} level: 1 - Holdem no limit (10/20)"),
        GameType::Nlh
    );
}

// PSG-3: the shared detector keeps real Omaha names.
#[test]
fn shared_detector_keeps_real_omaha_names() {
    use pd_parsers::group_b::common::detect_game_type as detect_b;
    assert_eq!(detect_b("Omaha pot limit (0.50/1)"), GameType::Plo4);
    assert_eq!(detect_b("PLO, SB:0.50 BB:1.00"), GameType::Plo4);
    assert_eq!(detect_b("PLO5, SB:0.50 BB:1.00 Ante:0.20"), GameType::Plo5);
    assert_eq!(detect_b("ROUND PLO6 - 2026-10-30 01:02:02"), GameType::Plo6);
    assert_eq!(detect_b("5 Card Omaha pot limit"), GameType::Plo5);
}
