//! One GG hand saved by two players at the table: each file names its own seat and hides the
//! other one behind a hex id. Merging the copies must not lose either name silently.

use pd_model::{canonicalize_and_verify, CanonicalHand, Room};
use pd_parsers::parse_hand_auto;
use pd_storage::{Database, IngestOptions, UploadReceipt};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

const HANDS: [&str; 2] = [
    "\
Poker Hand #TM9000000001: Tournament #900000001, Example Daily $10 Hold'em No Limit - Level1(50/100(10)) - 2026/01/05 12:00:00
Table '1' 6-max Seat #1 is the button
Seat 1: <1> (10,000 in chips)
Seat 2: c3d4e5f6 (10,000 in chips)
Seat 3: <3> (10,000 in chips)
Seat 4: d4e5f6a7 (10,000 in chips)
<1>: posts the ante 10
c3d4e5f6: posts the ante 10
<3>: posts the ante 10
d4e5f6a7: posts the ante 10
c3d4e5f6: posts small blind 50
<3>: posts big blind 100
*** HOLE CARDS ***
Dealt to <1> <cards 1: As Kd>
Dealt to c3d4e5f6 
Dealt to <3> <cards 3: Qh Qs>
Dealt to d4e5f6a7 
d4e5f6a7: folds
<1>: raises 150 to 250
c3d4e5f6: folds
<3>: calls 150
*** FLOP *** [Ah 7c 2d]
<3>: checks
<1>: bets 300
<3>: folds
Uncalled bet (300) returned to <1>
*** SHOWDOWN ***
<1> collected 590 from pot
*** SUMMARY ***
Total pot 590 | Rake 0 | Jackpot 0 | Bingo 0 | Fortune 0 | Tax 0
Board [Ah 7c 2d]
Seat 1: <1> (button) won (590)
Seat 2: c3d4e5f6 (small blind) folded before Flop
Seat 3: <3> (big blind) folded on the Flop
Seat 4: d4e5f6a7 folded before Flop",
    "\
Poker Hand #TM9000000002: Tournament #900000001, Example Daily $10 Hold'em No Limit - Level1(50/100(10)) - 2026/01/05 12:01:30
Table '1' 6-max Seat #2 is the button
Seat 1: <1> (10,330 in chips)
Seat 2: c3d4e5f6 (9,940 in chips)
Seat 3: <3> (9,740 in chips)
Seat 4: d4e5f6a7 (9,990 in chips)
<1>: posts the ante 10
c3d4e5f6: posts the ante 10
<3>: posts the ante 10
d4e5f6a7: posts the ante 10
<3>: posts small blind 50
d4e5f6a7: posts big blind 100
*** HOLE CARDS ***
Dealt to <1> <cards 1: Jc Td>
Dealt to c3d4e5f6 
Dealt to <3> <cards 3: 9h 8h>
Dealt to d4e5f6a7 
<1>: raises 150 to 250
c3d4e5f6: folds
<3>: calls 200
d4e5f6a7: folds
*** FLOP *** [Kc 8d 3s]
<3>: checks
<1>: checks
*** TURN *** [Kc 8d 3s] [5h]
<3>: bets 400
<1>: folds
Uncalled bet (400) returned to <3>
*** SHOWDOWN ***
<3> collected 640 from pot
*** SUMMARY ***
Total pot 640 | Rake 0 | Jackpot 0 | Bingo 0 | Fortune 0 | Tax 0
Board [Kc 8d 3s 5h]
Seat 1: <1> folded on the Turn
Seat 2: c3d4e5f6 (button) folded before Flop
Seat 3: <3> (small blind) won (640)
Seat 4: d4e5f6a7 (big blind) folded before Flop",
];

const ID_OF_SEAT_1: &str = "a1b2c3d4";
// GG drops leading zeros, so an id can have seven digits.
const ID_OF_SEAT_3: &str = "2c3d4e5";

/// The hand text with these names on seats 1 and 3 and the hole cards of `owner` only.
fn raw(hand: &str, owner: u8, seat_1: &str, seat_3: &str) -> String {
    hand.lines()
        .map(|line| {
            let line = match line.split_once(" <cards ") {
                Some((dealt, cards)) => {
                    let (seat, cards) = cards.trim_end_matches('>').split_once(": ").unwrap();
                    if seat == owner.to_string() {
                        format!("{dealt} [{cards}]")
                    } else {
                        format!("{dealt} ")
                    }
                }
                None => line.to_owned(),
            };
            line.replace("<1>", seat_1).replace("<3>", seat_3) + "\n"
        })
        .collect()
}

/// Both hands as saved by the player in seat 1 or 3, who is called `nick` in the file.
fn saved_by(owner: u8, nick: &str) -> Vec<CanonicalHand> {
    let (seat_1, seat_3) = if owner == 1 { (nick, ID_OF_SEAT_3) } else { (ID_OF_SEAT_1, nick) };
    HANDS
        .iter()
        .map(|hand| {
            let text = raw(hand, owner, seat_1, seat_3);
            canonicalize_and_verify(parse_hand_auto(&text).unwrap(), 0, 0).unwrap()
        })
        .collect()
}

struct TestDb {
    db: Database,
    dir: PathBuf,
}

impl TestDb {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("pd_gg_names_{tag}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        Self { db: Database::open_or_create(Path::new(&dir)).unwrap(), dir }
    }

    fn import(&mut self, hands: Vec<CanonicalHand>) -> UploadReceipt {
        self.db.ingest_hands("copy.txt", hands, vec![]).unwrap()
    }

    /// Hands counted for this name; `None` when the player list does not have it.
    fn hands_of(&self, name: &str) -> Option<usize> {
        let id = self.db.resolve_player_id(Room::GGPoker, name).unwrap()?;
        Some(self.db.iter_player_hands(id).count())
    }

    fn assert_consistent(&self) {
        let report = self.db.verify_restore_integrity().unwrap();
        assert!(report.ok, "{:?} {:?}", report.errors, report.raw_name_mismatches);
    }
}

impl Drop for TestDb {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// What the receipt says about names that did not reach the stored hands; `null` when nothing.
fn hidden_seats(receipt: &UploadReceipt) -> Value {
    serde_json::to_value(receipt).unwrap()["hidden_seats"].take()
}

fn reported(player: &str, id: &str) -> Value {
    json!({ player: { "hands": 2, "ids": [id] } })
}

#[test]
fn copies_imported_together_keep_both_names() {
    for (case, first, second) in [("a_b", (1, "NickA"), (3, "NickB")), ("b_a", (3, "NickB"), (1, "NickA"))] {
        let mut t = TestDb::new(case);
        let mut hands = saved_by(first.0, first.1);
        hands.extend(saved_by(second.0, second.1));

        let receipt = t.import(hands);
        assert_eq!((receipt.hands_inserted, receipt.hands_deduped, receipt.cards_merged), (2, 2, 2), "{case}");
        assert_eq!(hidden_seats(&receipt), Value::Null, "{case}");

        assert_eq!((t.hands_of("NickA"), t.hands_of("NickB")), (Some(2), Some(2)), "{case}");
        assert_eq!((t.hands_of(ID_OF_SEAT_1), t.hands_of(ID_OF_SEAT_3)), (None, None), "{case}");
        // The text is the first copy with the second name in it, and nothing else touched.
        for (uid, hand) in (1..).zip(HANDS) {
            assert_eq!(
                t.db.get_raw_hand_by_uid(uid).unwrap().unwrap().trim_end(),
                raw(hand, first.0, "NickA", "NickB").trim_end(),
                "{case}, hand {uid}"
            );
        }
        t.assert_consistent();
    }
}

#[test]
fn a_name_missing_from_stored_hands_is_reported() {
    for (case, first, second, id) in [
        ("stored_a", (1, "NickA"), (3, "NickB"), ID_OF_SEAT_3),
        ("stored_b", (3, "NickB"), (1, "NickA"), ID_OF_SEAT_1),
        // The owner of a file may well have a nick that looks like a hidden id.
        ("digits", (1, "NickA"), (3, "777777"), ID_OF_SEAT_3),
    ] {
        let mut t = TestDb::new(case);
        assert_eq!(hidden_seats(&t.import(saved_by(first.0, first.1))), Value::Null, "{case}");

        let receipt = t.import(saved_by(second.0, second.1));
        assert_eq!((receipt.hands_inserted, receipt.hands_deduped, receipt.cards_merged), (0, 2, 2), "{case}");
        assert_eq!(hidden_seats(&receipt), reported(second.1, id), "{case}");
        // The report is true: the stored hands belong to the id.
        assert_eq!((t.hands_of(second.1), t.hands_of(id)), (None, Some(2)), "{case}");
        t.assert_consistent();

        // The stored hands are still under the hidden id, so a duplicate with a named GG owner
        // truthfully reports it even when no new hole cards are merged (e.g. showdown hands).
        let again = t.import(saved_by(second.0, second.1));
        assert_eq!((again.hands_deduped, again.cards_merged), (2, 0), "{case}");
        assert_eq!(hidden_seats(&again), reported(second.1, id), "{case}");

        // Rollback takes the cards away, so the next import merges and reports them again.
        assert!(t.db.rollback_upload(receipt.upload_id).unwrap());
        let receipt = t.import(saved_by(second.0, second.1));
        assert_eq!(hidden_seats(&receipt), reported(second.1, id), "{case}");
    }
}

#[test]
fn copies_in_different_chunks_of_one_import_are_reported_even_when_it_is_cancelled() {
    let mut t = TestDb::new("chunks");
    let upload = t.db.begin_streaming_upload("both folders", IngestOptions::default()).unwrap();
    for hands in [saved_by(1, "NickA"), saved_by(3, "NickB")] {
        t.db.append_upload_chunk(upload, hands, vec![]).unwrap();
    }
    // Cancelling keeps the committed chunks with the merged cards.
    let receipt = t.db.cancel_streaming_upload(upload, false).unwrap();
    assert_eq!((receipt.hands_inserted, receipt.cards_merged), (2, 2));
    assert_eq!(hidden_seats(&receipt), reported("NickB", ID_OF_SEAT_3));
    assert_eq!((t.hands_of("NickB"), t.hands_of(ID_OF_SEAT_3)), (None, Some(2)));
}

#[test]
fn hero_is_a_placeholder_not_a_name() {
    // Without "replace Hero with my nick" both owners are `Hero`: taking that name would seat one
    // player twice.
    let mut together = TestDb::new("hero_together");
    let mut hands = saved_by(1, "Hero");
    hands.extend(saved_by(3, "Hero"));
    assert_eq!(hidden_seats(&together.import(hands)), Value::Null);
    assert_eq!((together.hands_of("Hero"), together.hands_of(ID_OF_SEAT_3)), (Some(2), Some(2)));
    together.assert_consistent();

    let mut apart = TestDb::new("hero_apart");
    apart.import(saved_by(1, "Hero"));
    assert_eq!(hidden_seats(&apart.import(saved_by(3, "Hero"))), Value::Null);
}

#[test]
fn one_nick_for_both_files_is_not_a_second_seat() {
    // Both folders set to `NickA` is a mistake: seat 3 is somebody else, so neither rename it nor
    // advise to add its id to the alias of `NickA`.
    let mut together = TestDb::new("nick_together");
    let mut hands = saved_by(1, "NickA");
    hands.extend(saved_by(3, "NickA"));
    assert_eq!(hidden_seats(&together.import(hands)), Value::Null);
    assert_eq!((together.hands_of("NickA"), together.hands_of(ID_OF_SEAT_3)), (Some(2), Some(2)));

    let mut apart = TestDb::new("nick_apart");
    apart.import(saved_by(1, "NickA"));
    let receipt = apart.import(saved_by(3, "NickA"));
    assert_eq!(receipt.cards_merged, 2);
    assert_eq!(hidden_seats(&receipt), Value::Null);
}

#[test]
fn five_char_hidden_id_is_recovered_and_owner_hex_nick_is_protected() {
    let mut t = TestDb::new("five_char");
    let text_a = raw(HANDS[0], 1, "faded", "9a1b2");
    let text_b = raw(HANDS[0], 3, "a1b2c", "NickB");
    let hand_a = canonicalize_and_verify(parse_hand_auto(&text_a).unwrap(), 0, 0).unwrap();
    let hand_b = canonicalize_and_verify(parse_hand_auto(&text_b).unwrap(), 0, 0).unwrap();
    let receipt = t.import(vec![hand_a, hand_b]);
    assert_eq!((receipt.hands_inserted, receipt.hands_deduped), (1, 1));
    // Owner's real 5-char hex nick `faded` stays untouched; opponent's 5-char hidden id `9a1b2`
    // is replaced by `NickB`.
    assert_eq!((t.hands_of("faded"), t.hands_of("NickB")), (Some(1), Some(1)));
    assert_eq!((t.hands_of("9a1b2"), t.hands_of("a1b2c")), (None, None));
    t.assert_consistent();
}

#[test]
fn showdown_copy_without_new_cards_still_reports_hidden_seat() {
    let showdown_hand = "\
Poker Hand #TM9000000009: Tournament #900000001, Example Daily $10 Hold'em No Limit - Level1(50/100(10)) - 2026/01/05 12:05:00
Table '1' 6-max Seat #1 is the button
Seat 1: <1> (10,000 in chips)
Seat 2: c3d4e5f6 (10,000 in chips)
Seat 3: <3> (10,000 in chips)
<1>: posts the ante 10
c3d4e5f6: posts the ante 10
<3>: posts the ante 10
c3d4e5f6: posts small blind 50
<3>: posts big blind 100
*** HOLE CARDS ***
Dealt to <1> <cards 1: As Kd>
Dealt to c3d4e5f6 
Dealt to <3> <cards 3: Qh Qs>
c3d4e5f6: folds
<1>: raises 150 to 250
<3>: calls 150
*** FLOP *** [Ah 7c 2d]
<3>: checks
<1>: checks
*** TURN *** [Ah 7c 2d] [5s]
<3>: checks
<1>: checks
*** RIVER *** [Ah 7c 2d 5s] [2c]
<3>: checks
<1>: checks
*** SHOWDOWN ***
<1>: shows [As Kd]
<3>: shows [Qh Qs]
<1> collected 580 from pot
*** SUMMARY ***
Total pot 580 | Rake 0 | Jackpot 0 | Bingo 0 | Fortune 0 | Tax 0
Board [Ah 7c 2d 5s 2c]
Seat 1: <1> (button) showed [As Kd] and won (580)
Seat 2: c3d4e5f6 (small blind) folded before Flop
Seat 3: <3> (big blind) showed [Qh Qs] and lost";
    let mut t = TestDb::new("showdown");
    let first = canonicalize_and_verify(
        parse_hand_auto(&raw(showdown_hand, 1, "NickA", "9a1b2")).unwrap(),
        0,
        0,
    )
    .unwrap();
    let second = canonicalize_and_verify(
        parse_hand_auto(&raw(showdown_hand, 3, "a1b2c3d4", "NickB")).unwrap(),
        0,
        0,
    )
    .unwrap();
    assert_eq!(hidden_seats(&t.import(vec![first])), Value::Null);
    let receipt = t.import(vec![second]);
    assert_eq!((receipt.hands_deduped, receipt.cards_merged), (1, 0));
    assert_eq!(hidden_seats(&receipt), json!({ "NickB": { "hands": 1, "ids": ["9a1b2"] } }));
}
