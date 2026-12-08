use pd_model::{canonicalize_and_verify, hand_flags, GameFormat, Room};
use pd_parsers::parse_hand_auto;
use pd_parsers::tournament_meta::{reclassify_raw_header, reclassify_raw_header_with_source};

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

// E2E-102 round 2: matrix helpers. A header that yields plain Mtt, a stored hint format, a path kind.
fn matrix_rec(room: Room, raw: &str, fmt: GameFormat) -> pd_model::HandRec {
    let parsed = parse_hand_auto(raw).expect("parse");
    let mut rec = canonicalize_and_verify(parsed, 1, 1).expect("canonical").hand_rec;
    set_format(&mut rec, fmt);
    let _ = room;
    rec
}

fn matrix_rooms() -> Vec<(Room, String)> {
    vec![
        (Room::GGPoker, GG_SILENT.to_string()),
        (Room::Chico, PLAIN_HEADER.replace("Table '7901 1'", "Table 'CHC_7901 1'")),
        (Room::Wpn, PLAIN_HEADER.replace("Table '7901 1'", "Table 'WPN_7901 1'")),
    ]
}

const MATRIX_STORED: [GameFormat; 3] = [GameFormat::Pko, GameFormat::Satellite, GameFormat::BattleRoyale];

// Format backfill ends up with: the updated value, or the stored one when nothing changes.
fn matrix_outcome(room: Room, path: Option<&str>, raw: &str, stored: GameFormat) -> GameFormat {
    let rec = matrix_rec(room, raw, stored);
    reclassify_raw_header_with_source(room, path, raw, &rec)
        .map(|u| GameFormat::from_u8(u.0))
        .unwrap_or(stored)
}

// E2E-102: no path (folder, several files, auto-import) may hide the hint: the stored format stays.
#[test]
fn matrix_no_path_keeps_stored_hint_format() {
    for (room, raw) in matrix_rooms() {
        for stored in MATRIX_STORED {
            assert_eq!(matrix_outcome(room, None, &raw, stored), stored, "{room:?} stored {stored:?}");
        }
    }
}

// E2E-102: an archive named without a hint may hold hinted entries: the stored format stays (any letter case).
#[test]
fn matrix_archive_path_keeps_stored_hint_format() {
    for path in ["/x/neutral.zip", "/x/neutral.7Z", "C:\\x\\neutral.tar", "/x/neutral.RAR", "/x/neutral.gz"] {
        for (room, raw) in matrix_rooms() {
            for stored in MATRIX_STORED {
                assert_eq!(
                    matrix_outcome(room, Some(path), &raw, stored),
                    stored,
                    "{room:?} stored {stored:?} path {path}"
                );
            }
        }
    }
}

// E2E-102: one plain hand file without a hint in its name: import saw the same name, so the
// stored value cannot come from a hint and the header correction of the stack base stays (plain Mtt).
#[test]
fn matrix_plain_file_without_hint_rederives_from_header() {
    for path in ["/x/hands.txt", "/x/neutral.XML", "C:\\x\\session.hh", "/x/table.log"] {
        for (room, raw) in matrix_rooms() {
            for stored in MATRIX_STORED {
                assert_eq!(
                    matrix_outcome(room, Some(path), &raw, stored),
                    GameFormat::Mtt,
                    "{room:?} stored {stored:?} path {path}"
                );
            }
        }
    }
}

// E2E-102: a plain file whose name carries a hint: the hint branch decides, as on the stack base.
#[test]
fn matrix_hinted_file_name_decides() {
    for (path, want) in [("/x/GG_PKO_1.txt", GameFormat::Pko), ("/x/Chico_Satellite.txt", GameFormat::Satellite)] {
        for (room, raw) in matrix_rooms() {
            for stored in MATRIX_STORED {
                assert_eq!(
                    matrix_outcome(room, Some(path), &raw, stored),
                    want,
                    "{room:?} stored {stored:?} path {path}"
                );
            }
        }
    }
}

// E2E-102: an explicit header marker still overrides the stored format for None, archive and plain paths.
#[test]
fn matrix_explicit_header_marker_overrides_for_every_path_kind() {
    let sat = PLAIN_HEADER.replace("$9.20+$0.80 USD", "$9.20+$0.80 USD Satellite");
    for path in [None, Some("/x/neutral.zip"), Some("/x/neutral.7Z"), Some("/x/hands.txt")] {
        assert_eq!(
            matrix_outcome(Room::PokerStars, path, &sat, GameFormat::Pko),
            GameFormat::Satellite,
            "path {path:?}"
        );
    }
}

const P888_BLAST_HEADER: &str = "\
***** 888poker Hand History for Game 1234567 *****
Tournament #123456789 $11.11 + $1.11 - Table #11 9 Max (Real Money)
";

// E2E-102 (888 BLAST, checked, no defect): reclassify keeps a stored BlastSpin for 888 by itself.
#[test]
fn matrix_888_blast_stored_format_is_kept_for_none_path() {
    let base = matrix_rec(Room::PokerStars, PLAIN_HEADER, GameFormat::BlastSpin);
    for path in [None, Some("/x/hands.txt"), Some("/x/neutral.zip")] {
        let upd = reclassify_raw_header_with_source(Room::Poker888, path, P888_BLAST_HEADER, &base);
        assert_eq!(upd.map(|u| u.0).unwrap_or(GameFormat::BlastSpin as u8), GameFormat::BlastSpin as u8, "path {path:?}");
    }
}
