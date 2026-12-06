use pd_model::{
    canonicalize_and_verify, ActionKind, BoardSet, Card, CanonicalHand, Currency, GameFormat,
    GameType, HoleCards, RawEvent, RawParsedHand, RawSeat, Room, Street,
};
use pd_storage::{Database, IngestOptions};
use std::fs;
use std::path::PathBuf;

struct TempDb(PathBuf);

impl TempDb {
    fn new(label: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "pddb_regress_{label}_{}.pddb",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        Self(dir)
    }
}

impl Drop for TempDb {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn seat(no: u8, name: &str, stack: i64, cards: &str) -> RawSeat {
    RawSeat {
        seat_no: no,
        player_name: name.into(),
        starting_stack: stack,
        bounty: 0,
        hole_cards: HoleCards::parse_tokens(cards),
        is_hero: !cards.is_empty(),
        is_sitting_out: false,
        showed_hand: false,
        mucked_hand: false,
    }
}

fn sample_hand(hand_id: &str, ts: i64) -> CanonicalHand {
    let raw = RawParsedHand {
        room: Room::Poker888,
        room_hand_id: hand_id.to_string(),
        tournament_id: None,
        table_name: "TableAlpha".into(),
        game_type: GameType::Nlh,
        format: GameFormat::Cash,
        currency: Currency::Usd,
        table_max: 6,
        button_seat: 1,
        timestamp_utc: ts,
        sb_units: 5_000,
        bb_units: 10_000,
        ante_units: 0,
        straddle_units: 0,
        buyin_cents: 0,
        bounty_pool_cents: 0,
        tournament_level: 0,
        rake_units: 5_000,
        splash_fee_units: 0,
        splash_dropped_units: 0,
        jackpot_units: 0,
        cashout_fee_units: 0,
        total_pot_reported: Some(100_000),
        is_rit: false,
        is_two_boards: false,
        is_bomb_pot: false,
        buyin_currency: pd_model::Currency::Chips,
        buyin_known: false,
        fixed_short_bb: false,
        seats: vec![
            seat(1, "Alice", 1_000_000, "Ah Kh"),
            seat(2, "Bob", 500_000, ""),
            seat(3, "Cara", 800_000, ""),
        ],
        events: vec![
            RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 5_000),
            RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, 10_000),
            RawEvent {
                actor_seat: 1,
                street: Street::Preflop,
                action: ActionKind::Raise,
                amount: 25_000,
                is_raise_to: true,
                is_allin_marked: false,
                board_idx: 0,
                time_ms: 1200,
                synthesized: false,
            },
            RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
            RawEvent::simple(3, Street::Preflop, ActionKind::Call, 15_000),
            RawEvent::simple(3, Street::Flop, ActionKind::Check, 0),
            RawEvent::simple(1, Street::Flop, ActionKind::Bet, 25_000),
            RawEvent {
                actor_seat: 3,
                street: Street::Flop,
                action: ActionKind::Raise,
                amount: 70_000,
                is_raise_to: true,
                is_allin_marked: false,
                board_idx: 0,
                time_ms: 2100,
                synthesized: false,
            },
            RawEvent::simple(1, Street::Flop, ActionKind::Fold, 0),
            RawEvent::simple(3, Street::Flop, ActionKind::UncalledReturn, 45_000),
            RawEvent::simple(3, Street::Flop, ActionKind::Collect, 100_000),
        ],
        boards: {
            let mut bs = BoardSet::EMPTY;
            bs.set_board(
                0,
                &[
                    Card::parse("7c").unwrap(),
                    Card::parse("6d").unwrap(),
                    Card::parse("2s").unwrap(),
                ],
            );
            bs
        },
        raw_text: format!("888poker Hand #{hand_id}\nSeat 1: Alice\n"),
    };
    canonicalize_and_verify(raw, 0, 0).expect("sample hand must verify")
}

// STC-1: compaction must fail on an unreadable event block and keep the old segment.
#[test]
fn compact_fails_and_keeps_segment_when_events_block_is_corrupt() {
    let tmp = TempDb::new("stc1");
    {
        let mut db = Database::open_or_create(&tmp.0).unwrap();
        let hands = vec![sample_hand("1001", 1_700_000_010), sample_hand("1002", 1_700_000_050)];
        db.ingest_hands("a.txt", hands, vec![]).unwrap();
    }
    let ev = tmp.0.join("segments").join("seg_000001").join("events.zst");
    let len = fs::metadata(&ev).unwrap().len();
    let f = fs::OpenOptions::new().write(true).open(&ev).unwrap();
    f.set_len(len - 3).unwrap();
    drop(f);

    let mut db = Database::open_or_create(&tmp.0).unwrap();
    assert!(db.compact_segments().is_err(), "compact must report the corrupt events file");
    assert!(
        tmp.0.join("segments").join("seg_000001").is_dir(),
        "old segment must stay in place"
    );
    let ids: Vec<u32> = db.segments().iter().map(|s| s.segment_id()).collect();
    assert_eq!(ids, vec![1]);
    drop(db);
    let db = Database::open_or_create(&tmp.0).unwrap();
    let ids: Vec<u32> = db.segments().iter().map(|s| s.segment_id()).collect();
    assert_eq!(ids, vec![1]);
}

// STC-1, index variant: a hand whose events cannot be located in the block index must also abort
// compaction instead of being rewritten with no events.
#[test]
fn compact_fails_when_event_block_index_no_longer_covers_the_hands() {
    let tmp = TempDb::new("stc1_idx");
    {
        let mut db = Database::open_or_create(&tmp.0).unwrap();
        let hands = vec![sample_hand("1101", 1_700_000_010), sample_hand("1102", 1_700_000_050)];
        db.ingest_hands("a.txt", hands, vec![]).unwrap();
    }
    let idx = tmp.0.join("segments").join("seg_000001").join("event_blocks.idx");
    let len = fs::metadata(&idx).unwrap().len() as usize;
    assert!(len > 0);
    fs::write(&idx, vec![0u8; len]).unwrap();

    // Opening may already reject the file; if it does not, compaction must.
    if let Ok(mut db) = Database::open_or_create(&tmp.0) {
        assert!(
            db.compact_segments().is_err(),
            "compact must not rewrite hands whose events cannot be read"
        );
    }
    assert!(tmp.0.join("segments").join("seg_000001").is_dir(), "old segment must stay in place");
}

// STC-2: an orphan segment dir (crash before manifest save) must not leak stale sidecars.
#[test]
fn import_after_orphan_segment_dir_does_not_reuse_stale_raw_sidecars() {
    let tmp = TempDb::new("stc2");
    {
        let mut db = Database::open_or_create(&tmp.0).unwrap();
        let hands = vec![sample_hand("2001", 1_700_000_010), sample_hand("2002", 1_700_000_050)];
        db.ingest_hands("a.txt", hands, vec![]).unwrap();
    }
    let segs = tmp.0.join("segments");
    let orphan = segs.join("seg_000002");
    fs::create_dir_all(&orphan).unwrap();
    for e in fs::read_dir(segs.join("seg_000001")).unwrap() {
        let e = e.unwrap();
        fs::copy(e.path(), orphan.join(e.file_name())).unwrap();
    }
    assert!(orphan.join("raw_index.bin").is_file());

    {
        let mut db = Database::open_or_create(&tmp.0).unwrap();
        let mut opts = IngestOptions::default();
        opts.store_raw_text = false;
        let hands = vec![sample_hand("2003", 1_700_000_100)];
        db.ingest_hands_with_options("b.txt", hands, vec![], opts).unwrap();
    }
    assert!(!orphan.join("raw_index.bin").exists(), "stale raw_index.bin must be gone");
    assert!(!orphan.join("raw_blocks.zst").exists(), "stale raw_blocks.zst must be gone");

    let mut db = Database::open_or_create(&tmp.0).unwrap();
    let h = db.get_hand_by_uid(3).unwrap().unwrap();
    assert_eq!(h.raw_text, "");
    db.compact_segments().expect("compact must work after the orphan dir was reused");
}
