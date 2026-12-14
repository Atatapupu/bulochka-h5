use pd_model::{canonicalize_and_verify, pf_flags, ActionKind, QuarantineReason, Street, UNIT_SCALE};
use pd_parsers::parse_hand_auto;

const ISSUE3_WPN_HAND: &str = "\
Game Hand #2648081297 - Tournament #34339204 - Holdem (No Limit) - Level 11 (2250.00/4500.00) - 2026/01/18 10:11:08 UTC
Table '7' 8-max Seat #8 is the button
Seat 1: Valeron1244 (203036.00)
Seat 2: Guteren (1006082.00)
Seat 4: MillerMaks (167114.00)
Seat 5: tofu123 (187340.00)
Seat 6: ToeTag23 (655397.00)
Seat 8: tuktuk1 (679002.00)
Valeron1244 posts ante 550.00
Guteren posts ante 550.00
MillerMaks posts ante 550.00
tofu123 posts ante 550.00
ToeTag23 posts ante 550.00
tuktuk1 posts ante 550.00
Valeron1244 posts the small blind 2250.00
Guteren posts the big blind 4500.00
*** HOLE CARDS ***
Main pot 3300.00
Dealt to MillerMaks [Td 4s]
MillerMaks folds
tofu123 calls 4500.00
ToeTag23 folds
tuktuk1 folds
Valeron1244 folds
Guteren checks
*** FLOP *** [4d Th 8s]
Main pot 14550.00
Guteren checks
tofu123 checks
*** TURN *** [4d Th 8s] [8h]
Main pot 14550.00
Guteren checks
tofu123 bets 4500.00
Guteren folds
Guteren shows [2h 5c]
Uncalled bet (4500.00) returned to tofu123
tofu123 does not show
*** SUMMARY ***
Total pot 14550.00
Board [4d Th 8s 8h]
Seat 1: Valeron1244 (small blind) folded on the Pre-Flop
Seat 2: Guteren (big blind) showed [2h 5c] and folded on the Turn
Seat 4: MillerMaks folded on the Pre-Flop and did not bet
Seat 5: tofu123 did not show and won 14550.00
Seat 6: ToeTag23 folded on the Pre-Flop and did not bet
Seat 8: tuktuk1 (button) folded on the Pre-Flop
";

#[test]
fn issue3_wpn_voluntary_show_after_turn_fold_before_uncalled_bet() {
    let raw = parse_hand_auto(ISSUE3_WPN_HAND).expect("parse Issue #3 WPN hand");
    let ch = canonicalize_and_verify(raw, 1, 1)
        .expect("Issue #3 WPN hand must NOT quarantine as betting street Turn after showdown");

    assert_eq!(ch.accounting.imbalance_units, 0);
    assert_eq!(ch.accounting.rake_units, 0);

    let guteren = ch
        .players
        .iter()
        .find(|p| p.player_name == "Guteren")
        .expect("Guteren player");
    let tofu = ch
        .players
        .iter()
        .find(|p| p.player_name == "tofu123")
        .expect("tofu123 player");

    // Guteren's exposed hole cards [2h 5c] are preserved accurately
    assert_eq!(guteren.rec.hole_len, 2);
    let shown_str = format!(
        "{} {}",
        pd_model::Card(guteren.rec.hole_cards[0]),
        pd_model::Card(guteren.rec.hole_cards[1])
    );
    assert_eq!(shown_str, "2h 5c");

    // Guteren saw Flop & Turn, folded on Turn, did NOT see River
    assert_eq!(guteren.folded_street, Some(Street::Turn));
    assert_ne!(guteren.rec.preflop_flags & pf_flags::SAW_FLOP, 0);
    assert_ne!(guteren.rec.preflop_flags & pf_flags::SAW_TURN, 0);
    assert_eq!(guteren.rec.preflop_flags & pf_flags::SAW_RIVER, 0);

    // Critical stat invariant: voluntary show on Turn must NEVER trigger WTSD / W$SD / LOST_AT_SD
    for p in &ch.players {
        assert_eq!(
            p.rec.preflop_flags & pf_flags::WENT_TO_SD,
            0,
            "seat {} must NOT have WENT_TO_SD",
            p.player_name
        );
        assert_eq!(
            p.rec.preflop_flags & pf_flags::WON_AT_SD,
            0,
            "seat {} must NOT have WON_AT_SD",
            p.player_name
        );
        assert_eq!(
            p.rec.preflop_flags & pf_flags::LOST_AT_SD,
            0,
            "seat {} must NOT have LOST_AT_SD",
            p.player_name
        );
    }

    // Guteren's Show event is stamped with Street::Turn (not Street::Showdown)
    let show_ev = ch
        .events
        .iter()
        .find(|e| e.actor_seat == guteren.rec.seat_idx && e.action == ActionKind::Show as u8)
        .expect("Guteren Show event");
    assert_eq!(show_ev.street, Street::Turn as u8);

    // tofu123 receives UncalledReturn (4500.00) on Turn and collects 14550.00
    let uncalled_ev = ch
        .events
        .iter()
        .find(|e| e.actor_seat == tofu.rec.seat_idx && e.action == ActionKind::UncalledReturn as u8)
        .expect("tofu123 UncalledReturn event");
    assert_eq!(uncalled_ev.street, Street::Turn as u8);
    assert_eq!(uncalled_ev.amount, 4500 * UNIT_SCALE);
    assert_eq!(tofu.total_returned, 4500 * UNIT_SCALE);
    assert_eq!(tofu.total_collected, 14550 * UNIT_SCALE);
}

#[test]
fn wpn_multiway_midstreet_fold_show_continues_to_real_showdown() {
    let hand_txt = "\
Game Hand #2648081999 - Tournament #34339204 - Holdem (No Limit) - Level 1 (50.00/100.00) - 2026/01/18 10:15:00 UTC
Table '7' 6-max Seat #1 is the button
Seat 1: BtnPlayer (10000.00)
Seat 2: SbPlayer (10000.00)
Seat 3: BbPlayer (10000.00)
SbPlayer posts the small blind 50.00
BbPlayer posts the big blind 100.00
*** HOLE CARDS ***
Dealt to BtnPlayer [As Kc]
BtnPlayer raises 150.00 to 250.00
SbPlayer calls 200.00
BbPlayer calls 150.00
*** FLOP *** [Ah Kd 2c]
Main pot 750.00
SbPlayer checks
BbPlayer checks
BtnPlayer checks
*** TURN *** [Ah Kd 2c] [7s]
Main pot 750.00
SbPlayer checks
BbPlayer checks
BtnPlayer bets 500.00
SbPlayer folds
SbPlayer shows [2h 5c]
BbPlayer calls 500.00
*** RIVER *** [Ah Kd 2c 7s] [9d]
Main pot 1750.00
BbPlayer checks
BtnPlayer checks
*** SHOW DOWN ***
BtnPlayer shows [As Kc]
BbPlayer mucks
BtnPlayer collected 1750.00 from pot
*** SUMMARY ***
Total pot 1750.00
Board [Ah Kd 2c 7s 9d]
Seat 1: BtnPlayer (button) showed [As Kc] and won 1750.00
Seat 2: SbPlayer (small blind) showed [2h 5c] and folded on the Turn
Seat 3: BbPlayer (big blind) mucked
";
    let raw = parse_hand_auto(hand_txt).expect("parse 3-way WPN hand with Turn flash");
    let ch = canonicalize_and_verify(raw, 1, 2).expect("canonicalize 3-way WPN hand");
    assert_eq!(ch.accounting.imbalance_units, 0);

    let btn = ch.players.iter().find(|p| p.player_name == "BtnPlayer").unwrap();
    let sb = ch.players.iter().find(|p| p.player_name == "SbPlayer").unwrap();
    let bb = ch.players.iter().find(|p| p.player_name == "BbPlayer").unwrap();

    let sb_show = ch
        .events
        .iter()
        .find(|e| e.actor_seat == sb.rec.seat_idx && e.action == ActionKind::Show as u8)
        .expect("SbPlayer Turn show");
    assert_eq!(sb_show.street, Street::Turn as u8);

    let btn_show = ch
        .events
        .iter()
        .find(|e| e.actor_seat == btn.rec.seat_idx && e.action == ActionKind::Show as u8)
        .expect("BtnPlayer SD show");
    assert_eq!(btn_show.street, Street::Showdown as u8);

    // SbPlayer folded on Turn -> NEVER WENT_TO_SD; Btn & Bb reached real Showdown
    assert_eq!(sb.folded_street, Some(Street::Turn));
    assert_eq!(sb.rec.preflop_flags & pf_flags::WENT_TO_SD, 0);
    assert_ne!(btn.rec.preflop_flags & pf_flags::WENT_TO_SD, 0);
    assert_ne!(btn.rec.preflop_flags & pf_flags::WON_AT_SD, 0);
    assert_ne!(bb.rec.preflop_flags & pf_flags::WENT_TO_SD, 0);
}

#[test]
fn pokerstars_and_ggpoker_voluntary_turn_show_before_uncalled_bet() {
    let ps_hand = "\
PokerStars Hand #55001122: Hold'em No Limit ($0.50/$1.00 USD) - 2026/05/01 12:00:00 UTC
Table 'Alpha' 6-max Seat #1 is the button
Seat 1: Hero ($100.00 in chips)
Seat 2: Villain ($100.00 in chips)
Hero: posts small blind $0.50
Villain: posts big blind $1.00
*** HOLE CARDS ***
Dealt to Hero [Ah Kd]
Hero: raises $1.50 to $2.50
Villain: calls $1.50
*** FLOP *** [As 7d 2c]
Villain: checks
Hero: checks
*** TURN *** [As 7d 2c] [9h]
Villain: checks
Hero: bets $3.00
Villain: folds
Villain: shows [2h 5c]
Uncalled bet ($3.00) returned to Hero
Hero collected $4.75 from pot
*** SUMMARY ***
Total pot $5.00 | Rake $0.25
Board [As 7d 2c 9h]
";
    let ps_raw = parse_hand_auto(ps_hand).expect("parse PS voluntary Turn show");
    let ps_canon = canonicalize_and_verify(ps_raw, 1, 3).expect("canonicalize PS voluntary Turn show");
    assert_eq!(ps_canon.accounting.imbalance_units, 0);
    let v_ps = ps_canon.players.iter().find(|p| p.player_name == "Villain").unwrap();
    let show_ps = ps_canon
        .events
        .iter()
        .find(|e| e.actor_seat == v_ps.rec.seat_idx && e.action == ActionKind::Show as u8)
        .unwrap();
    assert_eq!(show_ps.street, Street::Turn as u8);
    for p in &ps_canon.players {
        assert_eq!(p.rec.preflop_flags & pf_flags::WENT_TO_SD, 0);
    }

    let gg_hand = "\
Poker Hand #HD2026120801: Hold'em No Limit ($0.50/$1.00) - 2026/12/08 10:00:00
Table 'GGTest' 6-max Seat #1 is the button
Seat 1: Hero ($100.00 in chips)
Seat 2: Villain ($100.00 in chips)
Hero: posts small blind $0.50
Villain: posts big blind $1.00
*** HOLE CARDS ***
Dealt to Hero [Ah Kd]
Hero: raises $1.50 to $2.50
Villain: calls $1.50
*** FLOP *** [As 7d 2c]
Villain: checks
Hero: checks
*** TURN *** [As 7d 2c] [9h]
Villain: checks
Hero: bets $3.00
Villain: folds
Villain: shows [2h 5c]
Uncalled bet ($3.00) returned to Hero
Hero collected $4.75 from pot
*** SUMMARY ***
Total pot $5.00 | Rake $0.25
Board [As 7d 2c 9h]
";
    let gg_raw = parse_hand_auto(gg_hand).expect("parse GG voluntary Turn show");
    let gg_canon = canonicalize_and_verify(gg_raw, 1, 4).expect("canonicalize GG voluntary Turn show");
    assert_eq!(gg_canon.accounting.imbalance_units, 0);
    let v_gg = gg_canon.players.iter().find(|p| p.player_name == "Villain").unwrap();
    let show_gg = gg_canon
        .events
        .iter()
        .find(|e| e.actor_seat == v_gg.rec.seat_idx && e.action == ActionKind::Show as u8)
        .unwrap();
    assert_eq!(show_gg.street, Street::Turn as u8);
    for p in &gg_canon.players {
        assert_eq!(p.rec.preflop_flags & pf_flags::WENT_TO_SD, 0);
    }
}

#[test]
fn corrupted_betting_action_after_showdown_collect_is_still_quarantined() {
    let corrupt = "\
PokerStars Hand #99990001: Hold'em No Limit ($0.50/$1.00 USD) - 2026/05/01 12:00:00 UTC
Table 'Corrupt' 6-max Seat #1 is the button
Seat 1: Hero ($100.00 in chips)
Seat 2: Villain ($100.00 in chips)
Hero: posts small blind $0.50
Villain: posts big blind $1.00
*** HOLE CARDS ***
Dealt to Hero [Ah Kd]
Hero: raises $1.50 to $2.50
Villain: calls $1.50
*** FLOP *** [As 7d 2c]
Villain: checks
Hero: checks
*** TURN *** [As 7d 2c] [9h]
Villain: checks
Hero: checks
*** RIVER *** [As 7d 2c 9h] [Qd]
Villain: checks
Hero: checks
*** SHOW DOWN ***
Hero: shows [Ah Kd]
Villain: mucks hand
Hero collected $4.75 from pot
*** SUMMARY ***
Total pot $5.00 | Rake $0.25
";
    let mut raw = parse_hand_auto(corrupt).expect("parse base corrupt hand");
    // Append a bogus Turn betting action AFTER Showdown Collect
    raw.events.push(pd_model::RawEvent::simple(
        1,
        Street::Turn,
        ActionKind::Bet,
        2 * UNIT_SCALE,
    ));
    let err = canonicalize_and_verify(raw, 1, 5)
        .expect_err("betting event after Showdown Collect must stay quarantined");
    match err {
        QuarantineReason::InvalidAction(msg) => {
            assert!(
                msg.contains("after showdown"),
                "unexpected InvalidAction message: {msg}"
            );
        }
        other => panic!("expected InvalidAction(after showdown), got {other:?}"),
    }
}
