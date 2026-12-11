use pd_model::{canonicalize_and_verify, ActionKind, Currency, GameFormat, Room, Street, UNIT_SCALE};
use pd_parsers::{
    archive::split_hands_str,
    detect_room_hint,
    group_a::{ggpoker::GGPokerParser, pokerstars::PokerStarsParser},
    group_b::{
        ps_rooms::{self, PsLikeRoomParser},
        wpt::WptParser,
    },
    parse_hand_auto, RoomParser,
};

const WPTG_PKO_HAND: &str = r#"PokerStars Hand #6590210111: Tournament #239021, $50+$50+$10 USD Hold'em No Limit - Level IV (150/300) - 2026/05/12 18:10:00 UTC
Table 'WPTG_239021 11' 8-max Seat #1 is the button
Seat 1: Player1 (15000 in chips)
Seat 2: Hero (12000 in chips)
Seat 3: Player3 (18000 in chips)
Player1: posts the ante 40
Hero: posts the ante 40
Player3: posts the ante 40
Hero: posts small blind 150
Player3: posts big blind 300
*** HOLE CARDS ***
Dealt to Hero [Ah Ks]
Player1: raises 450 to 750
Hero: calls 600
Player3: folds
*** FLOP *** [As 7d 2c]
Hero: checks
Player1: bets 900
Hero: folds
Uncalled bet (900) returned to Player1
Player1 collected 1920 from pot
Player1: doesn't show hand
*** SUMMARY ***
Total pot 1920 | Rake 0
Board [As 7d 2c]
"#;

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

const WPN_MISSING_UNCALLED_MTT: &str = r#"Game Hand #2754922601 - Tournament #35236939 - Holdem(No Limit) - Level 48 (1500000.00/3000000.00)- 2026/06/08 00:30:46 UTC
Table '143' 9-max Seat #6 is the button
Seat 2: Winner (44987552.00)
Seat 6: Folder (81012448.00)
Winner posts ante 350000.00
Folder posts ante 350000.00
Folder posts the small blind 1500000.00
Winner posts the big blind 3000000.00
*** HOLE CARDS ***
Main pot 700000.00
Folder calls 1500000.00
Winner raises 41637552.00 to 44637552.00 and is all-in
Folder folds
Winner collected 6700000.00 from main pot
Winner does not show
*** SUMMARY ***
Total pot 6700000.00
Seat 2: Winner (big blind) did not show and won 6700000.00
Seat 6: Folder (small blind) did not show and folded on the Pre-Flop
"#;

const WPN_BALANCED_CASH_HAND: &str = r#"Hand #2754999901 - Holdem (No Limit) - $1.00/$2.00 - 2026/06/08 01:00:00 UTC
Tamarac 6-max Seat #1 is the button
Seat 1: CashHero ($200.00)
Seat 2: CashVillain ($200.00)
CashHero posts the small blind $1.00
CashVillain posts the big blind $2.00
*** HOLE CARDS ***
Dealt to CashHero [Ac Ad]
CashHero raises $4.00 to $5.00
CashVillain calls $3.00
*** FLOP *** [2s 7d 9c]
Main pot $9.50 | Rake $0.50
CashVillain checks
CashHero bets $10.00
CashVillain calls $10.00
*** TURN *** [2s 7d 9c] [Jh]
Main pot $28.50 | Rake $1.50
CashVillain checks
CashHero bets $15.00
CashVillain calls $15.00
*** RIVER *** [2s 7d 9c Jh] [3d]
Main pot $57.00 | Rake $3.00
CashVillain checks
CashHero checks
*** SHOW DOWN ***
CashHero shows [Ac Ad] (a pair of Aces)
CashVillain mucks
CashHero collected $57.00 from main pot
*** SUMMARY ***
Total pot $57.00 | Rake $3.00
Board [2s 7d 9c Jh 3d]
Seat 1: CashHero (small blind) (button) showed [Ac Ad] and won ($57.00) with a pair of Aces
Seat 2: CashVillain (big blind) mucked
"#;

#[test]
fn wptg_routes_to_wpt_global_while_regular_ps_stays_pokerstars() {
    assert!(WptParser.can_parse(WPTG_PKO_HAND));
    assert!(!PokerStarsParser.can_parse(WPTG_PKO_HAND));
    assert!(!GGPokerParser::new().can_parse(WPTG_PKO_HAND));
    assert_eq!(detect_room_hint(WPTG_PKO_HAND), "wpt");

    let raw = parse_hand_auto(WPTG_PKO_HAND).expect("parse WPTG PKO");
    assert_eq!(raw.room, Room::WptGlobal);
    assert_eq!(raw.format, GameFormat::Pko);
    assert_eq!(raw.buyin_cents, 11_000);
    assert_eq!(raw.bounty_pool_cents, 5_000);
    assert_eq!(raw.buyin_currency, Currency::Usd);

    let ch = canonicalize_and_verify(raw, 1, 1).expect("verify WPTG PKO");
    assert_eq!(ch.accounting.imbalance_units, 0);
    assert_eq!(ch.accounting.total_collected, 1_920 * UNIT_SCALE);

    let regular_ps = WPTG_PKO_HAND.replace("Table 'WPTG_239021 11'", "Table '239021 11'");
    assert_eq!(detect_room_hint(&regular_ps), "pokerstars");
    let raw_ps = parse_hand_auto(&regular_ps).expect("parse regular PS");
    assert_eq!(raw_ps.room, Room::PokerStars);
    let ch_ps = canonicalize_and_verify(raw_ps, 2, 1).expect("verify regular PS");
    assert_eq!(ch_ps.accounting.imbalance_units, 0);
}

#[test]
fn ps_compatible_rooms_pppoker_pokerdom_xpoker_vbet_route_and_balance() {
    let rooms: [(Room, &str, &str, &PsLikeRoomParser); 4] = [
        (Room::PPPoker, "PPP_", "PPPoker Hand #", &ps_rooms::PPPOKER),
        (Room::Pokerdom, "PDOM_", "Pokerdom Hand #", &ps_rooms::POKERDOM),
        (Room::XPoker, "XPK_", "XPoker Hand #", &ps_rooms::XPOKER),
        (Room::VBet, "VBET_", "VBet Hand #", &ps_rooms::VBET),
    ];

    for (room, prefix, header, parser) in rooms {
        let hand = MTT_SIDE_POT.replace("PDOM_", prefix);
        assert!(parser.can_parse(&hand), "{prefix}");
        assert!(!PokerStarsParser.can_parse(&hand), "{prefix}");
        assert!(!GGPokerParser::new().can_parse(&hand), "{prefix}");
        assert!(!WptParser.can_parse(&hand), "{prefix}");
        assert_eq!(detect_room_hint(&hand), room.as_str(), "{prefix}");

        // Ensure a tournament title containing ` WPT ` with `PPP_`/`PDOM_`/`XPK_`/`VBET_` is never hijacked by WptParser
        let wpt_titled = hand.replace("$10+$1 USD", "WPT DeepStack $10+$1 USD");
        assert!(!WptParser.can_parse(&wpt_titled), "{prefix} WPT title hijack");
        assert_eq!(detect_room_hint(&wpt_titled), room.as_str(), "{prefix} WPT title hint");

        let raw = parse_hand_auto(&hand).expect("parse side-pot room hand");
        assert_eq!(raw.room, room);
        assert_eq!(raw.format, GameFormat::Mtt);
        assert_eq!(Room::from_u8(raw.room as u8), room);

        let canonical = canonicalize_and_verify(raw, 1, 1).expect("verify side-pot room hand");
        assert_eq!(canonical.accounting.imbalance_units, 0);
        assert_eq!(canonical.accounting.total_collected, 5000 * UNIT_SCALE);
        assert_eq!(canonical.players.iter().map(|p| p.rec.net_units).sum::<i64>(), 0);

        let explicit = hand.replacen("PokerStars Hand #", header, 1);
        assert!(parser.can_parse(&explicit), "{header}");
        assert_eq!(parse_hand_auto(&explicit).unwrap().room, room);
        let split = split_hands_str(&format!("\u{feff}{explicit}\n\n{explicit}"));
        assert_eq!(split.len(), 2, "{header} split_hands_str");
        assert!(split.into_iter().all(|part| parse_hand_auto(&part).unwrap().room == room));
    }

    // Explicitly verify Cash hands in these rooms stay GameFormat::Cash (zero tournament-only regression!)
    let pdom_cash = "\
Pokerdom Hand #44332211: Hold'em No Limit ($0.50/$1.00 USD) - 2026/06/01 10:00:00 UTC
Table 'Moscow 1' 6-max Seat #1 is the button
Seat 1: Ivan ($100 in chips)
Seat 2: Petr ($100 in chips)
Ivan: posts small blind $0.50
Petr: posts big blind $1.00
*** HOLE CARDS ***
Ivan: folds
Uncalled bet ($0.50) returned to Petr
Petr collected $1.00 from pot
*** SUMMARY ***
Total pot $1.00 | Rake $0
";
    let raw_cash = parse_hand_auto(pdom_cash).expect("parse Pokerdom Cash");
    assert_eq!(raw_cash.room, Room::Pokerdom);
    assert_eq!(raw_cash.format, GameFormat::Cash);
    assert_eq!(canonicalize_and_verify(raw_cash, 99, 1).unwrap().accounting.imbalance_units, 0);
}

#[test]
fn wpn_missing_uncalled_return_restored_with_cash_rake_guard() {
    let raw = parse_hand_auto(WPN_MISSING_UNCALLED_MTT).expect("parse WPN missing uncalled MTT");
    assert_eq!(raw.room, Room::Wpn);
    let returned: Vec<i64> = raw
        .events
        .iter()
        .filter(|e| e.action == ActionKind::UncalledReturn)
        .map(|e| e.amount)
        .collect();
    assert_eq!(returned, vec![41_637_552 * UNIT_SCALE]);

    let canonical = canonicalize_and_verify(raw, 1, 1).expect("verify WPN missing uncalled MTT");
    assert_eq!(canonical.accounting.imbalance_units, 0);
    assert_eq!(canonical.accounting.total_returned, 41_637_552 * UNIT_SCALE);
    assert_eq!(canonical.accounting.total_collected, 6_700_000 * UNIT_SCALE);
    let winner = canonical.players.iter().find(|p| p.player_name == "Winner").unwrap();
    assert_eq!(winner.rec.net_units, 3_350_000 * UNIT_SCALE);
    let ret_evs: Vec<_> = canonical
        .events
        .iter()
        .filter(|e| e.action == ActionKind::UncalledReturn as u8)
        .collect();
    assert_eq!(ret_evs.len(), 1);
    assert_eq!(ret_evs[0].street, Street::Preflop as u8);

    // Explicit Uncalled bet must NEVER be duplicated
    let explicit = WPN_MISSING_UNCALLED_MTT.replace(
        "Folder folds\nWinner collected",
        "Folder folds\nUncalled bet (41637552.00) returned to Winner\nWinner collected",
    );
    let raw_exp = parse_hand_auto(&explicit).expect("parse explicit WPN uncalled");
    let ret_exp: Vec<i64> = raw_exp
        .events
        .iter()
        .filter(|e| e.action == ActionKind::UncalledReturn)
        .map(|e| e.amount)
        .collect();
    assert_eq!(ret_exp, vec![41_637_552 * UNIT_SCALE]);
    assert_eq!(canonicalize_and_verify(raw_exp, 2, 1).unwrap().accounting.imbalance_units, 0);

    // Negative guard: balanced WPN Cash showdown with $3 rake must emit 0 UncalledReturn events
    let raw_cash = parse_hand_auto(WPN_BALANCED_CASH_HAND).expect("parse WPN balanced cash");
    assert_eq!(raw_cash.room, Room::Wpn);
    assert_eq!(raw_cash.format, GameFormat::Cash);
    assert_eq!(
        raw_cash.events.iter().filter(|e| e.action == ActionKind::UncalledReturn).count(),
        0,
        "balanced WPN Cash hand with rake must not infer fake uncalled return"
    );
    let ch_cash = canonicalize_and_verify(raw_cash, 3, 1).expect("verify WPN balanced cash");
    assert_eq!(ch_cash.accounting.imbalance_units, 0);
    assert_eq!(ch_cash.accounting.rake_units, 3 * UNIT_SCALE);
}
