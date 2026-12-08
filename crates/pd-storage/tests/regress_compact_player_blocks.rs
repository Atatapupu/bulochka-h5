use pd_model::{
    canonicalize_and_verify, ActionKind, BoardSet, Card, CanonicalHand, Currency, GameFormat,
    GameType, HoleCards, RawEvent, RawParsedHand, RawSeat, Room, Street,
};
use pd_storage::Database;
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

// STC-102: a zero-filled player_blocks.idx must abort compaction and keep the old segment,
// like an unreadable event block does, instead of rewriting hands without player rows.
#[test]
fn compact_fails_and_keeps_segment_when_player_block_index_is_zero_filled() {
    let tmp = TempDb::new("stc102");
    {
        let mut db = Database::open_or_create(&tmp.0).unwrap();
        let hands = vec![sample_hand("3001", 1_700_000_010), sample_hand("3002", 1_700_000_050)];
        db.ingest_hands("a.txt", hands, vec![]).unwrap();
    }
    let idx = tmp.0.join("segments").join("seg_000001").join("player_blocks.idx");
    let len = fs::metadata(&idx).unwrap().len() as usize;
    assert!(len > 0);
    fs::write(&idx, vec![0u8; len]).unwrap();

    // Opening may already reject the file; if it does not, compaction must.
    if let Ok(mut db) = Database::open_or_create(&tmp.0) {
        assert!(
            db.compact_segments().is_err(),
            "compact must not rewrite hands whose player rows cannot be read"
        );
    }
    assert!(tmp.0.join("segments").join("seg_000001").is_dir(), "old segment must stay in place");
    let db = Database::open_or_create(&tmp.0).unwrap();
    let ids: Vec<u32> = db.segments().iter().map(|s| s.segment_id()).collect();
    assert_eq!(ids, vec![1]);
}

// STC-102 control: a healthy segment still compacts and keeps its player rows.
#[test]
fn compact_keeps_player_rows_of_healthy_segment() {
    let tmp = TempDb::new("stc102_ok");
    let mut db = Database::open_or_create(&tmp.0).unwrap();
    let hands = vec![sample_hand("3101", 1_700_000_010), sample_hand("3102", 1_700_000_050)];
    db.ingest_hands("a.txt", hands, vec![]).unwrap();
    let before: u64 = db.segments().iter().map(|s| s.header().n_player_hands as u64).sum();
    assert!(before > 0);
    db.compact_segments().unwrap();
    let after: u64 = db.segments().iter().map(|s| s.header().n_player_hands as u64).sum();
    assert_eq!(after, before);
}
