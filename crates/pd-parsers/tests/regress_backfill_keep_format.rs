use pd_model::{canonicalize_and_verify, hand_flags, GameFormat, Room};
use pd_parsers::parse_hand_auto;
use pd_parsers::tournament_meta::reclassify_raw_header;

const PLAIN_HEADER: &str = "\
PokerStars Hand #9201: Tournament #7901, $9.20+$0.80 USD Hold'em No Limit - Level I (100/200) - 2026/01/15 10:00:00 UTC
Table '7901 1' 6-max Seat #1 is the button
Seat 1: Alice (5000 in chips)
Seat 2: Bob (5000 in chips)
Bob: posts small blind 100
Alice: posts big blind 200
*** HOLE CARDS ***
Dealt to Alice [Ah Ad]
Bob: folds
Uncalled bet (100) returned to Alice
Alice collected 200 from pot
*** SUMMARY ***
Total pot 200 | Rake 0
";

// Stored record as import writes it after a file-name hint: format plus the matching PKO flag.
fn set_format(rec: &mut pd_model::HandRec, fmt: GameFormat) {
    rec.format = fmt as u8;
    if matches!(fmt, GameFormat::Pko | GameFormat::BattleRoyale) {
        rec.flags |= hand_flags::HAS_PKO;
    }
}

fn stored_rec_with_format(fmt: GameFormat) -> pd_model::HandRec {
    let raw = parse_hand_auto(PLAIN_HEADER).expect("parse");
    let mut rec = canonicalize_and_verify(raw, 1, 1).expect("canonical").hand_rec;
    set_format(&mut rec, fmt);
    rec
}

const GG_SILENT: &str = "\
Poker Hand #TM9912001: Tournament #56001, Sunday Special $10 Hold'em No Limit - Level1(50/100) - 2026/06/01 10:00:00
Table '56001 1' 6-max Seat #1 is the button
Seat 1: Hero (10000 in chips)
Seat 2: Villain (10000 in chips)
Hero: posts small blind 50
Villain: posts big blind 100
*** HOLE CARDS ***
Dealt to Hero [Ah Ad]
Hero: folds
Uncalled bet (50) returned to Villain
Villain collected 100 from pot
*** SUMMARY ***
Total pot 100 | Rake 0
";

// E2E-102: a stored Pko/Satellite/BattleRoyale from a file-name hint stays when the GG header is silent.
#[test]
fn silent_gg_header_keeps_stored_hint_formats() {
    let raw = parse_hand_auto(GG_SILENT).expect("parse");
    let base = canonicalize_and_verify(raw, 1, 1).expect("canonical").hand_rec;
    for fmt in [GameFormat::Pko, GameFormat::Satellite, GameFormat::BattleRoyale] {
        let mut rec = base;
        set_format(&mut rec, fmt);
        let upd = reclassify_raw_header(Room::GGPoker, GG_SILENT, &rec);
        assert_eq!(upd.map(|u| u.0), None, "stored {fmt:?} must be kept");
    }
}

// E2E-102: a header that names another format still corrects the stored value.
#[test]
fn explicit_header_still_overrides_stored_format() {
    let sat = PLAIN_HEADER.replace("$9.20+$0.80 USD", "$9.20+$0.80 USD Satellite");
    let rec = stored_rec_with_format(GameFormat::Pko);
    let upd = reclassify_raw_header(Room::PokerStars, &sat, &rec).expect("must change");
    assert_eq!(upd.0, GameFormat::Satellite as u8);
}
