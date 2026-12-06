use pd_model::{canonicalize_and_verify, ActionKind, Street, UNIT_SCALE};
use pd_parsers::parse_hand_auto;

#[test]
fn ggpoker_posts_small_and_big_blinds_splits_live_bb_and_dead_sb() {
    let raw_txt = "\
Poker Hand #HD2026120601: Hold'em No Limit ($0.50/$1.00) - 2026/12/06 10:00:00
Table 'NLHGold1' 6-max Seat #1 is the button
Seat 1: Alpha ($100.00 in chips)
Seat 2: Bravo ($100.00 in chips)
Seat 3: Charlie ($100.00 in chips)
Seat 4: Delta ($100.00 in chips)
Bravo: posts small blind $0.50
Charlie: posts big blind $1.00
Delta: posts small & big blinds $1.50
*** HOLE CARDS ***
Dealt to Charlie [Ah Kd]
Alpha: folds
Bravo: folds
Charlie: checks
Delta: raises $2.00 to $3.00
Charlie: calls $2.00
*** FLOP *** [2c 7d Jh]
Charlie: checks
Delta: bets $4.00
Charlie: folds
Uncalled bet ($4.00) returned to Delta
Delta collected $7.00 from pot
*** SUMMARY ***
Total pot $7.00 | Rake $0.00
";
    let parsed = parse_hand_auto(raw_txt).expect("parse GG small & big blinds");
    let ch = canonicalize_and_verify(parsed, 1, 1).expect("GG small & big blinds must pass accounting");
    assert_eq!(ch.accounting.imbalance_units, 0);

    let delta_idx = ch
        .players
        .iter()
        .find(|p| p.player_name == "Delta")
        .expect("Delta seat")
        .rec
        .seat_idx;
    let delta_posts: Vec<_> = ch
        .events
        .iter()
        .filter(|e| e.street == Street::Preflop as u8 && e.actor_seat == delta_idx)
        .collect();
    assert!(delta_posts.iter().any(|e| {
        e.action == ActionKind::PostDead as u8 && e.amount == UNIT_SCALE / 2
    }));
    assert!(delta_posts.iter().any(|e| {
        e.action == ActionKind::PostBb as u8 && e.amount == UNIT_SCALE
    }));
}

#[test]
fn ggpoker_posts_dead_blind_and_short_allin_dead_blind() {
    // Full dead blind post ($0.50) + raises
    let raw_full = "\
Poker Hand #HD2026120602: Hold'em No Limit ($0.50/$1.00) - 2026/12/06 10:02:00
Table 'NLHGold2' 6-max Seat #1 is the button
Seat 1: Alpha ($100.00 in chips)
Seat 2: Bravo ($100.00 in chips)
Seat 3: Charlie ($100.00 in chips)
Seat 4: Delta ($100.00 in chips)
Bravo: posts small blind $0.50
Charlie: posts big blind $1.00
Delta: posts dead blind $0.50
*** HOLE CARDS ***
Dealt to Alpha [As Ks]
Delta: folds
Alpha: raises $2.00 to $3.00
Bravo: folds
Charlie: folds
Uncalled bet ($2.00) returned to Alpha
Alpha collected $3.00 from pot
*** SUMMARY ***
Total pot $3.00 | Rake $0.00
";
    let parsed_full = parse_hand_auto(raw_full).expect("parse GG dead blind");
    let ch_full =
        canonicalize_and_verify(parsed_full, 2, 1).expect("GG dead blind must pass accounting");
    assert_eq!(ch_full.accounting.imbalance_units, 0);
    let delta_idx = ch_full
        .players
        .iter()
        .find(|p| p.player_name == "Delta")
        .unwrap()
        .rec
        .seat_idx;
    assert!(ch_full.events.iter().any(|e| {
        e.actor_seat == delta_idx
            && e.street == Street::Preflop as u8
            && e.action == ActionKind::PostDead as u8
            && e.amount == UNIT_SCALE / 2
    }));

    // Short-stack player posts small & big blinds all-in (< bb_units, zero live blind)
    let raw_allin = "\
Poker Hand #HD2026120603: Hold'em No Limit ($0.50/$1.00) - 2026/12/06 10:03:00
Table 'NLHGold3' 6-max Seat #1 is the button
Seat 1: Alpha ($100.00 in chips)
Seat 2: Bravo ($100.00 in chips)
Seat 3: Charlie ($100.00 in chips)
Seat 4: Delta ($0.80 in chips)
Bravo: posts small blind $0.50
Charlie: posts big blind $1.00
Delta: posts small & big blinds $0.80 and is all-in
*** HOLE CARDS ***
Alpha: folds
Bravo: folds
Uncalled bet ($0.20) returned to Charlie
Delta: shows [9h 9d]
Charlie: shows [Ac Kc]
*** FLOP *** [2s 5c 7d]
*** TURN *** [2s 5c 7d] [3h]
*** RIVER *** [2s 5c 7d 3h] [8s]
*** SHOWDOWN ***
Delta collected $2.10 from pot
*** SUMMARY ***
Total pot $2.10 | Rake $0.00
";
    let parsed_ai = parse_hand_auto(raw_allin).expect("parse GG all-in small & big blinds");
    let ch_ai =
        canonicalize_and_verify(parsed_ai, 3, 1).expect("GG all-in dead blind must pass accounting");
    assert_eq!(ch_ai.accounting.imbalance_units, 0);
}
