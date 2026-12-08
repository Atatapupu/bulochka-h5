//! Regression: WPN early show/muck lines must not end the betting; a bare out-of-turn post
//! must not become the anchor of the synthesized preflop folds.

use pd_model::{canonicalize_and_verify, ActionKind, CanonicalHand, Street, UNIT_SCALE};
use pd_parsers::parse_hand_auto;

fn import(text: &str) -> CanonicalHand {
    let raw = parse_hand_auto(text).expect("parse WPN hand");
    canonicalize_and_verify(raw, 1, 1).expect("hand must import, not be quarantined")
}

fn net_of(h: &CanonicalHand, name: &str) -> i64 {
    let p = h.players.iter().find(|p| p.player_name == name).expect("player");
    (p.total_collected + p.total_returned - p.total_put_in) as i64
}

const FOLD_THEN_SHOW: &str = "\
Hand #9990001 - Holdem (No Limit) - $1.00/$2.00 - 2025/11/01 12:00:00 UTC
Sedgwick 6-max Seat #1 is the button
Seat 1: Aaa ($200.00)
Seat 2: Bbb ($200.00)
Aaa posts the small blind $1.00
Bbb posts the big blind $2.00
*** HOLE CARDS ***
Aaa raises $4.00 to $6.00
Bbb folds
Bbb shows [2h 5c]
Uncalled bet ($4.00) returned to Aaa
Aaa does not show
*** SUMMARY ***
Total pot $4.00 | Rake $0.00
Seat 1: Aaa (button) (small blind) did not show and won $4.00
Seat 2: Bbb (big blind) showed [2h 5c] and folded on the Pre-Flop
";

// PWC-101: a folded player's show line before the uncalled-bet line must not quarantine the hand.
#[test]
fn folded_player_show_keeps_hand_importable() {
    let h = import(FOLD_THEN_SHOW);
    assert_eq!(net_of(&h, "Aaa"), 2 * UNIT_SCALE as i64);
    assert_eq!(net_of(&h, "Bbb"), -2 * UNIT_SCALE as i64);
}

const ISSUE3: &str = "\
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

// PWC-101: public hand of upstream issue 3; nets equal the money in the text.
#[test]
fn issue3_fold_then_show_on_turn_imports_with_text_money() {
    let h = import(ISSUE3);
    let u = UNIT_SCALE as i64;
    assert_eq!(net_of(&h, "tofu123"), 9500 * u);
    assert_eq!(net_of(&h, "Guteren"), -5050 * u);
    assert_eq!(net_of(&h, "Valeron1244"), -2800 * u);
    assert_eq!(net_of(&h, "MillerMaks"), -550 * u);
    assert_eq!(net_of(&h, "ToeTag23"), -550 * u);
    assert_eq!(net_of(&h, "tuktuk1"), -550 * u);
}

const ALLIN_SHOW: &str = "\
Hand #9990400 - Holdem (No Limit) - $1.00/$2.00 - 2025/11/01 12:00:00 UTC
Sedgwick 6-max Seat #1 is the button
Seat 1: Aaa ($20.00)
Seat 2: Bbb ($200.00)
Seat 3: Ccc ($200.00)
Bbb posts the small blind $1.00
Ccc posts the big blind $2.00
*** HOLE CARDS ***
Dealt to Aaa [Ah Ad]
Aaa raises $18.00 to $20.00 and is all-in
Bbb calls $19.00
Ccc calls $18.00
Aaa shows [Ah Ad]
*** FLOP *** [2c 7d 9h]
Main pot $60.00 | Rake $0.00
Bbb checks
Ccc bets $10.00
Bbb folds
Uncalled bet ($10.00) returned to Ccc
*** TURN *** [2c 7d 9h] [Ks]
*** RIVER *** [2c 7d 9h Ks] [3s]
*** SHOW DOWN ***
Ccc shows [Kh Kd]
Ccc collected $60.00 from main pot
*** SUMMARY ***
Total pot $60.00 | Rake $0.00
Board [2c 7d 9h Ks 3s]
Seat 1: Aaa (button) showed [Ah Ad] and lost
Seat 2: Bbb (small blind) folded on the Flop
Seat 3: Ccc (big blind) showed [Kh Kd] and won $60.00
";

// PWC-101: an all-in reveal before the flop must not end the betting.
#[test]
fn allin_reveal_before_flop_keeps_later_betting() {
    let h = import(ALLIN_SHOW);
    let u = UNIT_SCALE as i64;
    assert_eq!(net_of(&h, "Aaa"), -20 * u);
    assert_eq!(net_of(&h, "Bbb"), -20 * u);
    assert_eq!(net_of(&h, "Ccc"), 40 * u);
}

// PWC-101: a normal showdown still ends the hand on the showdown street.
#[test]
fn normal_showdown_show_stays_on_showdown_street() {
    let raw = parse_hand_auto(ALLIN_SHOW).expect("parse");
    let last_show = raw.events.iter().rev().find(|e| e.action == ActionKind::Show).unwrap();
    assert_eq!(last_show.street, Street::Showdown);
}

const BARE_POST: &str = "\
Hand #9990300 - Holdem (No Limit) - $1.00/$2.00 - 2025/11/01 12:00:00 UTC
Sedgwick 6-max Seat #2 is the button
Seat 1: Aaa ($200.00)
Seat 2: Bbb ($200.00)
Seat 3: Ccc ($200.00)
Seat 4: Ddd ($200.00)
Seat 5: Eee ($200.00)
Seat 6: Fff ($200.00)
Ccc posts the small blind $1.00
Ddd posts the big blind $2.00
Aaa posts $2.00
*** HOLE CARDS ***
Dealt to Aaa [Ah Kh]
Aaa raises $4.00 to $6.00
Ccc folds
Ddd calls $4.00
*** FLOP *** [Js 6c Kd]
Main pot $13.00 | Rake $1.00
Ddd checks
Aaa bets $10.00
Ddd folds
Uncalled bet ($10.00) returned to Aaa
Aaa does not show
*** SUMMARY ***
Total pot $13.00 | Rake $1.00
Seat 1: Aaa did not show and won $12.00
Seat 2: Bbb (button) folded on the Pre-Flop
Seat 3: Ccc (small blind) folded on the Pre-Flop
Seat 4: Ddd (big blind) folded on the Flop
Seat 5: Eee folded on the Pre-Flop
Seat 6: Fff folded on the Pre-Flop
";

// PWC-102: acting order starts after the real big blind (seat 4), so seat 2 folds after the raise.
#[test]
fn bare_post_does_not_anchor_synthesized_folds() {
    let raw = parse_hand_auto(BARE_POST).expect("parse");
    let pos = |pred: &dyn Fn(&pd_model::RawEvent) -> bool| raw.events.iter().position(|e| pred(e)).unwrap();
    let raise = pos(&|e| e.actor_seat == 1 && e.action == ActionKind::Raise);
    let fold = |s: u8| pos(&|e| e.actor_seat == s && e.action == ActionKind::Fold && e.synthesized);
    assert!(fold(5) < raise);
    assert!(fold(6) < raise);
    assert!(fold(2) > raise, "button acts after seat 1, so its fold comes after the raise");
}

// PWC-102: the money of the extra post is unchanged.
#[test]
fn bare_post_money_unchanged() {
    let h = import(BARE_POST);
    let u = UNIT_SCALE as i64;
    // Aaa put in 6 in total (2 post + 4 raise), collected 12 after 1 rake: net +6; Ccc loses 1.
    assert_eq!(net_of(&h, "Aaa"), 6 * u);
    assert_eq!(net_of(&h, "Ccc"), -u);
}
