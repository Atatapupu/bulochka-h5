use pd_model::{canonicalize_and_verify, GameFormat, Room, UNIT_SCALE};
use pd_parsers::{
    archive::split_hands_str,
    detect_room_hint,
    group_a::{ggpoker::GGPokerParser, pokerstars::PokerStarsParser},
    group_b::ps_rooms::{self, TournamentPsRoomParser},
    parse_hand_auto, RoomParser,
};

const MTT_SIDE_POT: &str = r#"PokerStars Hand #88000000001: Tournament #321, $10+$1 USD Hold'em No Limit - Level I (50/100) - 2026/06/01 10:00:00 UTC
Table 'PDOM_321 0' 8-max Seat #1 is the button
Seat 1: Hero (2000 in chips)
Seat 2: Short (1000 in chips)
Seat 3: Deep (2000 in chips)
Hero: posts small blind 50
Short: posts big blind 100
*** HOLE CARDS ***
Dealt to Hero [Qh Qd]
Deep: calls 100
Hero: raises 1950 to 2000 and is all-in
Short: calls 900 and is all-in
Deep: calls 1900
*** FLOP *** [2c 7d 9s]
*** TURN *** [2c 7d 9s] [Jc]
*** RIVER *** [2c 7d 9s Jc] [3h]
*** SHOW DOWN ***
Short: shows [Ah Ad]
Deep: shows [Ks Kd]
Hero: shows [Qh Qd]
Short collected 3000 from main pot
Deep collected 2000 from side pot-1
*** SUMMARY ***
Total pot 5000 Main pot 3000. Side pot 2000. | Rake 0
Board [2c 7d 9s Jc 3h]
Seat 1: Hero (small blind) (button) showed [Qh Qd] and lost
Seat 2: Short (big blind) showed [Ah Ad] and won (3000)
Seat 3: Deep showed [Ks Kd] and won (2000)
"#;

fn cases() -> [(Room, &'static str, &'static str, &'static TournamentPsRoomParser); 3] {
    [
        (Room::Pokerdom, "PDOM_", "Pokerdom Hand #", &ps_rooms::POKERDOM),
        (Room::XPoker, "XPK_", "XPoker Hand #", &ps_rooms::XPOKER),
        (Room::VBet, "VBET_", "VBet Hand #", &ps_rooms::VBET),
    ]
}

#[test]
fn ps_compatible_tournaments_get_distinct_room_identities() {
    for (room, prefix, header, parser) in cases() {
        let hand = MTT_SIDE_POT.replace("PDOM_", prefix);
        assert!(parser.can_parse(&hand), "{prefix}");
        assert!(!PokerStarsParser.can_parse(&hand), "{prefix}");
        assert!(!GGPokerParser::new().can_parse(&hand), "{prefix}");
        assert_eq!(detect_room_hint(&hand), room.as_str());

        let raw = parse_hand_auto(&hand).expect("parse tournament room");
        assert_eq!(raw.room, room);
        assert_eq!(raw.room_hand_id, "88000000001");
        assert_eq!(raw.tournament_id.as_deref(), Some("321"));
        assert_eq!(raw.format, GameFormat::Mtt);
        assert_eq!(Room::from_u8(raw.room as u8), room);

        let canonical = canonicalize_and_verify(raw, 1, 1).expect("verify tournament room");
        assert_eq!(canonical.accounting.imbalance_units, 0);
        assert_eq!(canonical.accounting.total_collected, 5000 * UNIT_SCALE);
        assert_eq!(canonical.players.iter().map(|p| p.rec.net_units).sum::<i64>(), 0);
        for (name, expected) in [("Short", 2000), ("Deep", 0), ("Hero", -2000)] {
            let player = canonical.players.iter().find(|p| p.player_name == name).unwrap();
            assert_eq!(player.rec.net_units, expected * UNIT_SCALE, "{prefix} {name}");
        }

        let explicit = hand.replacen("PokerStars Hand #", header, 1);
        assert!(parser.can_parse(&explicit));
        assert_eq!(parse_hand_auto(&explicit).unwrap().room, room);
        let split = split_hands_str(&format!("{explicit}\n\n{explicit}"));
        assert_eq!(split.len(), 2);
        assert!(split.into_iter().all(|part| parse_hand_auto(&part).unwrap().room == room));
    }
}
