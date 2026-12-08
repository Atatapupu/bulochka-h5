use pd_model::{canonicalize_and_verify, hand_flags, GameFormat, Room};
use pd_parsers::parse_hand_auto;
use pd_parsers::tournament_meta::reclassify_raw_header;

fn hand(nick: &str, bounty_suffix: &str) -> String {
    format!(
        "\
PokerStars Hand #9101: Tournament #7801, $9.20+$0.80 USD Hold'em No Limit - Level I (100/200) - 2026/01/15 10:00:00 UTC
Table '7801 1' 6-max Seat #1 is the button
Seat 1: {nick} (5000 in chips{bounty_suffix})
Seat 2: Bob (5000 in chips{bounty_suffix})
Bob: posts small blind 100
{nick}: posts big blind 200
*** HOLE CARDS ***
Dealt to {nick} [Ah Ad]
Bob: folds
Uncalled bet (100) returned to {nick}
{nick} collected 200 from pot
*** SUMMARY ***
Total pot 200 | Rake 0
"
    )
}

fn reclassified(text: &str) -> (u8, u32) {
    let raw = parse_hand_auto(text).expect("parse");
    let ch = canonicalize_and_verify(raw, 1, 1).expect("canonical");
    let rec = ch.hand_rec;
    match reclassify_raw_header(Room::PokerStars, text, &rec) {
        Some(upd) => (upd.0, upd.4),
        None => (rec.format, rec.flags),
    }
}

// TMT-101: a nickname containing "bounty" must not turn a plain MTT into PKO.
#[test]
fn nickname_with_bounty_stays_plain_mtt() {
    let (fmt, flags) = reclassified(&hand("BountyKing", ""));
    assert_eq!(fmt, GameFormat::Mtt as u8);
    assert_eq!(flags & hand_flags::HAS_PKO, 0);
}

// TMT-101: a real "$x bounty" seat suffix still marks the hand as PKO.
#[test]
fn real_seat_bounty_suffix_still_pko() {
    let (fmt, flags) = reclassified(&hand("Alice", ", $4.90 bounty"));
    assert_eq!(fmt, GameFormat::Pko as u8);
    assert_ne!(flags & hand_flags::HAS_PKO, 0);
}
