use pd_model::{canonicalize_and_verify, pf_flags};
use pd_parsers::parse_hand_auto;

#[test]
fn clubgg_backoffice_multi_dealt_leaves_is_hero_false_while_single_dealt_sets_hero() {
    let common_head = "\
Hand Detail
ROUND #1894398830: PLO5 - 2026-10-30 01:02:02
PLO5, SB:0.50 BB:1.00
Table:PLO5: 50-100, 6-max Seat #1 is the dealer.
Seat 1 SB Alpha (100.00 in chips)
Seat 2 BB Bravo (100.00 in chips)
Seat 3 UTG Charlie (100.00 in chips)
Seat 1 posts small blind 0.50
Seat 2 posts big blind 1.00
*** HOLE CARDS ***
";
    let common_tail = "\
Seat 3 folds
Seat 1 folds
Seat 2: returned 0.50
*** SUMMARY ***
Total pot:1.00 Rake:0.00 Pot Count:1
Seat 2 Collects 1.00 from pot
";

    // Multi-player Backoffice dump (`Dealt to Seat N` for every dealt seat -> zero IS_HERO)
    let backoffice_hand = format!(
        "{common_head}\
Dealt to Seat 1 [As Ks Qs Js Ts]
Dealt to Seat 2 [Ah Kh Qh Jh Th]
Dealt to Seat 3 [Ad Kd Qd Jd Td]
{common_tail}"
    );
    let parsed_bo = parse_hand_auto(&backoffice_hand).expect("parse ClubGG Backoffice hand");
    let ch_bo = canonicalize_and_verify(parsed_bo, 1, 1).expect("Backoffice hand must canonicalize");
    assert_eq!(ch_bo.accounting.imbalance_units, 0);
    assert!(
        ch_bo.players.iter().all(|p| (p.rec.preflop_flags & pf_flags::IS_HERO) == 0),
        "ClubGG Backoffice dump with Dealt to Seat for all seats must not set PF_FLAG_IS_HERO"
    );

    // Hero-only hand (`Dealt to Seat 1` once -> only Seat 1 gets IS_HERO)
    let single_hand = format!(
        "{common_head}\
Dealt to Seat 1 [As Ks Qs Js Ts]
{common_tail}"
    );
    let parsed_one = parse_hand_auto(&single_hand).expect("parse ClubGG hero-only hand");
    let ch_one = canonicalize_and_verify(parsed_one, 2, 1).expect("Hero-only hand must canonicalize");
    assert_eq!(ch_one.accounting.imbalance_units, 0);
    let heroes: Vec<&str> = ch_one
        .players
        .iter()
        .filter(|p| (p.rec.preflop_flags & pf_flags::IS_HERO) != 0)
        .map(|p| p.player_name.as_str())
        .collect();
    assert_eq!(heroes, vec!["Alpha"]);
}
