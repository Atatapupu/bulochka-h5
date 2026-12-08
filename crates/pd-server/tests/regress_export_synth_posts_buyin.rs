//! Regression tests for the synthesized PokerStars export (`build_export_hh` without stored raw text):
//! tournament buy-in split and straddle post wording.

use pd_model::hand_flags;
use pd_server::handlers_hands::build_export_hh;
use pd_storage::Database;

const MTT: &str = "\
PokerStars Hand #800001: Tournament #9001, $9.00+$1.00 USD Hold'em No Limit - Level I (10/20) - 2026/05/01 12:00:00 UTC
Table '9001 1' 6-max Seat #1 is the button
Seat 1: Hero (1500 in chips)
Seat 2: Vil (1500 in chips)
Vil: posts small blind 10
Hero: posts big blind 20
*** HOLE CARDS ***
Dealt to Hero [Ah Kd]
Vil: folds
Uncalled bet (10) returned to Hero
Hero collected 20 from pot
*** SUMMARY ***
Total pot 20 | Rake 0
Seat 1: Hero (button) collected (20)
Seat 2: Vil (small blind) folded before Flop
";

const STRADDLE: &str = "\
PokerStars Hand #800002:  Hold'em No Limit ($0.50/$1.00 USD) - 2026/05/02 12:00:00 UTC
Table 'Strad' 6-max Seat #1 is the button
Seat 1: Hero ($100.00 in chips)
Seat 2: SBp ($100.00 in chips)
Seat 3: BBp ($100.00 in chips)
Seat 4: Strad ($100.00 in chips)
SBp: posts small blind $0.50
BBp: posts big blind $1.00
Strad: posts straddle $2.00
*** HOLE CARDS ***
Dealt to Hero [Ah Kd]
Hero: raises $4.00 to $6.00
SBp: folds
BBp: folds
Strad: folds
Uncalled bet ($4.00) returned to Hero
Hero collected $5.50 from pot
*** SUMMARY ***
Total pot $5.50 | Rake $0
Seat 1: Hero (button) collected ($5.50)
";

fn open(tag: &str) -> (Database, std::path::PathBuf) {
    let dir = std::env::temp_dir().join(format!("pd_regress_posts_buyin_{tag}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let db = Database::open_or_create(&dir.join("t.pddb")).unwrap();
    (db, dir)
}

fn ingest(db: &mut Database, src: &str) -> pd_storage::StoredHand {
    let mut raw = pd_parsers::parse_hand_auto(src).expect("parse");
    raw.raw_text.clear();
    let ch = pd_model::canonicalize_and_verify(raw, 1, 1).expect("canonicalize");
    db.ingest_hands("regress", vec![ch], vec![]).unwrap();
    db.get_hand_by_uid(1).unwrap().expect("stored hand")
}

fn buyin_round_trip(tag: &str, pko: bool) {
    let (mut db, dir) = open(tag);
    let mut stored = ingest(&mut db, MTT);
    if pko {
        stored.hand.flags |= hand_flags::HAS_PKO;
    }
    let mut bad = Vec::new();
    for total in 1..=3000i32 {
        stored.hand.buyin_cents = total;
        let hh = build_export_hh(&db, &stored, None);
        let parsed = pd_parsers::parse_hand_auto(&hh).expect("re-parse");
        if parsed.buyin_cents != total {
            bad.push((total, parsed.buyin_cents, hh.lines().next().unwrap().to_string()));
        }
    }
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
    assert!(bad.is_empty(), "{} totals changed on re-import, first: {:?}", bad.len(), &bad[..bad.len().min(3)]);
}

#[test]
fn mtt_buyin_survives_export_reimport_for_every_total() {
    // SHH-102
    buyin_round_trip("mtt", false);
}

#[test]
fn pko_buyin_survives_export_reimport_for_every_total() {
    // SHH-102
    buyin_round_trip("pko", true);
}

#[test]
fn exported_straddle_reimports_as_straddle_with_same_amount() {
    // SHH-103
    let (mut db, dir) = open("strad");
    let stored = ingest(&mut db, STRADDLE);
    let hh = build_export_hh(&db, &stored, None);
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
    assert!(hh.contains("Strad: posts straddle $2.00"), "export:\n{hh}");
    let src = pd_parsers::parse_hand_auto(STRADDLE).unwrap();
    let parsed = pd_parsers::parse_hand_auto(&hh).expect("re-parse");
    assert!(parsed.straddle_units > 0, "straddle flag lost, export:\n{hh}");
    assert_eq!(parsed.straddle_units, src.straddle_units);
}
