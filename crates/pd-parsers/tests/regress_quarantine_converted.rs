//! Check the reader and exact money flow together. A parsed header alone
//! does not establish that a converted hand survived import.
use pd_model::{ActionKind, Position, QuarantineReason, Room, UNIT_SCALE, canonicalize_and_verify};
use pd_parsers::{archive::split_hands_str, parse_hand_auto};

const CASH: &str =
    "PokerStars Hand #8711910001: Hold'em No Limit ($0.50/$1.00 USD) - 2026/06/01 10:00:00 UTC
Table 'PPP_0001' 6-max Seat #1 is the button
Seat 1: Nova ($50 in chips)
Seat 2: Sky ($50 in chips)
Seat 3: Maple ($50 in chips)
Sky: posts small blind $0.50
Maple: posts big blind $1.00
*** HOLE CARDS ***
Dealt to Nova [Ah Ks]
Nova: raises $2 to $3
Sky: folds
Maple: calls $2
*** FLOP *** [As 7d 2c]
Maple: checks
Nova: bets $4
Maple: folds
Uncalled bet ($4) returned to Nova
Nova collected $6.20 from pot
*** SUMMARY ***
Total pot $6.50 | Rake $0.30
Board [As 7d 2c]";

fn native_wpn() -> String {
    CASH.replace(
        "PokerStars Hand #8711910001: Hold'em No Limit ($0.50/$1.00 USD)",
        "Hand #8711910001 - Holdem (No Limit) - $0.50/$1.00",
    )
    .replace("Table 'PPP_0001'", "Atlas")
    .replace(" in chips", "")
    .replace("Sky: ", "Sky ")
    .replace("Maple: ", "Maple ")
    .replace("Nova: ", "Nova ")
    .replace("posts ", "posts the ")
}

fn check(text: &str, room: Room, dead: i64) {
    let hands = split_hands_str(text);
    assert_eq!(hands.len(), 1, "{room:?}");
    let raw = parse_hand_auto(&hands[0]).unwrap();
    assert_eq!(raw.room, room);
    let hand = canonicalize_and_verify(raw, 1, 1).unwrap();
    let unit = UNIT_SCALE;
    let acc = &hand.accounting;
    assert_eq!(hand.hand_rec.bb_units, unit);
    assert_eq!(acc.imbalance_units, 0);
    assert_eq!(acc.total_put_in, 105 * unit / 10 + dead);
    assert_eq!(acc.total_returned, 4 * unit);
    assert_eq!(acc.total_collected, 62 * unit / 10 + dead);
    assert_eq!(acc.rake_units, 3 * unit / 10);
    assert_eq!(hand.players.len(), 3);
    for (seat, pos, tenths) in [
        (1, Position::Btn, 32),
        (2, Position::Sb, -5),
        (3, Position::Bb, -30),
    ] {
        let player = hand.players.iter().find(|p| p.rec.seat_no == seat).unwrap();
        assert_eq!(player.rec.position, pos as u8);
        assert_eq!(player.rec.net_units, tenths * unit / 10);
    }
    let count = |action: ActionKind| {
        hand.events
            .iter()
            .filter(|e| e.action == action as u8)
            .count()
    };
    assert_eq!(count(ActionKind::Raise), 1);
    assert_eq!(count(ActionKind::Call), 1);
    assert_eq!(count(ActionKind::Collect), 1);
    assert_eq!(count(ActionKind::PostDead), usize::from(dead != 0));
}

#[test]
fn audit_colon_delimiter_cannot_hide_a_shorter_seated_name() {
    // Nova: posts as "Nova:: posts", while Nova raises as "Nova: raises".
    let text = CASH.replace("Sky", "Nova:");
    for (prefix, room) in [
        ("PPP_", Room::PPPoker),
        ("VBET_", Room::VBet),
        ("CGG_", Room::ClubGG),
    ] {
        let raw = text.replace("PPP_", prefix);
        check(&raw, room, 0);
        check(&raw.replace(": posts", ":\tposts").replace(": raises", ":\traises"), room, 0);
        let bad = raw.replace("6.20", "7.20");
        assert!(matches!(
            parse_hand_auto(&bad).and_then(|r| canonicalize_and_verify(r, 1, 1)),
            Err(QuarantineReason::ChipImbalance { .. })
        ));
    }
}

#[test]
fn shared_name_prefix_does_not_move_actions_or_the_payout_to_another_seat() {
    check(&CASH.replace("Nova", "Sky: Nova"), Room::PPPoker, 0);
    let missing = CASH
        .replace("Nova collected $6.20 from pot", "")
        .replace("Nova", "Nova collected $6.20")
        + "\nSeat 1: Nova collected $6.20 (button) did not show";
    assert!(
        parse_hand_auto(&missing)
            .and_then(|r| canonicalize_and_verify(r, 1, 1))
            .is_err()
    );
}

#[test]
fn converted_posts_stakes_and_payout_variants_keep_the_same_ledger() {
    for (prefix, room, old, new) in [
        ("PDOM_", Room::Pokerdom, "0.50/$1.00", "0.50 / $1.00"),
        ("XPK_", Room::XPoker, ": posts", ":posts"),
        ("CGG_", Room::ClubGG, ": posts", ":\tposts"),
        ("VBET_", Room::VBet, "raises $2 to", "raises to"),
        ("CHC_", Room::Chico, "Nova collected", "Nova: collected"),
        ("SPMA_", Room::Suprema, "$", "$\u{a0}"),
    ] {
        let text = CASH.replace("PPP_", prefix).replace(old, new);
        check(&text, room, 0);
        let bad = text.replace("6.20", "7.20");
        assert!(
            matches!(
                parse_hand_auto(&bad).and_then(|r| canonicalize_and_verify(r, 1, 1)),
                Err(QuarantineReason::ChipImbalance { .. })
            ),
            "{room:?}"
        );
    }
    let summary = "\nSeat 1: Nova (button) collected $6.20 from pot";
    let text = CASH.replace("PPP_", "WPTG_");
    check(
        &(text.replace("Nova collected $6.20 from pot", "") + summary),
        Room::WptGlobal,
        0,
    );
    check(&(text + summary), Room::WptGlobal, 0);
}

#[test]
fn native_wpn_accepts_explicit_targets_and_dead_posts_without_losing_rake() {
    let wpn = native_wpn();
    check(&wpn.replace("raises $2 to", "raises to"), Room::Wpn, 0);
    check(&wpn.replace('$', "$\u{a0}"), Room::Wpn, 0);
    check(
        &wpn.replace(
            "*** HOLE CARDS ***",
            "Nova posts dead blind $0.50\n*** HOLE CARDS ***",
        )
        .replace("6.20", "6.70")
        .replace("6.50", "7.00"),
        Room::Wpn,
        UNIT_SCALE / 2,
    );
    let big = wpn.replace("$0.50/$1.00", "$101/$202");
    assert_eq!(parse_hand_auto(&big).unwrap().bb_units, 202 * UNIT_SCALE);
    let dup = wpn.replace("Ah Ks", "As Ks");
    assert!(matches!(
        parse_hand_auto(&dup).and_then(|r| canonicalize_and_verify(r, 1, 1)),
        Err(QuarantineReason::DuplicateCard(_))
    ));
}
