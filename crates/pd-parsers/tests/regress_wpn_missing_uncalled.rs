use pd_model::{canonicalize_and_verify, ActionKind, Room, Street, UNIT_SCALE};
use pd_parsers::parse_hand_auto;

const MISSING_UNCALLED_MTT: &str = r#"Game Hand #2754922601 - Tournament #35236939 - Holdem(No Limit) - Level 48 (1500000.00/3000000.00)- 2026/06/08 00:30:46 UTC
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

fn returned_amounts(text: &str) -> Vec<i64> {
    parse_hand_auto(text)
        .expect("parse WPN MTT")
        .events
        .into_iter()
        .filter(|event| event.action == ActionKind::UncalledReturn)
        .map(|event| event.amount)
        .collect()
}

#[test]
fn wpn_mtt_infers_only_the_exact_missing_uncalled_return() {
    let raw = parse_hand_auto(MISSING_UNCALLED_MTT).expect("parse WPN MTT");
    assert_eq!(raw.room, Room::Wpn);
    assert_eq!(returned_amounts(MISSING_UNCALLED_MTT), vec![41_637_552 * UNIT_SCALE]);

    let canonical = canonicalize_and_verify(raw, 1, 1).expect("verify WPN MTT");
    assert_eq!(canonical.accounting.imbalance_units, 0);
    assert_eq!(canonical.accounting.total_returned, 41_637_552 * UNIT_SCALE);
    assert_eq!(canonical.accounting.total_collected, 6_700_000 * UNIT_SCALE);
    let winner = canonical.players.iter().find(|p| p.player_name == "Winner").unwrap();
    assert_eq!(winner.rec.net_units, 3_350_000 * UNIT_SCALE);
    let returned = canonical.events.iter().filter(|event| {
        event.action == ActionKind::UncalledReturn as u8
    }).collect::<Vec<_>>();
    assert_eq!(returned.len(), 1);
    assert_eq!(returned[0].street, Street::Preflop as u8);
}

#[test]
fn wpn_mtt_does_not_duplicate_an_explicit_uncalled_return() {
    let explicit = MISSING_UNCALLED_MTT.replace(
        "Folder folds\nWinner collected",
        "Folder folds\nUncalled bet (41637552.00) returned to Winner\nWinner collected",
    );
    assert_eq!(returned_amounts(&explicit), vec![41_637_552 * UNIT_SCALE]);
    let canonical = canonicalize_and_verify(parse_hand_auto(&explicit).unwrap(), 2, 1)
        .expect("verify explicit WPN uncalled return");
    assert_eq!(canonical.accounting.imbalance_units, 0);
    assert_eq!(canonical.accounting.total_returned, 41_637_552 * UNIT_SCALE);
}
