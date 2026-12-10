use pd_model::{canonicalize_and_verify, Currency, GameFormat, Room, UNIT_SCALE};
use pd_parsers::{
    detect_room_hint,
    group_a::{ggpoker::GGPokerParser, pokerstars::PokerStarsParser},
    group_b::pppoker::PPPokerParser,
    parse_hand_auto, RoomParser,
};

const SIDE_POT_HAND: &str = r#"PokerStars Hand #32599540001388: Tournament #3259954, $2 USD Hold'em No Limit - Level (20000/40000) - 2026/02/10 17:15:19 UTC
Table 'PPP_3259954 0' 8-max Seat #3 is the button
Seat 1: Player1 (320988 in chips)
Seat 2: Player2 (998 in chips)
Seat 3: Player3 (253700 in chips)
Seat 4: Player4 (1390507 in chips)
Seat 5: Player5 (729145 in chips)
Seat 7: Hero (577586 in chips)
Seat 8: Player8 (526100 in chips)
Player1: posts the ante 5000
Player2: posts the ante 998
Player3: posts the ante 5000
Player4: posts the ante 5000
Player5: posts the ante 5000
Hero: posts the ante 5000
Player8: posts the ante 5000
Player4: posts small blind 20000
Player5: posts big blind 40000 and is all-in
*** HOLE CARDS ***
Dealt to Hero [Qh Jd]
Hero: folds
Player8: folds
Player1: raises 275988 to 315988 and is all-in
Player3: folds
Player4: raises 1069519 to 1385507 and is all-in
Player5: folds
Uncalled bet (1069519) returned to Player4
*** FLOP *** [Qs 7d Th]
*** TURN *** [Qs 7d Th] [4d]
*** RIVER *** [Qs 7d Th 4d] [5h]
*** SHOW DOWN ***
Player4: shows [9s 9d] (a pair of Nines)
Player1: shows [As 6c] (high card Ace)
Player4 collected 695988 from side pot
Player2: shows [8s 7h] (a pair of Sevens)
Player4 collected 6986 from main pot
*** SUMMARY ***
Total pot 702974 Main pot 6986. Side pot 695988. | Rake 0
Board [Qs 7d Th 4d 5h]
Seat 1: Player1 showed [As 6c] and lost with high card Ace
Seat 2: Player2 showed [8s 7h] and lost with a pair of Sevens
Seat 3: Player3 (button) folded before Flop (didn't bet)
Seat 4: Player4 (small blind) showed [9s 9d] and won (702974) with a pair of Nines
Seat 5: Player5 (big blind) folded before Flop
Seat 7: Hero folded before Flop (didn't bet)
Seat 8: Player8 folded before Flop (didn't bet)
"#;

const SPLIT_POT_HAND: &str = r#"PokerStars Hand #92483500000053: Tournament #9248350, Freeroll Hold'em No Limit - Level (25/50) - 2026/07/01 12:07:28 UTC
Table 'PPP_9248350 0' 8-max Seat #5 is the button
Seat 1: Player1 (4900 in chips)
Seat 2: Player2 (4925 in chips)
Seat 3: Player3 (6053 in chips)
Seat 4: Player4 (4800 in chips)
Seat 5: Player5 (5350 in chips)
Seat 6: Player6 (5075 in chips)
Seat 7: Hero (3897 in chips)
Seat 8: Player8 (4920 in chips)
Player6: posts small blind 25
Hero: posts big blind 50
*** HOLE CARDS ***
Dealt to Hero [9c 7c]
Player8: calls 50
Player1: folds
Player2: folds
Player3: folds
Player4: folds
Player5: folds
Player6: calls 25
Hero: checks
*** FLOP *** [Tc 4h Ts]
Player6: checks
Hero: checks
Player8: checks
*** TURN *** [Tc 4h Ts] [Kd]
Player6: checks
Hero: checks
Player8: checks
*** RIVER *** [Tc 4h Ts Kd] [9d]
Player6: checks
Hero: checks
Player8: checks
*** SHOW DOWN ***
Player6: shows [Js 7d] (a pair of Tens)
Hero: shows [9c 7c] (two pair, Tens and Nines)
Player8: shows [Qs 9h] (two pair, Tens and Nines)
Hero collected 75 from pot
Player8 collected 75 from pot
*** SUMMARY ***
Total pot 150 | Rake 0
Board [Tc 4h Ts Kd 9d]
Seat 1: Player1 folded before Flop
Seat 2: Player2 folded before Flop
Seat 3: Player3 folded before Flop
Seat 4: Player4 folded before Flop
Seat 5: Player5 (button) folded before Flop (didn't bet)
Seat 6: Player6 (small blind) showed [Js 7d] and lost with a pair of Tens
Seat 7: Hero (big blind) showed [9c 7c] and won (75) with two pair, Tens and Nines
Seat 8: Player8 showed [Qs 9h] and won (75) with two pair, Tens and Nines
"#;

#[test]
fn pppoker_side_pot_has_canonical_identity_and_exact_accounting() {
    assert_eq!(detect_room_hint(SIDE_POT_HAND), "pppoker");
    assert!(PPPokerParser.can_parse(SIDE_POT_HAND));
    assert!(!PokerStarsParser.can_parse(SIDE_POT_HAND));
    assert!(!GGPokerParser::new().can_parse(SIDE_POT_HAND));

    let raw = parse_hand_auto(SIDE_POT_HAND).expect("parse PPPoker side pot");
    assert_eq!(raw.room, Room::PPPoker);
    assert_eq!(raw.room.as_str(), "pppoker");
    assert_eq!(raw.room_hand_id, "32599540001388");
    assert_eq!(raw.tournament_id.as_deref(), Some("3259954"));
    assert_eq!(raw.format, GameFormat::Mtt);
    assert_eq!(raw.buyin_cents, 200);
    assert_eq!(raw.buyin_currency, Currency::Usd);
    assert_eq!(raw.seats.len(), 7);
    assert_eq!(Room::from_u8(raw.room as u8), Room::PPPoker);

    let canonical = canonicalize_and_verify(raw, 1, 1).expect("verify PPPoker side pot");
    assert_eq!(canonical.accounting.imbalance_units, 0);
    assert_eq!(canonical.accounting.total_collected, 702_974 * UNIT_SCALE);
    assert_eq!(canonical.accounting.total_returned, 1_069_519 * UNIT_SCALE);
    assert_eq!(canonical.players.len(), 7);
    let winner = canonical.players.iter().find(|p| p.player_name == "Player4").unwrap();
    assert_eq!(winner.total_collected, 702_974 * UNIT_SCALE);
    assert_eq!(canonical.players.iter().map(|p| p.rec.net_units).sum::<i64>(), 0);
}

#[test]
fn pppoker_split_pot_preserves_both_winners() {
    let canonical = canonicalize_and_verify(
        parse_hand_auto(SPLIT_POT_HAND).expect("parse PPPoker split pot"),
        2,
        1,
    )
    .expect("verify PPPoker split pot");
    assert_eq!(canonical.hand_rec.room_id, Room::PPPoker as u8);
    assert_eq!(canonical.accounting.imbalance_units, 0);
    assert_eq!(canonical.accounting.total_collected, 150 * UNIT_SCALE);
    for name in ["Hero", "Player8"] {
        let player = canonical.players.iter().find(|p| p.player_name == name).unwrap();
        assert_eq!(player.total_collected, 75 * UNIT_SCALE);
        assert_eq!(player.rec.net_units, 25 * UNIT_SCALE);
    }
}

#[test]
fn pppoker_explicit_header_and_truncated_hand_are_not_silent() {
    let explicit = SIDE_POT_HAND.replacen("PokerStars Hand #", "PPPoker Hand #", 1);
    assert_eq!(parse_hand_auto(&explicit).unwrap().room, Room::PPPoker);

    let truncated = r#"PokerStars Hand #92483500000265: Tournament #9248350, Freeroll Hold'em No Limit - Level (150/300) - 2026/07/01 12:37:48 UTC
Table 'PPP_9248350 0' 8-max Seat #5 is the button
Seat 1: Player1 (9669 in chips)
Seat 2: Player2 (23053 in chips)
Seat 4: Player3 (57152 in chips)
Seat 5: Player4 (2325 in chips)
Seat 6: Player5 (4450 in chips)
Seat 7: Hero (11126 in chips)
Player1: posts the ante 50
Player2: posts the ante 50
Player3: posts the ante 50
Player4: posts the ante 50
Player5: posts the ante 50
"#;
    let raw = parse_hand_auto(truncated).expect("structural parse precedes verification");
    assert_eq!(raw.room, Room::PPPoker);
    assert!(canonicalize_and_verify(raw, 3, 1).is_err());
}
