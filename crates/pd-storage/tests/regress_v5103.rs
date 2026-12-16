//! Wave v5.0.103 regression tests for `pd-storage` (`B1`–`B5`, `B10`, `S03`, `S10`).

use pd_equity::classify::enrich_hand;
use pd_model::{
    canonicalize_and_verify, hand_flags, ActionKind, BoardSet, CanonicalHand, Card, Currency,
    GameFormat, GameType, HoleCards, RawEvent, RawParsedHand, RawSeat, Room, Street, UNIT_SCALE,
};
use pd_storage::bulochka_cabinet::{
    compute_global_eval_key_for_room, BulochkaCabinetStore, BulochkaGlobalEvalRecord,
};
use pd_storage::{
    seat_exposed_bit, CompactSegmentStep, CompactionBatch, CompactionProgress, Database,
    IngestOptions, MetaStore, PlayerSummaryDelta, PlayerSummaryRecord, StorageError,
};
use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDir(PathBuf);
impl TempDir {
    fn new(tag: &str) -> Self {
        let n = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "pd_storage_v5103_{tag}_{}_{n}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn first_seg_dir(db_dir: &std::path::Path) -> PathBuf {
    let mut dirs: Vec<PathBuf> = fs::read_dir(db_dir.join("segments"))
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.join("hands.bin").is_file())
        .collect();
    dirs.sort();
    dirs.into_iter().next().expect("at least one segment dir")
}

fn make_turn_allin_hand(
    room_hand_id: &str,
    p1_name: &str,
    p1_cards: &str,
    p2_name: &str,
    p2_cards: &str,
    raw_text: String,
) -> CanonicalHand {
    let bb = UNIT_SCALE;
    let mut boards = BoardSet::EMPTY;
    let board_cards: Vec<Card> = ["As", "7d", "2c", "Ks", "9h"]
        .into_iter()
        .map(|s| Card::parse(s).unwrap())
        .collect();
    boards.set_board(0, &board_cards);

    let raw = RawParsedHand {
        room: Room::PokerStars,
        room_hand_id: room_hand_id.to_string(),
        tournament_id: None,
        table_name: "OverlayT1".to_string(),
        game_type: GameType::Nlh,
        format: GameFormat::Cash,
        currency: Currency::Usd,
        table_max: 6,
        button_seat: 1,
        timestamp_utc: 1_765_000_100,
        sb_units: bb / 2,
        bb_units: bb,
        ante_units: 0,
        straddle_units: 0,
        buyin_cents: 0,
        bounty_pool_cents: 0,
        buyin_currency: Currency::Usd,
        buyin_known: false,
        tournament_level: 0,
        rake_units: 0,
        splash_fee_units: 0,
        splash_dropped_units: 0,
        jackpot_units: 0,
        cashout_fee_units: 0,
        total_pot_reported: Some(40 * bb),
        is_rit: false,
        is_two_boards: false,
        is_bomb_pot: false,
        fixed_short_bb: false,
        seats: vec![
            RawSeat {
                seat_no: 1,
                player_name: p1_name.to_string(),
                starting_stack: 20 * bb,
                bounty: 0,
                hole_cards: HoleCards::parse_tokens(p1_cards),
                is_hero: true,
                is_sitting_out: false,
                showed_hand: !p1_cards.is_empty(),
                mucked_hand: false,
            },
            RawSeat {
                seat_no: 2,
                player_name: p2_name.to_string(),
                starting_stack: 20 * bb,
                bounty: 0,
                hole_cards: HoleCards::parse_tokens(p2_cards),
                is_hero: false,
                is_sitting_out: false,
                showed_hand: !p2_cards.is_empty(),
                mucked_hand: false,
            },
        ],
        events: vec![
            RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, bb / 2),
            RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, bb),
            RawEvent::simple(1, Street::Preflop, ActionKind::Call, bb / 2),
            RawEvent::simple(2, Street::Preflop, ActionKind::Check, 0),
            RawEvent::simple(2, Street::Flop, ActionKind::Check, 0),
            RawEvent::simple(1, Street::Flop, ActionKind::Check, 0),
            RawEvent::simple(2, Street::Turn, ActionKind::Bet, 19 * bb),
            RawEvent::simple(1, Street::Turn, ActionKind::Call, 19 * bb),
            RawEvent::simple(1, Street::Showdown, ActionKind::Collect, 40 * bb),
        ],
        boards,
        raw_text,
    };
    let mut ch = canonicalize_and_verify(raw, 1, 1).unwrap();
    enrich_hand(&mut ch);
    let _ = pd_equity::compute_allin_ev_in_place(&mut ch);
    ch
}

fn make_simple_utf8_cash_hand(
    room_hand_id: &str,
    p1_name: &str,
    p2_name: &str,
    raw_text: String,
) -> CanonicalHand {
    let bb = UNIT_SCALE;
    let raw = RawParsedHand {
        room: Room::PokerStars,
        room_hand_id: room_hand_id.to_string(),
        tournament_id: None,
        table_name: "Utf8Table".to_string(),
        game_type: GameType::Nlh,
        format: GameFormat::Cash,
        currency: Currency::Eur,
        table_max: 6,
        button_seat: 1,
        timestamp_utc: 1_765_000_200,
        sb_units: bb / 2,
        bb_units: bb,
        ante_units: 0,
        straddle_units: 0,
        buyin_cents: 0,
        bounty_pool_cents: 0,
        buyin_currency: Currency::Eur,
        buyin_known: false,
        tournament_level: 0,
        rake_units: 0,
        splash_fee_units: 0,
        splash_dropped_units: 0,
        jackpot_units: 0,
        cashout_fee_units: 0,
        total_pot_reported: Some(bb + bb / 2),
        is_rit: false,
        is_two_boards: false,
        is_bomb_pot: false,
        fixed_short_bb: false,
        seats: vec![
            RawSeat {
                seat_no: 1,
                player_name: p1_name.to_string(),
                starting_stack: 50 * bb,
                bounty: 0,
                hole_cards: HoleCards::parse_tokens("As Ah"),
                is_hero: true,
                is_sitting_out: true,
                showed_hand: false,
                mucked_hand: false,
            },
            RawSeat {
                seat_no: 2,
                player_name: p2_name.to_string(),
                starting_stack: 50 * bb,
                bounty: 0,
                hole_cards: HoleCards::EMPTY,
                is_hero: false,
                is_sitting_out: false,
                showed_hand: false,
                mucked_hand: false,
            },
        ],
        events: vec![
            RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, bb / 2),
            RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, bb),
            RawEvent::simple(1, Street::Preflop, ActionKind::Fold, 0),
            RawEvent::simple(2, Street::Preflop, ActionKind::UncalledReturn, bb / 2),
            RawEvent::simple(2, Street::Preflop, ActionKind::Collect, bb),
        ],
        boards: BoardSet::EMPTY,
        raw_text,
    };
    let mut ch = canonicalize_and_verify(raw, 1, 1).unwrap();
    enrich_hand(&mut ch);
    let _ = pd_equity::compute_allin_ev_in_place(&mut ch);
    ch
}

#[test]
fn b1_bound_header_corruption_and_missing_raw_index_detected() {
    // 1. Bound `hands.bin` tampering must fail verification AND block compaction.
    let tmp1 = TempDir::new("b1_hands");
    let db_path1 = tmp1.0.join("b1_hands.pddb");
    {
        let mut db = Database::open_or_create(&db_path1).unwrap();
        let h = make_simple_utf8_cash_hand(
            "910001",
            "Alpha",
            "Bravo",
            "PokerStars Hand #910001\nSeat 1: Alpha (€50 in chips)\nSeat 2: Bravo (€50 in chips)\n"
                .into(),
        );
        db.ingest_hands("seed.txt", vec![h], vec![]).unwrap();
        assert!(db.verify_restore_integrity().unwrap().ok);
    }
    let seg1 = first_seg_dir(&db_path1);
    let hands_bin = seg1.join("hands.bin");
    let mut bytes = fs::read(&hands_bin).unwrap();
    // Flip a byte inside HandRec payload (past 64-byte header, well inside record).
    let flip_idx = bytes.len() - 8;
    bytes[flip_idx] ^= 0x55;
    fs::write(&hands_bin, &bytes).unwrap();

    let mut db1 = Database::open_or_create(&db_path1).unwrap();
    let ver1 = db1.verify_restore_integrity().unwrap();
    assert!(!ver1.ok, "corrupted hands.bin must fail verify_restore_integrity: {ver1:?}");
    assert!(
        db1.compact_segments().is_err(),
        "compact_segments must refuse bound corruption rather than sealing it"
    );

    // 2. Missing `raw_index.bin` when bound segment requires raw must fail verify and compaction.
    let tmp2 = TempDir::new("b1_raw");
    let db_path2 = tmp2.0.join("b1_raw.pddb");
    {
        let mut db = Database::open_or_create(&db_path2).unwrap();
        let h = make_simple_utf8_cash_hand(
            "910002",
            "Alpha",
            "Bravo",
            "PokerStars Hand #910002\nSeat 1: Alpha (€50 in chips)\nSeat 2: Bravo (€50 in chips)\n"
                .into(),
        );
        db.ingest_hands("seed.txt", vec![h], vec![]).unwrap();
    }
    let seg2 = first_seg_dir(&db_path2);
    fs::remove_file(seg2.join("raw_index.bin")).unwrap();

    let mut db2 = Database::open_or_create(&db_path2).unwrap();
    let ver2 = db2.verify_restore_integrity().unwrap();
    assert!(!ver2.ok, "missing raw_index.bin on raw-bound DB must fail verify: {ver2:?}");
    assert!(
        db2.compact_segments().is_err(),
        "compact_segments must refuse missing raw_index.bin on raw-bound DB"
    );
}

#[test]
fn b2_b3_b4_b10_dedup_truncation_overlay_ev_tail_isolation_and_utf8() {
    // B3: hidden -> full overlay must yield exact same All-in EV & hand class as full -> hidden,
    // and rollback of Upload 2 must cleanly revert opponent cards and EV.
    let tmp_hf = TempDir::new("b3_hf");
    let mut db_hf = Database::open_or_create(&tmp_hf.0.join("hf.pddb")).unwrap();
    let r1 = db_hf
        .ingest_hands(
            "hidden.txt",
            vec![make_turn_allin_hand(
                "555001",
                "Hero",
                "Ah Ad",
                "Villain",
                "",
                "PokerStars Hand #555001 hidden\n".into(),
            )],
            vec![],
        )
        .unwrap();
    assert_eq!(r1.hands_inserted, 1);

    let uid = 1u64;
    let stored_hidden = db_hf.get_hand_by_uid(uid).unwrap().unwrap();
    assert_eq!(
        stored_hidden.hand.flags & hand_flags::HAS_ALLIN_EQUITY,
        0,
        "before reveal opponent all-in EV should not mark HAS_ALLIN_EQUITY"
    );

    let r2 = db_hf
        .ingest_hands(
            "full.txt",
            vec![make_turn_allin_hand(
                "555001",
                "Hero",
                "Ah Ad",
                "Villain",
                "Kh Kd",
                "PokerStars Hand #555001 full\n".into(),
            )],
            vec![],
        )
        .unwrap();
    assert_eq!(r2.hands_deduped, 1);
    assert_eq!(r2.cards_merged, 1);

    let stored_revealed = db_hf.get_hand_by_uid(uid).unwrap().unwrap();
    let hero_rev = stored_revealed.players.iter().find(|p| p.seat_no == 1).unwrap();
    let hero_pid_hf = hero_rev.player_id;
    let sum_after_rev = db_hf.get_player_summary(hero_pid_hf).unwrap().unwrap();
    assert!(
        (sum_after_rev.ev_bb_sum - 19.0909).abs() < 0.001,
        "P1#1 player_summary ev_bb_sum after reveal must be ~19.0909, got {}",
        sum_after_rev.ev_bb_sum
    );
    assert_ne!(
        stored_revealed.hand.flags & hand_flags::HAS_ALLIN_EQUITY,
        0,
        "revealed turn all-in must compute EV overlay (HAS_ALLIN_EQUITY)"
    );

    // Control: full first
    let tmp_fh = TempDir::new("b3_fh");
    let mut db_fh = Database::open_or_create(&tmp_fh.0.join("fh.pddb")).unwrap();
    db_fh
        .ingest_hands(
            "full_first.txt",
            vec![make_turn_allin_hand(
                "555001",
                "Hero",
                "Ah Ad",
                "Villain",
                "Kh Kd",
                "PokerStars Hand #555001 full\n".into(),
            )],
            vec![],
        )
        .unwrap();
    let stored_fh = db_fh.get_hand_by_uid(1).unwrap().unwrap();
    let hero_fh = stored_fh.players.iter().find(|p| p.seat_no == 1).unwrap();
    assert_eq!(hero_fh.ev_net_units, 190_909, "AA vs KK turn all-in (43/44 * 400_000 - 200_000) EV must equal 190_909");
    assert_eq!(
        hero_rev.ev_net_units, hero_fh.ev_net_units,
        "hidden->full EV {} must match full->hidden {}",
        hero_rev.ev_net_units, hero_fh.ev_net_units
    );

    // Roll back Upload 2 (reveal) -> hole cards, EV, and player_summary EV revert cleanly.
    assert!(db_hf.rollback_upload(r2.upload_id).unwrap());
    let sum_after_rb = db_hf.get_player_summary(hero_pid_hf).unwrap().unwrap();
    assert!(
        (sum_after_rb.ev_bb_sum - 20.0).abs() < 0.001,
        "P1#1 player_summary ev_bb_sum after rollback must revert to 20.0, got {}",
        sum_after_rb.ev_bb_sum
    );
    let stored_reverted = db_hf.get_hand_by_uid(uid).unwrap().unwrap();
    let vil_rev = stored_reverted.players.iter().find(|p| p.seat_no == 2).unwrap();
    assert_eq!(vil_rev.hole_len, 0, "rolling back reveal must clear overlaid hole cards");
    assert_eq!(
        stored_reverted.players.iter().find(|p| p.seat_no == 1).unwrap().ev_net_units,
        stored_hidden.players.iter().find(|p| p.seat_no == 1).unwrap().ev_net_units,
        "rolling back reveal must revert EV overlay"
    );
    drop(db_fh);

    // B4: uncommitted tail bytes appended to `card_overlay.log` must NOT leak cards after reopen.
    let db_hf_path = tmp_hf.0.join("hf.pddb");
    drop(db_hf);
    let ov_path = db_hf_path.join("card_overlay.log");
    let orig_ov_bytes = fs::read(&ov_path).unwrap();
    let mut f = OpenOptions::new().append(true).open(&ov_path).unwrap();
    f.write_all(&[0xABu8; 24]).unwrap();
    drop(f);
    let db_after_tail = Database::open_or_create(&db_hf_path).unwrap();
    assert!(
        fs::metadata(&ov_path).unwrap().len() <= orig_ov_bytes.len() as u64,
        "uncommitted crash tail in card_overlay.log should be truncated/ignored on open"
    );
    let check_reopen = db_after_tail.get_hand_by_uid(uid).unwrap().unwrap();
    assert_eq!(check_reopen.players.iter().find(|p| p.seat_no == 2).unwrap().hole_len, 0);
    drop(db_after_tail);

    // B2: Truncated `dedup.idx` (16-byte header only) while live hands exist must fail closed.
    let dedup_path = db_hf_path.join("dedup.idx");
    fs::write(&dedup_path, vec![0u8; 16]).unwrap();
    let open_truncated = Database::open_or_create(&db_hf_path);
    assert!(
        open_truncated.is_err(),
        "opening DB with truncated dedup.idx (< manifest dedup_committed_count) must fail closed"
    );

    // B10: Multi-byte UTF-8 player names (Cyrillic / CJK) in Seat + Blind lines must NEVER panic verify_restore_integrity.
    let tmp_utf8 = TempDir::new("b10_utf8");
    let mut db_u = Database::open_or_create(&tmp_utf8.0.join("u8.pddb")).unwrap();
    let raw_u8 = concat!(
        "PokerStars Hand #888001: Hold'em No Limit (€0.50/€1.00 EUR) - 2026/12/01 12:00:00 UTC\n",
        "Table 'U8' 6-max Seat #1 is the button\n",
        "Seat 1: Игрок (€50 in chips) is sitting out\n",
        "Seat 2: 玩家一 (€50 in chips)\n",
        "Игрок: posts small blind €0.50\n",
        "玩家一: posts big blind €1.00\n",
        "*** HOLE CARDS ***\n",
        "Игрок: folds\n",
        "Uncalled bet (€0.50) returned to 玩家一\n",
        "玩家一 collected €1.00 from pot\n",
        "*** SUMMARY ***\n",
        "Total pot €1.00 | Rake €0\n",
    );
    let h_u8 = make_simple_utf8_cash_hand("888001", "Игрок", "玩家一", raw_u8.to_string());
    db_u.ingest_hands("utf8.txt", vec![h_u8], vec![]).unwrap();
    let rep_u8 = db_u.verify_restore_integrity().unwrap();
    assert!(rep_u8.ok, "B10 Cyrillic/CJK verify_restore_integrity must succeed: {rep_u8:?}");
}

#[test]
fn s03_s10_cabinet_room_aware_key_and_scoped_single_evals() {
    let tmp = TempDir::new("cab_s03_s10");
    let store = BulochkaCabinetStore::open_or_create(&tmp.0.join("cabinet.sqlite")).unwrap();

    // S03: Same dedup/hand_id/hero across two rooms MUST produce distinct global eval keys and zero cross-room collision.
    let k_ps = compute_global_eval_key_for_room(0, "pokerstars", "42", "Hero", "evaluate", 1, 100);
    let k_gg = compute_global_eval_key_for_room(0, "ggpoker", "42", "Hero", "evaluate", 1, 100);
    assert_ne!(k_ps, k_gg, "room-aware global eval keys must differ across rooms");

    let mk_rec = |eval_key: &str, room: &str, hand_id: &str, hero: &str, dedup: u64, ts: i64| {
        BulochkaGlobalEvalRecord {
            eval_key: eval_key.to_string(),
            dedup_key: dedup,
            room_hand_id: hand_id.to_string(),
            room: room.to_string(),
            hero_nick: hero.to_string(),
            position: "BTN".to_string(),
            hole_cards: "AsKd".to_string(),
            board_cards: "2c7d9h".to_string(),
            timestamp_utc: ts,
            net_bb: 2.5,
            source: "evaluate".to_string(),
            worst_zone: "ok".to_string(),
            primary_topic: "preflop".to_string(),
            primary_street: "preflop".to_string(),
            hero_dec_index: 1,
            min_hero_prob: 0.75,
            reviewed: false,
            starred: false,
            payload_json: "{}".to_string(),
            raw_text: format!("Hand #{hand_id} room={room}"),
            source_db_path: String::new(),
            source_hand_uid: 0,
            source_hero_pid: 0,
            updated_at: ts,
        }
    };

    store
        .upsert_global_hand_eval(&mk_rec(&k_ps, "pokerstars", "42", "Hero", 111, 1_765_000_001))
        .unwrap();
    store
        .upsert_global_hand_eval(&mk_rec(&k_gg, "ggpoker", "42", "Hero", 222, 1_765_000_004))
        .unwrap();
    store
        .upsert_global_hand_eval(&mk_rec("gg_other_1", "ggpoker", "99", "Hero", 222, 1_765_000_002))
        .unwrap();
    store
        .upsert_global_hand_eval(&mk_rec("ps_extra_2", "pokerstars", "43", "Hero", 333, 1_765_000_003))
        .unwrap();

    // P1#9: Ambiguous lookup with empty room and dedup_key=0 when both PS and GG share hand_id=42 & hero=Hero must return None!
    assert!(
        store
            .find_global_eval_by_room_hand_and_hero_scoped("", "42", "Hero", 0)
            .unwrap()
            .is_none(),
        "P1#9 roomless dedup=0 lookup must refuse to bind across PS and GG records sharing hand_id=42 & Hero"
    );

    assert!(
        store
            .find_global_eval_by_room_hand_and_hero_scoped("ggpoker", "42", "Hero", 999)
            .unwrap()
            .is_none(),
        "GGPoker lookup for hand #42 with non-matching dedup=999 must NOT collide"
    );
    assert_eq!(
        store
            .find_global_eval_by_room_hand_and_hero_scoped("pokerstars", "42", "Hero", 111)
            .unwrap()
            .map(|r| r.eval_key),
        Some(k_ps)
    );
    assert_eq!(
        store
            .find_global_eval_by_room_hand_and_hero_scoped("ggpoker", "42", "Hero", 222)
            .unwrap()
            .map(|r| r.eval_key),
        Some(k_gg)
    );

    // S10: Scoped single-eval listing matches `(room, nick)` pairs strictly and reports exact total_matched > limit.
    let ps_scope = vec![(Some("pokerstars".to_string()), "Hero".to_string())];
    let (ps_rows, ps_total) = store
        .list_global_single_eval_hands_scoped(Some(&ps_scope), 1)
        .unwrap();
    assert_eq!(ps_total, 2, "must count all 2 PokerStars single evals despite limit=1");
    assert_eq!(ps_rows.len(), 1);
    assert_eq!(ps_rows[0].room, "pokerstars");

    let (empty_rows, empty_total) = store
        .list_global_single_eval_hands_scoped(Some(&[]), 10)
        .unwrap();
    assert_eq!(empty_total, 0);
    assert!(empty_rows.is_empty(), "empty explicit scope must never fall back to all hands");
}

#[test]
fn astra_r1_p1_3_rollback_ev_p1_4_inactive_extract_and_p1_5_dedup_corrupt() {
    // P1#3: U1 (both hidden) -> U2 (reveals Hero AA) -> U3 (reveals Villain KK, computing EV overlay)
    // Rolling back intermediate U2 must clear Hero AA AND revert U3's stale EV overlay + HAS_ALLIN_EQUITY + summary EV.
    let tmp3 = TempDir::new("p1_3_rb_mid");
    let db_path3 = tmp3.0.join("p1_3.pddb");
    {
        let mut db = Database::open_or_create(&db_path3).unwrap();
        let u1 = db
            .ingest_hands(
                "u1.txt",
                vec![make_turn_allin_hand("777001", "Hero", "", "Villain", "", "PokerStars #777001 u1\n".into())],
                vec![],
            )
            .unwrap();
        assert_eq!(u1.hands_inserted, 1);

        let u2 = db
            .ingest_hands(
                "u2.txt",
                vec![make_turn_allin_hand("777001", "Hero", "Ah Ad", "Villain", "", "PokerStars #777001 u2\n".into())],
                vec![],
            )
            .unwrap();
        assert_eq!(u2.cards_merged, 1);

        let u3 = db
            .ingest_hands(
                "u3.txt",
                vec![make_turn_allin_hand("777001", "Hero", "", "Villain", "Kh Kd", "PokerStars #777001 u3\n".into())],
                vec![],
            )
            .unwrap();
        assert_eq!(u3.cards_merged, 1);

        let rev = db.get_hand_by_uid(1).unwrap().unwrap();
        assert_ne!(rev.hand.flags & hand_flags::HAS_ALLIN_EQUITY, 0);
        let hero_rev = rev.players.iter().find(|p| p.seat_no == 1).unwrap();
        let hero_pid = hero_rev.player_id;
        assert_eq!(hero_rev.ev_net_units, 190_909);

        assert!(db.rollback_upload(u2.upload_id).unwrap());

        let after_rb = db.get_hand_by_uid(1).unwrap().unwrap();
        let hero_after = after_rb.players.iter().find(|p| p.seat_no == 1).unwrap();
        let vil_after = after_rb.players.iter().find(|p| p.seat_no == 2).unwrap();
        assert_eq!(hero_after.hole_len, 0, "P1#3 U2 rollback must clear Hero hole cards");
        assert_eq!(vil_after.hole_len, 2, "P1#3 surviving U3 Villain cards stay intact");
        assert_eq!(after_rb.hand.flags & hand_flags::HAS_ALLIN_EQUITY, 0, "P1#3 must clear HAS_ALLIN_EQUITY when opponent-only cards remain");
        assert_eq!(hero_after.ev_net_units, 200_000, "P1#3 EV must revert to 20bb (200_000)");
        let sum_rb = db.get_player_summary(hero_pid).unwrap().unwrap();
        assert!((sum_rb.ev_bb_sum - 20.0).abs() < 0.001, "P1#3 summary EV must revert to 20.0, got {}", sum_rb.ev_bb_sum);
    }
    // Verify P1#3 rollback persists cleanly across reopen AND P1#4 committed overlays work in inactive extract
    {
        let db = Database::open_or_create(&db_path3).unwrap();
        let reopened = db.get_hand_by_uid(1).unwrap().unwrap();
        assert_eq!(reopened.hand.flags & hand_flags::HAS_ALLIN_EQUITY, 0);
        assert_eq!(reopened.players.iter().find(|p| p.seat_no == 1).unwrap().ev_net_units, 200_000);
    }

    // P1#4: Closed DB extraction ignores complete uncommitted CardOverlayRec past manifest.overlay_committed_count
    // AND applies committed EvOverlayRec.
    let tmp4a = TempDir::new("p1_4_tail");
    let db4a = tmp4a.0.join("p1_4a.pddb");
    {
        let mut db = Database::open_or_create(&db4a).unwrap();
        db.ingest_hands(
            "hidden.txt",
            vec![make_turn_allin_hand("777002", "Hero", "Ah Ad", "Villain", "", "h\n".into())],
            vec![],
        )
        .unwrap();
    }
    let ov_log = db4a.join("card_overlay.log");
    let mut rec_bytes = Vec::with_capacity(24);
    rec_bytes.extend_from_slice(&1u64.to_le_bytes()); // hand_uid = 1
    rec_bytes.extend_from_slice(&99u32.to_le_bytes()); // bogus uncommitted upload_id = 99 (not in tombstoned table)
    rec_bytes.push(2u8); // seat_no = 2
    rec_bytes.push(2u8); // hole_len = 2
    rec_bytes.extend_from_slice(&[11, 12, 0xFF, 0xFF, 0xFF, 0xFF]); // Kh Kd-like valid card bytes
    rec_bytes.extend_from_slice(&[0u8; 4]);
    assert_eq!(rec_bytes.len(), 24);
    {
        let mut f = OpenOptions::new().append(true).open(&ov_log).unwrap();
        f.write_all(&rec_bytes).unwrap();
    }
    let ext_a = Database::extract_hands_from_inactive_db(&db4a, &[1]).unwrap();
    let vil_ext_a = ext_a[&1].players.iter().find(|p| p.seat_no == 2).unwrap();
    assert_eq!(
        vil_ext_a.hole_len, 0,
        "P1#4 extract_hands_from_inactive_db must ignore complete CardOverlayRec past overlay_committed_count"
    );

    let tmp4b = TempDir::new("p1_4_ev");
    let db4b = tmp4b.0.join("p1_4b.pddb");
    {
        let mut db = Database::open_or_create(&db4b).unwrap();
        db.ingest_hands(
            "u1.txt",
            vec![make_turn_allin_hand("777003", "Hero", "Ah Ad", "Villain", "", "u1\n".into())],
            vec![],
        )
        .unwrap();
        db.ingest_hands(
            "u2.txt",
            vec![make_turn_allin_hand("777003", "Hero", "Ah Ad", "Villain", "Kh Kd", "u2\n".into())],
            vec![],
        )
        .unwrap();
    }
    let ext_b = Database::extract_hands_from_inactive_db(&db4b, &[1]).unwrap();
    let h_ext_b = &ext_b[&1];
    assert_ne!(h_ext_b.hand.flags & hand_flags::HAS_ALLIN_EQUITY, 0, "P1#4 must apply committed EvOverlayRec flags");
    assert_eq!(
        h_ext_b.players.iter().find(|p| p.seat_no == 1).unwrap().ev_net_units,
        190_909,
        "P1#4 extract_hands_from_inactive_db must return committed EvOverlayRec ev_net_units"
    );

    // P1#5: Corrupt dedup.idx entry where key B points to A's (segment_id, local_idx) preserving file size:
    // can_fast_skip_duplicate(key_b, 0) must return false AND ingest_hands must return Err (no silent drop!).
    let tmp5 = TempDir::new("p1_5_dedup");
    let db5 = tmp5.0.join("p1_5.pddb");
    let h_a = make_turn_allin_hand("777004", "Hero", "Ah Ad", "Villain", "", "a\n".into());
    let h_b = make_turn_allin_hand("777005", "Hero", "Qh Qd", "Villain", "", "b\n".into());
    let key_b = h_b.hand_rec.dedup_key;
    {
        let mut db = Database::open_or_create(&db5).unwrap();
        db.ingest_hands("seed_ab.txt", vec![h_a, h_b.clone()], vec![]).unwrap();
    }
    // Overwrite record #1 (key_b) in `dedup.idx` so its (hand_uid, segment_id, local_idx) points to record #0 (hand A)!
    // File size & record count stay identical!
    let dedup_path = db5.join("dedup.idx");
    let mut raw_idx = fs::read(&dedup_path).unwrap();
    let rec0 = raw_idx[16..40].to_vec(); // hand A: [0..8]=key_a, [8..16]=uid_1, [16..24]=seg_id+local_idx(0)
    raw_idx[40 + 8..40 + 24].copy_from_slice(&rec0[8..24]); // keep key_b at 40..48, overwrite location -> hand A!
    fs::write(&dedup_path, &raw_idx).unwrap();

    let mut db5_re = Database::open_or_create(&db5).unwrap();
    let prefilter = db5_re.prepare_dedup_prefilter().unwrap();
    assert!(
        !prefilter.can_fast_skip_duplicate(key_b, 0),
        "P1#5 corrupted dedup.idx pointing key_b to hand A must NEVER fast-skip"
    );
    drop(prefilter);
    let h_b_reimport = make_turn_allin_hand("777005", "Hero", "", "Villain", "", "b_reimport\n".into());
    assert!(
        db5_re.ingest_hands("reimport_b.txt", vec![h_b_reimport], vec![]).is_err(),
        "P1#5 ingest_hands on corrupted dedup.idx key mismatch must fail loudly rather than silently dropping"
    );
}

#[test]
fn astra_r2_storage_ev_overlay_streaming_rollback_recovery_and_backfill() {
    // R1 P1 #1: Pending EV deltas during an active streaming upload (where d.hands == 0 && d.net_bb_sum == 0.0)
    // must be visible immediately in get_player_summary, get_player_summaries_batch, and list_all_player_summaries_raw.
    let tmp1 = TempDir::new("r2_p1_1_stream");
    let db1 = tmp1.0.join("r2_p1_1.pddb");
    {
        let mut db = Database::open_or_create(&db1).unwrap();
        db.ingest_hands(
            "u1_hidden.txt",
            vec![make_turn_allin_hand("880001", "Hero", "Ah Ad", "Villain", "", "h\n".into())],
            vec![],
        )
        .unwrap();
        let hero_pid = db.resolve_player_id(Room::PokerStars, "Hero").unwrap().unwrap();
        let before = db.get_player_summary(hero_pid).unwrap().unwrap();
        assert!((before.ev_bb_sum - 20.0).abs() < 0.002, "before={}", before.ev_bb_sum);

        let up_id = db
            .begin_streaming_upload("u2_stream.txt", pd_storage::IngestOptions::default())
            .unwrap();
        db.append_upload_chunk(
            up_id,
            vec![make_turn_allin_hand("880001", "Hero", "Ah Ad", "Villain", "Kh Kd", "r\n".into())],
            vec![],
        )
        .unwrap();

        let single = db.get_player_summary(hero_pid).unwrap().unwrap();
        let batch = db.get_player_summaries_batch(&[hero_pid]).unwrap();
        let all = db.list_all_player_summaries_raw().unwrap();
        let listed = all.iter().find(|r| r.player_id == hero_pid).unwrap();
        for (label, val) in [
            ("get_player_summary", single.ev_bb_sum),
            ("get_player_summaries_batch", batch[&hero_pid].ev_bb_sum),
            ("list_all_player_summaries_raw", listed.ev_bb_sum),
        ] {
            assert!(
                (val - 19.0909).abs() < 0.002,
                "R1 P1 #1 {label} must include mid-upload EV delta before finish_streaming_upload: got {val}"
            );
        }
        db.finish_streaming_upload(up_id).unwrap();
    }

    // R1 P1 #3 + NEW-P1-01: Interleaved U1 (both hidden) -> U2 (Hero shown) -> U3 (Villain shown, stamps EV tagged U3).
    // Rolling back U2 emits compensating EV tagged with surviving upload_id=U3 and higher `ev_seq`.
    // Simulate crash AFTER SQLite rollback WAL commit BEFORE manifest.json update -> RO open, inactive extract,
    // RW open, verify_restore_integrity, and compact_segments must ALL recover cleanly and preserve rolled-back state.
    let tmp3 = TempDir::new("r2_p1_3_crash");
    let db3 = tmp3.0.join("r2_p1_3.pddb");
    let pre_rb_manifest = {
        let mut db = Database::open_or_create(&db3).unwrap();
        db.ingest_hands(
            "u1.txt",
            vec![make_turn_allin_hand("880002", "Hero", "", "Villain", "", "u1\n".into())],
            vec![],
        )
        .unwrap();
        let u2 = db
            .ingest_hands(
                "u2.txt",
                vec![make_turn_allin_hand("880002", "Hero", "Ah Ad", "Villain", "", "u2\n".into())],
                vec![],
            )
            .unwrap();
        db.ingest_hands(
            "u3.txt",
            vec![make_turn_allin_hand("880002", "Hero", "", "Villain", "Kh Kd", "u3\n".into())],
            vec![],
        )
        .unwrap();
        let h_both = db.get_hand_by_uid(1).unwrap().unwrap();
        assert_ne!(h_both.hand.flags & hand_flags::HAS_ALLIN_EQUITY, 0);
        assert_eq!(h_both.players.iter().find(|p| p.seat_no == 1).unwrap().ev_net_units, 190_909);

        let snap = fs::read(db3.join("manifest.json")).unwrap();
        assert!(db.rollback_upload(u2.upload_id).unwrap());

        let after_rb = db.get_hand_by_uid(1).unwrap().unwrap();
        assert_eq!(
            after_rb.hand.flags & hand_flags::HAS_ALLIN_EQUITY,
            0,
            "NEW-P1-01 compensating EvOverlayRec (higher ev_seq, same U3) must clear HAS_ALLIN_EQUITY"
        );
        assert_eq!(after_rb.players.iter().find(|p| p.seat_no == 1).unwrap().hole_len, 0);
        assert_eq!(after_rb.players.iter().find(|p| p.seat_no == 2).unwrap().hole_len, 2);
        snap
    };
    // Simulate crash before manifest.json write: restore pre-rollback manifest while SQLite holds rollback + SETTING_EV_OVERLAY_COMMITTED.
    fs::write(db3.join("manifest.json"), &pre_rb_manifest).unwrap();
    {
        let ro = Database::open_read_only(&db3).unwrap();
        let h_ro = ro.get_hand_by_uid(1).unwrap().unwrap();
        assert_eq!(h_ro.hand.flags & hand_flags::HAS_ALLIN_EQUITY, 0, "RO crash recovery must clear HAS_ALLIN_EQUITY");
        assert_eq!(h_ro.players.iter().find(|p| p.seat_no == 1).unwrap().hole_len, 0);
        assert_eq!(h_ro.players.iter().find(|p| p.seat_no == 2).unwrap().hole_len, 2);
    }
    {
        let ext = Database::extract_hands_from_inactive_db(&db3, &[1]).unwrap();
        let h_ext = &ext[&1];
        assert_eq!(h_ext.hand.flags & hand_flags::HAS_ALLIN_EQUITY, 0, "inactive extract after crash must clear HAS_ALLIN_EQUITY");
        assert_eq!(h_ext.players.iter().find(|p| p.seat_no == 1).unwrap().hole_len, 0);
        assert_eq!(h_ext.players.iter().find(|p| p.seat_no == 2).unwrap().hole_len, 2);
    }
    {
        let mut rw = Database::open_or_create(&db3).unwrap();
        let rep = rw.verify_restore_integrity().unwrap();
        assert!(rep.ok && rep.errors.is_empty(), "RW verify_restore_integrity must pass: {rep:?}");
        rw.compact_segments().unwrap();
        let h_cmp = rw.get_hand_by_uid(1).unwrap().unwrap();
        assert_eq!(h_cmp.hand.flags & hand_flags::HAS_ALLIN_EQUITY, 0);
        assert_eq!(h_cmp.players.iter().find(|p| p.seat_no == 1).unwrap().hole_len, 0);
        assert_eq!(h_cmp.players.iter().find(|p| p.seat_no == 2).unwrap().hole_len, 2);
    }

    // R1 P1 #4 & NEW-P2-03: Uncommitted 24B card_overlay + 32B ev_overlay tails are ignored by
    // read_lightweight_summary, open_read_only, and extract_hands_from_inactive_db; truncated ev_overlay.log fails closed.
    let tmp4 = TempDir::new("r2_p1_4_ev_tail");
    let db4 = tmp4.0.join("r2_p1_4.pddb");
    {
        let mut db = Database::open_or_create(&db4).unwrap();
        db.ingest_hands(
            "u1.txt",
            vec![make_turn_allin_hand("880003", "Hero", "Ah Ad", "Villain", "", "u1\n".into())],
            vec![],
        )
        .unwrap();
        db.ingest_hands(
            "u2.txt",
            vec![make_turn_allin_hand("880003", "Hero", "Ah Ad", "Villain", "Kh Kd", "u2\n".into())],
            vec![],
        )
        .unwrap();
    }
    let meta0 = Database::read_lightweight_summary(&db4).unwrap();
    let bogus_ev = pd_storage::dedup::EvOverlayRec {
        hand_uid: 1,
        ev_net_units: -999_999,
        upload_id: 2, // surviving live upload_id!
        seat_no: 1,
        flags: 0,
        flop_hand_class: 0,
        turn_hand_class: 0,
        river_hand_class: 0,
        _pad: [0; 3],
        ev_seq: 9_999,
    };
    let ev_path4 = db4.join("ev_overlay.log");
    let orig_ev_len = fs::metadata(&ev_path4).unwrap().len();
    {
        let mut f = OpenOptions::new().append(true).open(&ev_path4).unwrap();
        f.write_all(bytemuck::bytes_of(&bogus_ev)).unwrap();
    }
    let mut bogus_ov = Vec::with_capacity(24);
    bogus_ov.extend_from_slice(&1u64.to_le_bytes());
    bogus_ov.extend_from_slice(&2u32.to_le_bytes());
    bogus_ov.extend_from_slice(&[2, 2, 1, 2, 0xFF, 0xFF, 0xFF, 0xFF, 0, 0, 0, 0]);
    let ov_path4 = db4.join("card_overlay.log");
    {
        let mut f = OpenOptions::new().append(true).open(&ov_path4).unwrap();
        f.write_all(&bogus_ov).unwrap();
    }
    let meta1 = Database::read_lightweight_summary(&db4).unwrap();
    assert_eq!(
        meta1.stats.card_overlays_live, meta0.stats.card_overlays_live,
        "NEW-P2-03 read_lightweight_summary must ignore uncommitted card_overlay tail"
    );
    assert_eq!(
        meta1.db_snapshot_sig, meta0.db_snapshot_sig,
        "NEW-P2-03 read_lightweight_summary snapshot_sig must ignore uncommitted card/ev tails"
    );
    {
        let ext = Database::extract_hands_from_inactive_db(&db4, &[1]).unwrap();
        assert_eq!(ext[&1].players.iter().find(|p| p.seat_no == 1).unwrap().ev_net_units, 190_909);
    }
    {
        let db_rw = Database::open_or_create(&db4).unwrap();
        assert_eq!(fs::metadata(&ev_path4).unwrap().len(), orig_ev_len, "RW open must truncate uncommitted EV tail");
        assert_eq!(
            db_rw.get_hand_by_uid(1).unwrap().unwrap().players.iter().find(|p| p.seat_no == 1).unwrap().ev_net_units,
            190_909
        );
    }
    // Truncate ev_overlay.log to 16-byte header while ev_overlay_committed_count > 0 -> all readers fail closed!
    let ev_hdr = fs::read(&ev_path4).unwrap()[..16].to_vec();
    fs::write(&ev_path4, &ev_hdr).unwrap();
    assert!(Database::open_or_create(&db4).is_err(), "truncated ev_overlay.log must fail open_or_create");
    assert!(Database::open_read_only(&db4).is_err(), "truncated ev_overlay.log must fail open_read_only");
    assert!(
        Database::extract_hands_from_inactive_db(&db4, &[1]).is_err(),
        "truncated ev_overlay.log must fail extract_hands_from_inactive_db"
    );

    // NEW-P1-02: 3-seat sitting_out `PostDead 1bb` hand: hidden-then-revealed EV & flags match full-first identically.
    let make_3seat_postdead = |p2_cards: &str| {
        let bb = UNIT_SCALE;
        let mut boards = BoardSet::EMPTY;
        let board_cards: Vec<Card> = ["As", "7d", "2c", "Ks", "9h"]
            .into_iter()
            .map(|s| Card::parse(s).unwrap())
            .collect();
        boards.set_board(0, &board_cards);
        let raw = RawParsedHand {
            room: Room::PokerStars,
            room_hand_id: "880004".to_string(),
            tournament_id: None,
            table_name: "PostDeadT".to_string(),
            game_type: GameType::Nlh,
            format: GameFormat::Cash,
            currency: Currency::Usd,
            table_max: 6,
            button_seat: 1,
            timestamp_utc: 1_765_000_500,
            sb_units: bb / 2,
            bb_units: bb,
            ante_units: 0,
            straddle_units: 0,
            buyin_cents: 0,
            bounty_pool_cents: 0,
            buyin_currency: Currency::Usd,
            buyin_known: false,
            tournament_level: 0,
            rake_units: 0,
            splash_fee_units: 0,
            splash_dropped_units: 0,
            jackpot_units: 0,
            cashout_fee_units: 0,
            total_pot_reported: Some(41 * bb),
            is_rit: false,
            is_two_boards: false,
            is_bomb_pot: false,
            fixed_short_bb: false,
            seats: vec![
                RawSeat {
                    seat_no: 1,
                    player_name: "Hero".to_string(),
                    starting_stack: 20 * bb,
                    bounty: 0,
                    hole_cards: HoleCards::parse_tokens("Ah Ad"),
                    is_hero: true,
                    is_sitting_out: false,
                    showed_hand: true,
                    mucked_hand: false,
                },
                RawSeat {
                    seat_no: 2,
                    player_name: "Villain".to_string(),
                    starting_stack: 20 * bb,
                    bounty: 0,
                    hole_cards: HoleCards::parse_tokens(p2_cards),
                    is_hero: false,
                    is_sitting_out: false,
                    showed_hand: !p2_cards.is_empty(),
                    mucked_hand: false,
                },
                RawSeat {
                    seat_no: 3,
                    player_name: "Sitter".to_string(),
                    starting_stack: 20 * bb,
                    bounty: 0,
                    hole_cards: HoleCards::EMPTY,
                    is_hero: false,
                    is_sitting_out: true,
                    showed_hand: false,
                    mucked_hand: false,
                },
            ],
            events: vec![
                RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, bb / 2),
                RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, bb),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostDead, bb),
                RawEvent::simple(1, Street::Preflop, ActionKind::Call, bb / 2),
                RawEvent::simple(2, Street::Preflop, ActionKind::Check, 0),
                RawEvent::simple(2, Street::Flop, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Flop, ActionKind::Check, 0),
                RawEvent::simple(2, Street::Turn, ActionKind::Bet, 19 * bb),
                RawEvent::simple(1, Street::Turn, ActionKind::Call, 19 * bb),
                RawEvent::simple(1, Street::Showdown, ActionKind::Collect, 41 * bb),
            ],
            boards,
            raw_text: format!("3seat:{p2_cards}"),
        };
        let mut ch = canonicalize_and_verify(raw, 1, 1).unwrap();
        enrich_hand(&mut ch);
        let _ = pd_equity::compute_allin_ev_in_place(&mut ch);
        ch
    };
    let tmp_pd = TempDir::new("r2_postdead");
    let db_ov_p = tmp_pd.0.join("ov.pddb");
    let db_fr_p = tmp_pd.0.join("fr.pddb");
    {
        let mut db_ov = Database::open_or_create(&db_ov_p).unwrap();
        db_ov.ingest_hands("h.txt", vec![make_3seat_postdead("")], vec![]).unwrap();
        db_ov.ingest_hands("f.txt", vec![make_3seat_postdead("Kh Kd")], vec![]).unwrap();
        let mut db_fr = Database::open_or_create(&db_fr_p).unwrap();
        db_fr.ingest_hands("fr.txt", vec![make_3seat_postdead("Kh Kd")], vec![]).unwrap();

        let h_ov = db_ov.get_hand_by_uid(1).unwrap().unwrap();
        let h_fr = db_fr.get_hand_by_uid(1).unwrap().unwrap();
        for seat_no in [1u8, 2, 3] {
            let p_ov = h_ov.players.iter().find(|p| p.seat_no == seat_no).unwrap();
            let p_fr = h_fr.players.iter().find(|p| p.seat_no == seat_no).unwrap();
            assert_eq!(p_ov.ev_net_units, p_fr.ev_net_units, "NEW-P1-02 seat {seat_no} EV mismatch");
            assert_eq!(p_ov.preflop_flags, p_fr.preflop_flags, "NEW-P1-02 seat {seat_no} preflop_flags mismatch");
        }
        let sitter = h_ov.players.iter().find(|p| p.seat_no == 3).unwrap();
        assert_eq!(sitter.net_units, -UNIT_SCALE, "Sitter net must equal -1bb PostDead");
        assert_eq!(sitter.ev_net_units, -UNIT_SCALE, "NEW-P1-02 Sitter EV must stay -1bb (still sitting out)");
    }

    // NEW-P1-03: Legacy DB with `card_overlay.log` and no `ev_overlay.log` backfills EV + player_summary on RW open.
    let tmp_bf = TempDir::new("r2_backfill");
    let db_bf_p = tmp_bf.0.join("bf.pddb");
    let (hero_bf, vil_bf) = {
        let mut db = Database::open_or_create(&db_bf_p).unwrap();
        db.ingest_hands(
            "u1.txt",
            vec![make_turn_allin_hand("880005", "Hero", "Ah Ad", "Villain", "", "u1\n".into())],
            vec![],
        )
        .unwrap();
        db.ingest_hands(
            "u2.txt",
            vec![make_turn_allin_hand("880005", "Hero", "Ah Ad", "Villain", "Kh Kd", "u2\n".into())],
            vec![],
        )
        .unwrap();
        (
            db.resolve_player_id(Room::PokerStars, "Hero").unwrap().unwrap(),
            db.resolve_player_id(Room::PokerStars, "Villain").unwrap().unwrap(),
        )
    };
    let _ = fs::remove_file(db_bf_p.join("ev_overlay.log"));
    let mut mf: serde_json::Value =
        serde_json::from_slice(&fs::read(db_bf_p.join("manifest.json")).unwrap()).unwrap();
    if let Some(obj) = mf.as_object_mut() {
        obj.remove("ev_overlay_committed_count");
    }
    fs::write(db_bf_p.join("manifest.json"), serde_json::to_vec_pretty(&mf).unwrap()).unwrap();
    {
        let conn = rusqlite::Connection::open(db_bf_p.join("meta.sqlite")).unwrap();
        conn.execute("UPDATE player_summary SET ev_bb_sum = 20.0 WHERE player_id = ?1", [hero_bf as i64]).unwrap();
        conn.execute("UPDATE player_summary SET ev_bb_sum = -20.0 WHERE player_id = ?1", [vil_bf as i64]).unwrap();
        let _ = conn.execute("DELETE FROM db_settings WHERE key = 'ev_overlay_committed_for_gen'", []);
    }
    {
        let db = Database::open_or_create(&db_bf_p).unwrap();
        assert!(db_bf_p.join("ev_overlay.log").is_file(), "NEW-P1-03 RW open must backfill ev_overlay.log");
        let h = db.get_hand_by_uid(1).unwrap().unwrap();
        assert_ne!(h.hand.flags & hand_flags::HAS_ALLIN_EQUITY, 0);
        assert_eq!(h.players.iter().find(|p| p.seat_no == 1).unwrap().ev_net_units, 190_909);
        let sum = db.get_player_summary(hero_bf).unwrap().unwrap();
        let sum_v = db.get_player_summary(vil_bf).unwrap().unwrap();
        assert!(
            (sum.ev_bb_sum - 19.0909).abs() < 0.002,
            "NEW-P1-03 RW open backfill must update Hero player_summary.ev_bb_sum, got {}",
            sum.ev_bb_sum
        );
        assert!(
            (sum_v.ev_bb_sum + 19.0909).abs() < 0.002,
            "NEW-P1-03 RW open backfill must update Villain player_summary.ev_bb_sum, got {}",
            sum_v.ev_bb_sum
        );
        assert!((sum.ev_bb_sum + sum_v.ev_bb_sum).abs() < 1e-6);
    }

    // Step 2 deferred backfill (`ev_overlay_backfill_pending: true`):
    // 1. Re-import healing with rollback preservation (U3 duplicate heals EV tagged U2; rolling back U3 preserves EV).
    // 2. rebuild_player_summary runs parallel backfill and clears ev_overlay_backfill_pending.
    let tmp_def_a = TempDir::new("r2_def_a");
    let db_def_a = tmp_def_a.0.join("def_a.pddb");
    let (hero_a, h_full_a, dkey_a) = seed_deferred_overlay_fixture(&db_def_a, 880_006);
    {
        let mut db = Database::open_or_create(&db_def_a).unwrap();
        assert!(db.manifest().ev_overlay_backfill_pending);
        let prefilter = db.prepare_dedup_prefilter().unwrap();
        assert!(
            !prefilter.can_fast_skip_duplicate(dkey_a, 0b110),
            "pending unbackfilled overlaid hand must NOT fast-skip duplicate check"
        );
        assert!(
            !prefilter.can_fast_skip_duplicate(dkey_a, 0),
            "pending unbackfilled overlaid hand must NOT fast-skip even with mask 0"
        );
        drop(prefilter);

        let u3 = db.ingest_hands("u3_noop.txt", vec![h_full_a], vec![]).unwrap();
        let h_healed = db.get_hand_by_uid(1).unwrap().unwrap();
        assert_ne!(h_healed.hand.flags & hand_flags::HAS_ALLIN_EQUITY, 0);
        assert_eq!(h_healed.players.iter().find(|p| p.seat_no == 1).unwrap().ev_net_units, 190_909);
        let sum_a = db.get_player_summary(hero_a).unwrap().unwrap();
        let vil_a = db.resolve_player_id(Room::PokerStars, "Villain").unwrap().unwrap();
        let sum_va = db.get_player_summary(vil_a).unwrap().unwrap();
        assert!(
            (sum_a.ev_bb_sum - 19.0909).abs() < 0.002,
            "duplicate U3 heal must update Hero player_summary.ev_bb_sum, got {}",
            sum_a.ev_bb_sum
        );
        assert!(
            (sum_va.ev_bb_sum + 19.0909).abs() < 0.002,
            "duplicate U3 heal must update Villain player_summary.ev_bb_sum, got {}",
            sum_va.ev_bb_sum
        );
        assert!((sum_a.ev_bb_sum + sum_va.ev_bb_sum).abs() < 0.002);
        assert!(db.rollback_upload(u3.upload_id).unwrap());
        let h_after_rb = db.get_hand_by_uid(1).unwrap().unwrap();
        assert_ne!(
            h_after_rb.hand.flags & hand_flags::HAS_ALLIN_EQUITY,
            0,
            "rolling back no-op duplicate U3 must preserve healed EV stamped with U2"
        );
        assert_eq!(h_after_rb.players.iter().find(|p| p.seat_no == 1).unwrap().ev_net_units, 190_909);
        let sum_after_rb = db.get_player_summary(hero_a).unwrap().unwrap();
        assert!(
            (sum_after_rb.ev_bb_sum - 19.0909).abs() < 0.002,
            "rolling back no-op duplicate U3 must preserve healed player_summary EV, got {}",
            sum_after_rb.ev_bb_sum
        );
    }

    let tmp_def_b = TempDir::new("r2_def_b");
    let db_def_b = tmp_def_b.0.join("def_b.pddb");
    let (hero_b, _, _) = seed_deferred_overlay_fixture(&db_def_b, 880_007);
    {
        let mut db = Database::open_or_create(&db_def_b).unwrap();
        assert!(db.manifest().ev_overlay_backfill_pending);
        db.rebuild_player_summary().unwrap();
        assert!(!db.manifest().ev_overlay_backfill_pending, "rebuild_player_summary must clear pending flag");
        assert!(db_def_b.join("ev_overlay.log").is_file(), "rebuild_player_summary must create ev_overlay.log");
        let sum_b = db.get_player_summary(hero_b).unwrap().unwrap();
        let vil_b = db.resolve_player_id(Room::PokerStars, "Villain").unwrap().unwrap();
        let sum_vb = db.get_player_summary(vil_b).unwrap().unwrap();
        assert!(
            (sum_b.ev_bb_sum - 19.0909).abs() < 0.002,
            "rebuild_player_summary parallel backfill must update Hero EV summary, got {}",
            sum_b.ev_bb_sum
        );
        assert!(
            (sum_vb.ev_bb_sum + 19.0909).abs() < 0.002,
            "rebuild_player_summary parallel backfill must update Villain EV summary, got {}",
            sum_vb.ev_bb_sum
        );
        assert!((sum_b.ev_bb_sum + sum_vb.ev_bb_sum).abs() < 0.002);
    }
}

fn make_preflop_fold_overlay_pair(base_id: u64, count: usize) -> (Vec<CanonicalHand>, Vec<CanonicalHand>) {
    let bb = UNIT_SCALE;
    let build_one = |p2_cards: &str| {
        let raw = RawParsedHand {
            room: Room::PokerStars,
            room_hand_id: format!("pf_{base_id}"),
            tournament_id: None,
            table_name: "PfOv".to_string(),
            game_type: GameType::Nlh,
            format: GameFormat::Cash,
            currency: Currency::Usd,
            table_max: 6,
            button_seat: 1,
            timestamp_utc: 1_765_010_000,
            sb_units: bb / 2,
            bb_units: bb,
            ante_units: 0,
            straddle_units: 0,
            buyin_cents: 0,
            bounty_pool_cents: 0,
            buyin_currency: Currency::Usd,
            buyin_known: false,
            tournament_level: 0,
            rake_units: 0,
            splash_fee_units: 0,
            splash_dropped_units: 0,
            jackpot_units: 0,
            cashout_fee_units: 0,
            total_pot_reported: Some(2 * bb),
            is_rit: false,
            is_two_boards: false,
            is_bomb_pot: false,
            fixed_short_bb: false,
            seats: vec![
                RawSeat {
                    seat_no: 1,
                    player_name: "FillerA".to_string(),
                    starting_stack: 100 * bb,
                    bounty: 0,
                    hole_cards: HoleCards::parse_tokens("As Ks"),
                    is_hero: true,
                    is_sitting_out: false,
                    showed_hand: false,
                    mucked_hand: false,
                },
                RawSeat {
                    seat_no: 2,
                    player_name: "FillerB".to_string(),
                    starting_stack: 100 * bb,
                    bounty: 0,
                    hole_cards: HoleCards::parse_tokens(p2_cards),
                    is_hero: false,
                    is_sitting_out: false,
                    showed_hand: !p2_cards.is_empty(),
                    mucked_hand: false,
                },
            ],
            events: vec![
                RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, bb / 2),
                RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, bb),
                RawEvent::simple(1, Street::Preflop, ActionKind::Raise, 2 * bb),
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(1, Street::Preflop, ActionKind::UncalledReturn, bb + bb / 2),
                RawEvent::simple(1, Street::Showdown, ActionKind::Collect, 2 * bb),
            ],
            boards: BoardSet::EMPTY,
            raw_text: format!("pf_{base_id}:{p2_cards}"),
        };
        let mut ch = canonicalize_and_verify(raw, 1, 1).unwrap();
        enrich_hand(&mut ch);
        ch
    };
    let tmpl_h = build_one("");
    let tmpl_r = build_one("Kh Kd");
    let mut hidden = Vec::with_capacity(count);
    let mut reveal = Vec::with_capacity(count);
    for i in 0..count {
        let k = base_id + i as u64;
        let mut a = tmpl_h.clone();
        a.hand_rec.dedup_key = k;
        a.room_hand_id = k.to_string();
        hidden.push(a);
        let mut b = tmpl_r.clone();
        b.hand_rec.dedup_key = k;
        b.room_hand_id = k.to_string();
        reveal.push(b);
    }
    (hidden, reveal)
}

/// Seeds a deferred EV-backfill fixture (`5,001` live card overlays > `SYNC_EV_BACKFILL_MAX_OVERLAYS`,
/// including 1 all-in hand `Hero Ah Ad` vs `Villain Kh Kd` at ~19.0909 bb EV) so genuine
/// `Database::open_or_create` leaves `ev_overlay_backfill_pending == true`.
fn seed_deferred_overlay_fixture(db_path: &std::path::Path, allin_id: u64) -> (u64, CanonicalHand, u64) {
    let h_hidden = make_turn_allin_hand(&allin_id.to_string(), "Hero", "Ah Ad", "Villain", "", "u1\n".into());
    let h_full = make_turn_allin_hand(&allin_id.to_string(), "Hero", "Ah Ad", "Villain", "Kh Kd", "u2\n".into());
    let dkey = h_full.hand_rec.dedup_key;
    let (mut fillers_h, mut fillers_r) = make_preflop_fold_overlay_pair(allin_id * 10_000, 5_001);
    let mut batch1 = Vec::with_capacity(fillers_h.len() + 1);
    batch1.push(h_hidden);
    batch1.append(&mut fillers_h);
    let mut batch2 = Vec::with_capacity(fillers_r.len() + 1);
    batch2.push(h_full.clone());
    batch2.append(&mut fillers_r);

    let (hero, villain) = {
        let mut db = Database::open_or_create(db_path).unwrap();
        db.ingest_hands("u1.txt", batch1, vec![]).unwrap();
        db.ingest_hands("u2.txt", batch2, vec![]).unwrap();
        (
            db.resolve_player_id(Room::PokerStars, "Hero").unwrap().unwrap(),
            db.resolve_player_id(Room::PokerStars, "Villain").unwrap().unwrap(),
        )
    };
    let _ = fs::remove_file(db_path.join("ev_overlay.log"));
    let mut val: serde_json::Value =
        serde_json::from_slice(&fs::read(db_path.join("manifest.json")).unwrap()).unwrap();
    if let Some(obj) = val.as_object_mut() {
        obj.insert("ev_overlay_committed_count".into(), serde_json::json!(0));
        obj.insert("ev_overlay_backfill_pending".into(), serde_json::json!(true));
    }
    fs::write(db_path.join("manifest.json"), serde_json::to_vec_pretty(&val).unwrap()).unwrap();
    let conn = rusqlite::Connection::open(db_path.join("meta.sqlite")).unwrap();
    conn.execute("UPDATE player_summary SET ev_bb_sum = 20.0 WHERE player_id = ?1", [hero as i64]).unwrap();
    conn.execute("UPDATE player_summary SET ev_bb_sum = -20.0 WHERE player_id = ?1", [villain as i64]).unwrap();
    let _ = conn.execute("DELETE FROM db_settings WHERE key = 'ev_overlay_committed_for_gen'", []);
    (hero, h_full, dkey)
}

#[test]
fn r4_p1_01_concurrent_streaming_upload_ev_delta_routing() {
    for finish_b_first in [true, false] {
        let tmp = TempDir::new(if finish_b_first { "r4_p1_01_bfirst" } else { "r4_p1_01_afirst" });
        let db_dir = tmp.0.join("db.pddb");
        let mut db = Database::open_or_create(&db_dir).unwrap();

        let u_a = db.begin_streaming_upload("u_a.txt", pd_storage::IngestOptions::default()).unwrap();
        // Chunk 1 of A flushes (SpacerA/SpacerB written to SQLite, Hero not in DB yet).
        db.append_upload_chunk(
            u_a,
            vec![make_turn_allin_hand("770101", "SpacerA", "5c 5d", "SpacerB", "4c 4d", "s1\n".into())],
            vec![],
        )
        .unwrap();
        // Chunk 2 of A does NOT flush (chunk_index = 2 < 20): Hero (+20.0 bb) stays in A.pending_summary_deltas.
        db.append_upload_chunk(
            u_a,
            vec![make_turn_allin_hand("770102", "Hero", "Ah Ad", "Villain", "", "h_hidden\n".into())],
            vec![],
        )
        .unwrap();

        // Concurrent Upload B starts BEFORE A finishes; chunk_index == 1 flushes immediately (`hands == 0, ev == -0.9091`).
        let u_b = db.begin_streaming_upload("u_b.txt", pd_storage::IngestOptions::default()).unwrap();
        db.append_upload_chunk(
            u_b,
            vec![make_turn_allin_hand("770102", "Hero", "Ah Ad", "Villain", "Kh Kd", "h_reveal\n".into())],
            vec![],
        )
        .unwrap();

        let hero_pid = db.resolve_player_id(Room::PokerStars, "Hero").unwrap().unwrap();
        let live_sum = db.get_player_summary(hero_pid).unwrap().unwrap();
        assert_eq!(live_sum.hands, 1);
        assert!(
            (live_sum.ev_bb_sum - 19.0909).abs() < 0.002,
            "live summary during concurrent upload must include routed EV delta (~19.0909), got {}",
            live_sum.ev_bb_sum
        );

        if finish_b_first {
            db.finish_streaming_upload(u_b).unwrap();
            db.finish_streaming_upload(u_a).unwrap();
        } else {
            db.finish_streaming_upload(u_a).unwrap();
            db.finish_streaming_upload(u_b).unwrap();
        }
        assert!(!db.is_summary_dirty());
        let done_sum = db.get_player_summary(hero_pid).unwrap().unwrap();
        assert!(
            (done_sum.ev_bb_sum - 19.0909).abs() < 0.002,
            "finished concurrent uploads (finish_b_first={finish_b_first}) must preserve ~19.0909, got {}",
            done_sum.ev_bb_sum
        );
        drop(db);

        let reopened = Database::open_or_create(&db_dir).unwrap();
        assert!(!reopened.is_summary_dirty());
        let reopen_sum = reopened.get_player_summary(hero_pid).unwrap().unwrap();
        assert!(
            (reopen_sum.ev_bb_sum - 19.0909).abs() < 0.002,
            "reopened DB summary must remain ~19.0909, got {}",
            reopen_sum.ev_bb_sum
        );
    }
}

#[test]
fn r4_p1_02_to_07_and_p2_01_p2_05_backfill_corruption_and_fail_closed() {
    let setup_hidden_revealed = |dir: &std::path::Path, remove_ev: bool| -> u64 {
        let mut db = Database::open_or_create(dir).unwrap();
        db.ingest_hands(
            "u1.txt",
            vec![make_turn_allin_hand("780001", "Hero", "Ah Ad", "Villain", "", "u1\n".into())],
            vec![],
        )
        .unwrap();
        db.ingest_hands(
            "u2.txt",
            vec![make_turn_allin_hand("780001", "Hero", "Ah Ad", "Villain", "Kh Kd", "u2\n".into())],
            vec![],
        )
        .unwrap();
        let pid = db.resolve_player_id(Room::PokerStars, "Hero").unwrap().unwrap();
        drop(db);
        if remove_ev {
            let _ = fs::remove_file(dir.join("ev_overlay.log"));
            let mut val: serde_json::Value =
                serde_json::from_slice(&fs::read(dir.join("manifest.json")).unwrap()).unwrap();
            if let Some(obj) = val.as_object_mut() {
                obj.insert("ev_overlay_committed_count".into(), serde_json::json!(0));
                obj.insert("ev_overlay_backfill_pending".into(), serde_json::json!(true));
            }
            fs::write(dir.join("manifest.json"), serde_json::to_vec_pretty(&val).unwrap()).unwrap();
            let conn = rusqlite::Connection::open(dir.join("meta.sqlite")).unwrap();
            conn.execute("UPDATE player_summary SET ev_bb_sum = 20.0 WHERE player_id = ?1", [pid as i64]).unwrap();
            let _ = conn.execute("DELETE FROM db_settings WHERE key = 'ev_overlay_committed_for_gen'", []);
        }
        pid
    };

    // P1-02: Deferred DB (> 5,000 overlays) surfaces is_summary_dirty() + LightweightDbSummary fields,
    // blocks raw begin_compaction_plan, and compact_segments backfills cleanly before repacking.
    let tmp02 = TempDir::new("r4_p1_02");
    let db02_p = tmp02.0.join("db02.pddb");
    let (hero02, _, _) = seed_deferred_overlay_fixture(&db02_p, 780_002);
    {
        let lw = Database::read_lightweight_summary(&db02_p).unwrap();
        assert!(!lw.summary_dirty, "P1-02 lightweight summary_dirty stays false when only EV backfill is pending");
        assert!(lw.ev_overlay_backfill_pending);
        let mut db = Database::open_or_create(&db02_p).unwrap();
        assert!(!db.is_summary_dirty(), "P1-02 is_summary_dirty stays false so O(1) seat counts stay active");
        assert!(db.has_ev_overlay_backfill_pending());
        assert!(db.needs_summary_or_ev_refresh());
        assert!(matches!(db.begin_compaction_plan(), Err(pd_storage::StorageError::Busy(_))));
        db.compact_segments().unwrap();
        assert!(!db.has_ev_overlay_backfill_pending());
        assert!(!db.is_summary_dirty());
        assert!(!db.needs_summary_or_ev_refresh());
        let sum = db.get_player_summary(hero02).unwrap().unwrap();
        let vil02 = db.resolve_player_id(Room::PokerStars, "Villain").unwrap().unwrap();
        let sum_v = db.get_player_summary(vil02).unwrap().unwrap();
        assert!((sum.ev_bb_sum - 19.0909).abs() < 0.002);
        assert!((sum_v.ev_bb_sum + 19.0909).abs() < 0.002);
        assert!((sum.ev_bb_sum + sum_v.ev_bb_sum).abs() < 0.002);
    }

    // P1-03 & P1-04: Simulate post-anchor interrupted backfill: manifest ALREADY anchored `Some(0)` and
    // `ev_overlay_backfill_pending = true` BEFORE writing uncommitted `ev_overlay.log` bytes on disk,
    // and SQLite TX had not committed yet -> RW open truncates uncommitted EV tail, retries backfill
    // once atomically (single SQLite TX updates summary + db_settings), no double subtraction.
    let tmp03 = TempDir::new("r4_p1_03_04");
    let db03_p = tmp03.0.join("db03.pddb");
    let hero03 = setup_hidden_revealed(&db03_p, false);
    let vil03 = {
        let db = Database::open_read_only(&db03_p).unwrap();
        db.resolve_player_id(Room::PokerStars, "Villain").unwrap().unwrap()
    };
    {
        // Keep uncommitted ev_overlay.log bytes on disk, anchor manifest at `Some(0)` + pending=true,
        // and revert SQLite summary & ev_overlay_committed_for_gen as if process crashed right after EV log append.
        let mut val: serde_json::Value =
            serde_json::from_slice(&fs::read(db03_p.join("manifest.json")).unwrap()).unwrap();
        if let Some(obj) = val.as_object_mut() {
            obj.insert("ev_overlay_committed_count".into(), serde_json::json!(0));
            obj.insert("ev_overlay_backfill_pending".into(), serde_json::json!(true));
        }
        fs::write(db03_p.join("manifest.json"), serde_json::to_vec_pretty(&val).unwrap()).unwrap();
        let conn = rusqlite::Connection::open(db03_p.join("meta.sqlite")).unwrap();
        conn.execute("UPDATE player_summary SET ev_bb_sum = 20.0 WHERE player_id = ?1", [hero03 as i64]).unwrap();
        conn.execute("UPDATE player_summary SET ev_bb_sum = -20.0 WHERE player_id = ?1", [vil03 as i64]).unwrap();
        let _ = conn.execute("DELETE FROM db_settings WHERE key = 'ev_overlay_committed_for_gen'", []);
    }
    {
        let db = Database::open_or_create(&db03_p).unwrap();
        assert!(!db.has_ev_overlay_backfill_pending());
        assert!(db.manifest().ev_overlay_committed_count.is_some_and(|c| c > 0));
        let sum = db.get_player_summary(hero03).unwrap().unwrap();
        let sum_v = db.get_player_summary(vil03).unwrap().unwrap();
        assert!(
            (sum.ev_bb_sum - 19.0909).abs() < 0.002,
            "P1-03/04 crash-recovery backfill must apply Hero delta cleanly once (~19.0909), got {}",
            sum.ev_bb_sum
        );
        assert!(
            (sum_v.ev_bb_sum + 19.0909).abs() < 0.002,
            "P1-03/04 crash-recovery backfill must apply Villain delta cleanly once (~-19.0909), got {}",
            sum_v.ev_bb_sum
        );
        assert!((sum.ev_bb_sum + sum_v.ev_bb_sum).abs() < 1e-6);
    }

    // P1-05: Deferred EV backfill (> 5,000 overlays) with update_summaries=false (rebuild_player_summary path)
    // cancelled right after committing EV overlays must leave summary_dirty=true on disk and across reopen.
    let tmp05 = TempDir::new("r4_p1_05");
    let db05_p = tmp05.0.join("db05.pddb");
    let (_hero05, _, _) = seed_deferred_overlay_fixture(&db05_p, 780_005);
    {
        let mut db = Database::open_or_create(&db05_p).unwrap();
        assert!(db.manifest().ev_overlay_backfill_pending);
        assert!(!db.manifest().summary_dirty);
        let added = db.backfill_missing_ev_overlays_cancellable(false, None).unwrap();
        assert!(added > 0);
        assert!(db.manifest().summary_dirty, "P1-05 must mark summary_dirty=true when update_summaries=false commits EV overlays");
        assert!(!db.manifest().ev_overlay_backfill_pending);
        let cancelled = std::sync::atomic::AtomicBool::new(true);
        assert!(matches!(
            db.rebuild_player_summary_cancellable(Some(&cancelled)),
            Err(pd_storage::StorageError::Cancelled)
        ));
        assert!(db.is_summary_dirty());
        let lw = Database::read_lightweight_summary(&db05_p).unwrap();
        assert!(lw.summary_dirty, "cancelled rebuild after EV backfill must still expose summary_dirty=true");
        // P1-05 R4 regression: starting & finishing an empty upload without reopening must NOT clear summary_dirty!
        let eu = db.begin_streaming_upload("empty_r5.txt", pd_storage::IngestOptions::default()).unwrap();
        db.finish_streaming_upload(eu).unwrap();
        assert!(db.is_summary_dirty(), "P1-05 empty upload must not clear summary_dirty before full rebuild");
        assert!(db.manifest().summary_dirty);
        assert!(Database::read_lightweight_summary(&db05_p).unwrap().summary_dirty);
    }

    // P1-06: compaction_dedup_pending=true fails closed in BOTH read_lightweight_summary and extract_hands_from_inactive_db.
    let tmp06 = TempDir::new("r4_p1_06");
    let db06_p = tmp06.0.join("db06.pddb");
    setup_hidden_revealed(&db06_p, false);
    {
        let mut val: serde_json::Value =
            serde_json::from_slice(&fs::read(db06_p.join("manifest.json")).unwrap()).unwrap();
        if let Some(obj) = val.as_object_mut() {
            obj.insert("compaction_dedup_pending".into(), serde_json::json!(true));
        }
        fs::write(db06_p.join("manifest.json"), serde_json::to_vec_pretty(&val).unwrap()).unwrap();
        assert!(matches!(
            Database::read_lightweight_summary(&db06_p),
            Err(pd_storage::StorageError::Corrupt { .. })
        ));
        assert!(matches!(
            Database::extract_hands_from_inactive_db(&db06_p, &[1]),
            Err(pd_storage::StorageError::Corrupt { .. })
        ));
    }

    // P1-07: Malformed ev_overlay_committed_for_gen in meta.sqlite fails closed across open_read_only,
    // read_lightweight_summary, extract_hands_from_inactive_db, and verify_restore_integrity.
    let tmp07 = TempDir::new("r4_p1_07");
    let db07_p = tmp07.0.join("db07.pddb");
    setup_hidden_revealed(&db07_p, false);
    {
        let open_db = Database::open_or_create(&db07_p).unwrap();
        let conn = rusqlite::Connection::open(db07_p.join("meta.sqlite")).unwrap();
        conn.execute(
            "INSERT INTO db_settings (key, value, updated_at) VALUES ('ev_overlay_committed_for_gen', 'broken', 1)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            [],
        )
        .unwrap();
        let integrity = open_db.verify_restore_integrity().unwrap();
        assert!(
            integrity.errors.iter().any(|e| e.contains("SQLite EV overlay")),
            "P1-07 verify_restore_integrity must report corrupt EV setting: {integrity:?}"
        );
    }
    assert!(matches!(
        Database::open_read_only(&db07_p),
        Err(pd_storage::StorageError::Corrupt { .. })
    ));
    assert!(matches!(
        Database::read_lightweight_summary(&db07_p),
        Err(pd_storage::StorageError::Corrupt { .. })
    ));
    assert!(matches!(
        Database::extract_hands_from_inactive_db(&db07_p, &[1]),
        Err(pd_storage::StorageError::Corrupt { .. })
    ));

    // P1-07 R4/R5 regression: missing meta.sqlite on a genuinely dictionary-unbound legacy DB
    // must still fail closed with the early metadata error path inside extract_hands_from_inactive_db.
    let tmp07_miss = TempDir::new("r5_p1_07_missing_meta");
    let db07_miss_p = tmp07_miss.0.join("db07_miss.pddb");
    setup_hidden_revealed(&db07_miss_p, false);
    {
        let seg1 = first_seg_dir(&db07_miss_p);
        let _ = fs::remove_file(seg1.join("segment_binding.bin"));
        let _ = fs::remove_file(seg1.join("player_dict.bin"));
        let mut mf: serde_json::Value =
            serde_json::from_slice(&fs::read(db07_miss_p.join("manifest.json")).unwrap()).unwrap();
        if let Some(obj) = mf.as_object_mut() {
            obj.insert("segment_bindings".into(), serde_json::json!({}));
        }
        fs::write(db07_miss_p.join("manifest.json"), serde_json::to_vec_pretty(&mf).unwrap()).unwrap();
        assert!(
            Database::extract_hands_from_inactive_db(&db07_miss_p, &[1]).is_ok(),
            "legacy unbound segment with meta.sqlite present must extract cleanly"
        );
    }
    fs::remove_file(db07_miss_p.join("meta.sqlite")).unwrap();
    let miss_res = Database::extract_hands_from_inactive_db(&db07_miss_p, &[1]);
    match miss_res {
        Err(pd_storage::StorageError::Corrupt { path, detail }) => {
            assert!(
                path.ends_with("meta.sqlite"),
                "expected early meta.sqlite path, got {}",
                path.display()
            );
            assert!(
                detail.contains("cannot verify rolled-back uploads or EV overlay metadata"),
                "unexpected detail: {detail}"
            );
        }
        other => panic!("expected early Corrupt error on unbound legacy segment without meta.sqlite, got {other:?}"),
    }

    // P2-01: Corrupt/truncated card_overlay.log fails closed in read_lightweight_summary when committed_count > 0.
    let tmp21 = TempDir::new("r4_p2_01");
    let db21_p = tmp21.0.join("db21.pddb");
    setup_hidden_revealed(&db21_p, false);
    {
        let mut f = OpenOptions::new().write(true).truncate(true).open(db21_p.join("card_overlay.log")).unwrap();
        f.write_all(b"BAD").unwrap();
        assert!(Database::read_lightweight_summary(&db21_p).is_err());
    }

    // P2-05: Dirty summary + >5,000 live card overlays must STILL defer backfill and skip sync rebuild on open.
    let tmp25 = TempDir::new("r4_p2_05");
    let db25_p = tmp25.0.join("db25.pddb");
    let (h_hidden, h_reveal) = make_preflop_fold_overlay_pair(100_000, 5_005);
    {
        let mut db = Database::open_or_create(&db25_p).unwrap();
        db.ingest_hands("h5k.txt", h_hidden, vec![]).unwrap();
        db.ingest_hands("r5k.txt", h_reveal, vec![]).unwrap();
    }
    let _ = fs::remove_file(db25_p.join("ev_overlay.log"));
    let mut mf25: serde_json::Value =
        serde_json::from_slice(&fs::read(db25_p.join("manifest.json")).unwrap()).unwrap();
    if let Some(obj) = mf25.as_object_mut() {
        obj.remove("ev_overlay_committed_count");
        obj.insert("ev_overlay_backfill_pending".into(), serde_json::json!(false));
        obj.insert("summary_dirty".into(), serde_json::json!(true));
    }
    fs::write(db25_p.join("manifest.json"), serde_json::to_vec_pretty(&mf25).unwrap()).unwrap();
    {
        let db = Database::open_or_create(&db25_p).unwrap();
        assert!(
            db.manifest().ev_overlay_backfill_pending,
            "P2-05 open with summary_dirty=true and >5,000 overlays must defer EV backfill"
        );
        assert!(db.is_summary_dirty());
        assert!(!db.has_live_ev_overlays(), "P2-05 must NOT synchronously backfill EV on open");
    }
}

#[test]
fn r4_p1_11_sitting_out_mandatory_blind_poster_parity_and_p1_09_e2e_canonicalize() {
    // P1-11: Seat 3 has `is_sitting_out = true` and posts mandatory `PostBb` with zero decisions
    // while Seat 1 & Seat 2 go all-in; hidden->reveal EV must match revealed-first identically.
    let make_3seat_postbb = |p2_cards: &str| {
        let bb = UNIT_SCALE;
        let mut boards = BoardSet::EMPTY;
        let b_cards: Vec<Card> = ["As", "7d", "2c", "Ks", "9h"]
            .into_iter()
            .map(|s| Card::parse(s).unwrap())
            .collect();
        boards.set_board(0, &b_cards);
        let raw = RawParsedHand {
            room: Room::PokerStars,
            room_hand_id: "789901".to_string(),
            tournament_id: None,
            table_name: "SitPostBb".to_string(),
            game_type: GameType::Nlh,
            format: GameFormat::Cash,
            currency: Currency::Usd,
            table_max: 6,
            button_seat: 1,
            timestamp_utc: 1_765_050_100,
            sb_units: bb / 2,
            bb_units: bb,
            ante_units: 0,
            straddle_units: 0,
            buyin_cents: 0,
            bounty_pool_cents: 0,
            buyin_currency: Currency::Usd,
            buyin_known: false,
            tournament_level: 0,
            rake_units: 0,
            splash_fee_units: 0,
            splash_dropped_units: 0,
            jackpot_units: 0,
            cashout_fee_units: 0,
            total_pot_reported: Some(41 * bb),
            is_rit: false,
            is_two_boards: false,
            is_bomb_pot: false,
            fixed_short_bb: false,
            seats: vec![
                RawSeat {
                    seat_no: 1,
                    player_name: "Hero".to_string(),
                    starting_stack: 20 * bb,
                    bounty: 0,
                    hole_cards: HoleCards::parse_tokens("Ah Ad"),
                    is_hero: true,
                    is_sitting_out: false,
                    showed_hand: true,
                    mucked_hand: false,
                },
                RawSeat {
                    seat_no: 2,
                    player_name: "Villain".to_string(),
                    starting_stack: 20 * bb,
                    bounty: 0,
                    hole_cards: HoleCards::parse_tokens(p2_cards),
                    is_hero: false,
                    is_sitting_out: false,
                    showed_hand: !p2_cards.is_empty(),
                    mucked_hand: false,
                },
                RawSeat {
                    seat_no: 3,
                    player_name: "SitOutBb".to_string(),
                    starting_stack: 20 * bb,
                    bounty: 0,
                    hole_cards: HoleCards::EMPTY,
                    is_hero: false,
                    is_sitting_out: true,
                    showed_hand: false,
                    mucked_hand: false,
                },
            ],
            events: vec![
                RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, bb / 2),
                RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, bb),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, bb),
                RawEvent::simple(1, Street::Preflop, ActionKind::Call, bb / 2),
                RawEvent::simple(2, Street::Preflop, ActionKind::Check, 0),
                RawEvent::simple(2, Street::Flop, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Flop, ActionKind::Check, 0),
                RawEvent::simple(2, Street::Turn, ActionKind::Bet, 19 * bb),
                RawEvent::simple(1, Street::Turn, ActionKind::Call, 19 * bb),
                RawEvent::simple(1, Street::Showdown, ActionKind::Collect, 41 * bb),
            ],
            boards,
            raw_text: format!("3seat_bb:{p2_cards}"),
        };
        let mut ch = canonicalize_and_verify(raw, 1, 1).unwrap();
        enrich_hand(&mut ch);
        let _ = pd_equity::compute_allin_ev_in_place(&mut ch);
        ch
    };
    let tmp11 = TempDir::new("r4_p1_11");
    let ov_p = tmp11.0.join("ov.pddb");
    let fr_p = tmp11.0.join("fr.pddb");
    let mut db_ov = Database::open_or_create(&ov_p).unwrap();
    db_ov.ingest_hands("h.txt", vec![make_3seat_postbb("")], vec![]).unwrap();
    db_ov.ingest_hands("r.txt", vec![make_3seat_postbb("Kh Kd")], vec![]).unwrap();
    let mut db_fr = Database::open_or_create(&fr_p).unwrap();
    db_fr.ingest_hands("fr.txt", vec![make_3seat_postbb("Kh Kd")], vec![]).unwrap();
    let h_ov = db_ov.get_hand_by_uid(1).unwrap().unwrap();
    let h_fr = db_fr.get_hand_by_uid(1).unwrap().unwrap();
    for seat_no in [1u8, 2, 3] {
        let po = h_ov.players.iter().find(|p| p.seat_no == seat_no).unwrap();
        let pf = h_fr.players.iter().find(|p| p.seat_no == seat_no).unwrap();
        assert_eq!(po.ev_net_units, pf.ev_net_units, "P1-11 seat {seat_no} EV mismatch");
        assert_eq!(po.preflop_flags, pf.preflop_flags, "P1-11 seat {seat_no} flags mismatch");
    }

    // P1-09 e2e canonicalize_and_verify: 15/30 tournament pot 625 split 312 + 313 must NOT quarantine.
    let bb_t = 30 * UNIT_SCALE;
    let mut boards_t = BoardSet::EMPTY;
    let bc_t: Vec<Card> = ["2s", "3d", "4c", "Jh", "Ts"]
        .into_iter()
        .map(|s| Card::parse(s).unwrap())
        .collect();
    boards_t.set_board(0, &bc_t);
    let tourney_split = RawParsedHand {
        room: Room::PokerStars,
        room_hand_id: "990625".to_string(),
        tournament_id: Some("100625".to_string()),
        table_name: "T625".to_string(),
        game_type: GameType::Nlh,
        format: GameFormat::Mtt,
        currency: Currency::Chips,
        table_max: 3,
        button_seat: 1,
        timestamp_utc: 1_765_060_625,
        sb_units: 15 * UNIT_SCALE,
        bb_units: bb_t,
        ante_units: 0,
        straddle_units: 0,
        buyin_cents: 1000,
        bounty_pool_cents: 0,
        buyin_currency: Currency::Usd,
        buyin_known: true,
        tournament_level: 1,
        rake_units: 0,
        splash_fee_units: 0,
        splash_dropped_units: 0,
        jackpot_units: 0,
        cashout_fee_units: 0,
        total_pot_reported: Some(625 * UNIT_SCALE),
        is_rit: false,
        is_two_boards: false,
        is_bomb_pot: false,
        fixed_short_bb: false,
        seats: vec![
            RawSeat {
                seat_no: 1,
                player_name: "T1".to_string(),
                starting_stack: 310 * UNIT_SCALE,
                bounty: 0,
                hole_cards: HoleCards::parse_tokens("Ah Ac"),
                is_hero: true,
                is_sitting_out: false,
                showed_hand: true,
                mucked_hand: false,
            },
            RawSeat {
                seat_no: 2,
                player_name: "T2".to_string(),
                starting_stack: 310 * UNIT_SCALE,
                bounty: 0,
                hole_cards: HoleCards::parse_tokens("Ad As"),
                is_hero: false,
                is_sitting_out: false,
                showed_hand: true,
                mucked_hand: false,
            },
            RawSeat {
                seat_no: 3,
                player_name: "T3".to_string(),
                starting_stack: 100 * UNIT_SCALE,
                bounty: 0,
                hole_cards: HoleCards::EMPTY,
                is_hero: false,
                is_sitting_out: false,
                showed_hand: false,
                mucked_hand: false,
            },
        ],
        events: vec![
            RawEvent::simple(3, Street::Preflop, ActionKind::PostDead, 5 * UNIT_SCALE),
            RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, 15 * UNIT_SCALE),
            RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, 30 * UNIT_SCALE),
            RawEvent::simple(3, Street::Preflop, ActionKind::Fold, 0),
            RawEvent::simple(1, Street::Preflop, ActionKind::AllIn, 295 * UNIT_SCALE),
            RawEvent::simple(2, Street::Preflop, ActionKind::Call, 280 * UNIT_SCALE),
            RawEvent::simple(1, Street::Showdown, ActionKind::Collect, 312 * UNIT_SCALE),
            RawEvent::simple(2, Street::Showdown, ActionKind::Collect, 313 * UNIT_SCALE),
        ],
        boards: boards_t,
        raw_text: "T625".to_string(),
    };
    let mut fixed_tourney = tourney_split;
    fixed_tourney.seats[0].starting_stack = 310 * UNIT_SCALE;
    canonicalize_and_verify(fixed_tourney, 1, 1).expect("15/30 tournament odd-chip 312+313 from pot 625 must verify cleanly");
}

#[test]
fn r5_p1_01_and_new_p1_01_unrouted_ev_latch_and_stale_prepared_chunk_guard() {
    // P1-01: When an unrouted EV-only delta leaves summary_dirty=true (no SQLite row and no active
    // uploader buffer), a subsequent empty streaming upload must NOT clear summary_dirty.
    let tmp1 = TempDir::new("r5_p1_01");
    let db1_p = tmp1.0.join("db1.pddb");
    {
        let mut db = Database::open_or_create(&db1_p).unwrap();
        db.ingest_hands(
            "u1.txt",
            vec![make_turn_allin_hand("790001", "Hero", "Ah Ad", "Villain", "", "u1\n".into())],
            vec![],
        )
        .unwrap();
        let hero_pid = db.resolve_player_id(Room::PokerStars, "Hero").unwrap().unwrap();
        drop(db);
        // Simulate un-inserted SQLite summary row (prior chunk summary insert failure).
        let conn = rusqlite::Connection::open(db1_p.join("meta.sqlite")).unwrap();
        conn.execute("DELETE FROM player_summary WHERE player_id = ?1", [hero_pid as i64])
            .unwrap();
        drop(conn);

        let mut db = Database::open_or_create(&db1_p).unwrap();
        db.ingest_hands(
            "u2.txt",
            vec![make_turn_allin_hand("790001", "Hero", "Ah Ad", "Villain", "Kh Kd", "u2\n".into())],
            vec![],
        )
        .unwrap();
        assert!(db.is_summary_dirty(), "P1-01 unrouted EV delta must keep summary_dirty=true");
        assert!(db.manifest().summary_dirty);

        // Start & finish empty upload without reopening DB: must STILL remain dirty!
        let eu = db
            .begin_streaming_upload("empty_p101.txt", pd_storage::IngestOptions::default())
            .unwrap();
        db.finish_streaming_upload(eu).unwrap();
        assert!(
            db.is_summary_dirty(),
            "P1-01 subsequent empty upload must NEVER clear unresolved summary_dirty"
        );
        assert!(db.manifest().summary_dirty);

        db.rebuild_player_summary().unwrap();
        assert!(!db.is_summary_dirty());
        let sum_h = db.get_player_summary(hero_pid).unwrap().unwrap();
        assert!((sum_h.ev_bb_sum - 19.0909).abs() < 0.002);
    }

    // NEW-P1-01: prepare_upload_chunk -> build_segment captures EV delta against deferred DB ->
    // rebuild_player_summary repairs DB & EV overlays -> commit_prepared_chunk must reject stale chunk
    // with StorageError::Busy instead of double-applying EV (-0.9091 twice -> 18.1818 bb).
    let tmp2 = TempDir::new("r5_new_p1_01");
    let db2_p = tmp2.0.join("db2.pddb");
    let (hero2, h_full2, _) = seed_deferred_overlay_fixture(&db2_p, 790_002);
    let mut db2 = Database::open_or_create(&db2_p).unwrap();
    let vil2 = db2.resolve_player_id(Room::PokerStars, "Villain").unwrap().unwrap();
    let uid = db2
        .begin_streaming_upload("u_dup.txt", pd_storage::IngestOptions::default())
        .unwrap();
    let prep = db2.prepare_upload_chunk(uid, vec![h_full2], vec![]).unwrap();
    let built = prep.build_segment().unwrap();

    db2.rebuild_player_summary().unwrap();
    assert!(!db2.has_ev_overlay_backfill_pending());

    let commit_res = db2.commit_prepared_chunk(built);
    assert!(
        matches!(commit_res, Err(pd_storage::StorageError::Busy(_))),
        "NEW-P1-01 commit_prepared_chunk must fail with Busy after EV state change, got {commit_res:?}"
    );
    let _ = db2.cancel_streaming_upload(uid, false);

    let sum_h2 = db2.get_player_summary(hero2).unwrap().unwrap();
    let sum_v2 = db2.get_player_summary(vil2).unwrap().unwrap();
    assert!(
        (sum_h2.ev_bb_sum - 19.0909).abs() < 0.002,
        "NEW-P1-01 Hero EV must stay ~19.0909 (not double-applied 18.1818), got {}",
        sum_h2.ev_bb_sum
    );
    assert!(
        (sum_v2.ev_bb_sum + 19.0909).abs() < 0.002,
        "NEW-P1-01 Villain EV must stay ~-19.0909, got {}",
        sum_v2.ev_bb_sum
    );
    assert!((sum_h2.ev_bb_sum + sum_v2.ev_bb_sum).abs() < 0.002);
}

fn make_coinpoker_splash_hand(
    room_hand_id: &str,
    s0_cards: &str,
    s1_cards: &str,
    s2_cards: &str,
    s3_cards: &str,
    raw_text: String,
) -> CanonicalHand {
    let bb = 20_000i64; // $2 -> UNIT_SCALE=10_000 per $1
    let u = UNIT_SCALE;
    let mut boards = BoardSet::EMPTY;
    let bc: Vec<Card> = ["2c", "7d", "9h", "Jc", "4s"]
        .into_iter()
        .map(|s| Card::parse(s).unwrap())
        .collect();
    boards.set_board(0, &bc);

    let raw = RawParsedHand {
        room: Room::CoinPoker,
        room_hand_id: room_hand_id.to_string(),
        tournament_id: None,
        table_name: "Splash3Way".to_string(),
        game_type: GameType::Nlh,
        format: GameFormat::Cash,
        currency: Currency::Usdt,
        table_max: 6,
        button_seat: 4,
        timestamp_utc: 1_765_100_001,
        sb_units: 10_000,
        bb_units: bb,
        ante_units: 0,
        straddle_units: 0,
        buyin_cents: 0,
        bounty_pool_cents: 0,
        buyin_currency: Currency::Usdt,
        buyin_known: false,
        tournament_level: 0,
        rake_units: 5 * u,
        splash_fee_units: 2_000,        // $0.20
        splash_dropped_units: 20 * u,   // $20.00
        jackpot_units: 0,
        cashout_fee_units: 0,
        total_pot_reported: None,
        is_rit: false,
        is_two_boards: false,
        is_bomb_pot: false,
        fixed_short_bb: false,
        seats: vec![
            RawSeat {
                seat_no: 1,
                player_name: "SplashA".to_string(),
                starting_stack: 100 * u,
                bounty: 0,
                hole_cards: HoleCards::parse_tokens(s0_cards),
                is_hero: true,
                is_sitting_out: false,
                showed_hand: !s0_cards.is_empty(),
                mucked_hand: false,
            },
            RawSeat {
                seat_no: 2,
                player_name: "SplashB".to_string(),
                starting_stack: 200 * u,
                bounty: 0,
                hole_cards: HoleCards::parse_tokens(s1_cards),
                is_hero: false,
                is_sitting_out: false,
                showed_hand: !s1_cards.is_empty(),
                mucked_hand: false,
            },
            RawSeat {
                seat_no: 3,
                player_name: "SplashC".to_string(),
                starting_stack: 200 * u,
                bounty: 0,
                hole_cards: HoleCards::parse_tokens(s2_cards),
                is_hero: false,
                is_sitting_out: false,
                showed_hand: !s2_cards.is_empty(),
                mucked_hand: false,
            },
            RawSeat {
                seat_no: 4,
                player_name: "SplashD".to_string(),
                starting_stack: 100 * u,
                bounty: 0,
                hole_cards: HoleCards::parse_tokens(s3_cards),
                is_hero: false,
                is_sitting_out: false,
                showed_hand: !s3_cards.is_empty(),
                mucked_hand: false,
            },
        ],
        events: vec![
            RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, u),
            RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, 2 * u),
            RawEvent::simple(3, Street::Preflop, ActionKind::Call, 2 * u),
            RawEvent::simple(4, Street::Preflop, ActionKind::Fold, 0),
            RawEvent::simple(1, Street::Preflop, ActionKind::Call, u),
            RawEvent::simple(2, Street::Preflop, ActionKind::Check, 0),
            RawEvent::simple(2, Street::Flop, ActionKind::Check, 0),
            RawEvent::simple(3, Street::Flop, ActionKind::Check, 0),
            RawEvent::simple(1, Street::Flop, ActionKind::Check, 0),
            RawEvent::simple(2, Street::Turn, ActionKind::Check, 0),
            RawEvent::simple(3, Street::Turn, ActionKind::Check, 0),
            RawEvent::simple(1, Street::Turn, ActionKind::AllIn, 98 * u),
            RawEvent::simple(2, Street::Turn, ActionKind::AllIn, 198 * u),
            RawEvent::simple(3, Street::Turn, ActionKind::Call, 198 * u),
            // Seat 1 collects Main ($316.88), Seat 2 collects Side ($197.92) -> net sum = $514.80
            RawEvent::simple(1, Street::Showdown, ActionKind::Collect, 3_168_800),
            RawEvent::simple(2, Street::Showdown, ActionKind::Collect, 1_979_200),
        ],
        boards,
        raw_text,
    };
    let mut ch = canonicalize_and_verify(raw, 1, 1).unwrap();
    enrich_hand(&mut ch);
    let _ = pd_equity::compute_allin_ev_in_place(&mut ch);
    ch
}

fn make_cashout_fee_positive_hand(
    room_hand_id: &str,
    p1_cards: &str,
    p2_cards: &str,
    raw_text: String,
) -> CanonicalHand {
    let bb = 20_000i64; // $2 -> UNIT_SCALE=10_000 per $1
    let u = UNIT_SCALE;
    let mut boards = BoardSet::EMPTY;
    let bc: Vec<Card> = ["2c", "7d", "9h", "Jc", "4s"]
        .into_iter()
        .map(|s| Card::parse(s).unwrap())
        .collect();
    boards.set_board(0, &bc);

    let raw = RawParsedHand {
        room: Room::GGPoker,
        room_hand_id: room_hand_id.to_string(),
        tournament_id: None,
        table_name: "CashoutT".to_string(),
        game_type: GameType::Nlh,
        format: GameFormat::Cash,
        currency: Currency::Usd,
        table_max: 6,
        button_seat: 1,
        timestamp_utc: 1_765_100_002,
        sb_units: u,
        bb_units: 2 * u,
        ante_units: 0,
        straddle_units: 0,
        buyin_cents: 0,
        bounty_pool_cents: 0,
        buyin_currency: Currency::Usd,
        buyin_known: false,
        tournament_level: 0,
        rake_units: 0,
        splash_fee_units: 0,
        splash_dropped_units: 0,
        jackpot_units: 0,
        cashout_fee_units: 2 * u, // Positive cashout insurance fee (excluded from All-in EV fees!)
        total_pot_reported: None,
        is_rit: false,
        is_two_boards: false,
        is_bomb_pot: false,
        fixed_short_bb: false,
        seats: vec![
            RawSeat {
                seat_no: 1,
                player_name: "CashoutA".to_string(),
                starting_stack: 100 * u,
                bounty: 0,
                hole_cards: HoleCards::parse_tokens(p1_cards),
                is_hero: true,
                is_sitting_out: false,
                showed_hand: !p1_cards.is_empty(),
                mucked_hand: false,
            },
            RawSeat {
                seat_no: 2,
                player_name: "CashoutB".to_string(),
                starting_stack: 100 * u,
                bounty: 0,
                hole_cards: HoleCards::parse_tokens(p2_cards),
                is_hero: false,
                is_sitting_out: false,
                showed_hand: !p2_cards.is_empty(),
                mucked_hand: false,
            },
        ],
        events: vec![
            RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, u),
            RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, bb),
            RawEvent::simple(1, Street::Preflop, ActionKind::Call, u),
            RawEvent::simple(2, Street::Preflop, ActionKind::Check, 0),
            RawEvent::simple(2, Street::Flop, ActionKind::Check, 0),
            RawEvent::simple(1, Street::Flop, ActionKind::Check, 0),
            RawEvent::simple(2, Street::Turn, ActionKind::AllIn, 98 * u),
            RawEvent::simple(1, Street::Turn, ActionKind::Call, 98 * u),
            RawEvent::simple(1, Street::Showdown, ActionKind::CashOut, 198 * u),
        ],
        boards,
        raw_text,
    };
    let mut ch = canonicalize_and_verify(raw, 1, 1).unwrap();
    enrich_hand(&mut ch);
    let _ = pd_equity::compute_allin_ev_in_place(&mut ch);
    ch
}

#[test]
fn r6_p1_02_04_05_and_p2_03_backfill_rollback_dirty_manifest_splash_cashout() {
    // 1. R5-P1-02: Missing SQLite player_summary row during BOTH deferred EV backfill AND rollback
    //    must latch SQLite player_summary_dirty="1" so reopen & read_lightweight_summary report dirty=true.
    let tmp_p102 = TempDir::new("r6_p1_02");
    let db_p102 = tmp_p102.0.join("p102.pddb");
    let (hero_p102, h_full_p102, _) = seed_deferred_overlay_fixture(&db_p102, 791_001);
    {
        let conn = rusqlite::Connection::open(db_p102.join("meta.sqlite")).unwrap();
        conn.execute("DELETE FROM player_summary WHERE player_id = ?1", [hero_p102 as i64])
            .unwrap();
    }
    {
        let mut db = Database::open_or_create(&db_p102).unwrap();
        let added = db.backfill_missing_ev_overlays_cancellable(true, None).unwrap();
        assert!(added > 0);
        assert!(db.is_summary_dirty(), "R5-P1-02 backfill with missing row must latch dirty");
        assert!(db.manifest().summary_dirty);
        assert!(
            Database::read_lightweight_summary(&db_p102).unwrap().summary_dirty,
            "R5-P1-02 lightweight summary must report dirty"
        );
    }
    {
        // Even if manifest.json still says summary_dirty=false (simulating crash after SQLite commit
        // before manifest write), SQLite `player_summary_dirty="1"` keeps read-only & lightweight
        // paths classified dirty across reopen until RW reopen / rebuild repairs it.
        let mut mf: serde_json::Value =
            serde_json::from_slice(&fs::read(db_p102.join("manifest.json")).unwrap()).unwrap();
        if let Some(obj) = mf.as_object_mut() {
            obj.insert("summary_dirty".into(), serde_json::json!(false));
        }
        fs::write(db_p102.join("manifest.json"), serde_json::to_vec_pretty(&mf).unwrap()).unwrap();
        assert!(
            Database::open_read_only(&db_p102).unwrap().is_summary_dirty(),
            "R5-P1-02 dirty latch must persist across reopen in SQLite"
        );
        assert!(Database::read_lightweight_summary(&db_p102).unwrap().summary_dirty);

        let mut db = Database::open_or_create(&db_p102).unwrap();
        assert!(!db.is_summary_dirty(), "RW open auto-rebuild must repair dirty summary");
        let sum_h = db.get_player_summary(hero_p102).unwrap().unwrap();
        assert!((sum_h.ev_bb_sum - 19.0909).abs() < 0.002);

        // Now ingest a duplicate overlay upload on top and roll back with Hero summary missing.
        let mut extra_reveal = h_full_p102.clone();
        extra_reveal.hand_rec.dedup_key = 791_099;
        extra_reveal.room_hand_id = "791099".to_string();
        let mut hidden_only = make_turn_allin_hand("791099", "Hero", "Ah Ad", "Villain", "", "h\n".into());
        hidden_only.hand_rec.dedup_key = 791_099;
        db.ingest_hands("base.txt", vec![hidden_only], vec![]).unwrap();
        let rec_ov = db.ingest_hands("ov.txt", vec![extra_reveal], vec![]).unwrap();
        drop(db);

        let conn = rusqlite::Connection::open(db_p102.join("meta.sqlite")).unwrap();
        conn.execute("DELETE FROM player_summary WHERE player_id = ?1", [hero_p102 as i64])
            .unwrap();
        drop(conn);

        let mut db = Database::open_or_create(&db_p102).unwrap();
        assert!(db.rollback_upload(rec_ov.upload_id).unwrap());
        assert!(
            db.is_summary_dirty(),
            "R5-P1-02 rollback with unapplied EV delta must latch summary_dirty"
        );
        assert!(Database::read_lightweight_summary(&db_p102).unwrap().summary_dirty);
    }
    {
        let mut mf: serde_json::Value =
            serde_json::from_slice(&fs::read(db_p102.join("manifest.json")).unwrap()).unwrap();
        if let Some(obj) = mf.as_object_mut() {
            obj.insert("summary_dirty".into(), serde_json::json!(false));
        }
        fs::write(db_p102.join("manifest.json"), serde_json::to_vec_pretty(&mf).unwrap()).unwrap();
        assert!(Database::open_read_only(&db_p102).unwrap().is_summary_dirty());
        assert!(Database::read_lightweight_summary(&db_p102).unwrap().summary_dirty);
        let db = Database::open_or_create(&db_p102).unwrap();
        assert!(!db.is_summary_dirty());
    }

    // 2. R5-P1-04: Failed manifest write during count-only backfill MUST NOT mutate in-memory
    //    `manifest.summary_dirty` prematurely; same-instance retry must still error until writable,
    //    then succeed cleanly and persist summary_dirty=true across reopen.
    let tmp_p104 = TempDir::new("r6_p1_04");
    let db_p104 = tmp_p104.0.join("p104.pddb");
    let (hero_p104, _, _) = seed_deferred_overlay_fixture(&db_p104, 791_002);
    {
        let mut db = Database::open_or_create(&db_p104).unwrap();
        assert!(db.manifest().ev_overlay_backfill_pending);
        assert!(!db.is_summary_dirty());
        let blocker = db_p104.join("manifest.json.tmp");
        fs::create_dir_all(&blocker).unwrap();

        let err1 = db.backfill_missing_ev_overlays_cancellable(false, None);
        assert!(err1.is_err(), "R5-P1-04 blocked manifest.json.tmp must fail first attempt");
        assert!(!db.manifest().summary_dirty, "failed dirty mark must not flip in-memory manifest");
        assert!(!db.is_summary_dirty(), "failed dirty mark must not set in-memory latch prematurely");

        let err2 = db.backfill_missing_ev_overlays_cancellable(false, None);
        assert!(err2.is_err(), "R5-P1-04 same-instance retry with blocked manifest.json.tmp must STILL fail");

        fs::remove_dir_all(&blocker).unwrap();
        let added = db.backfill_missing_ev_overlays_cancellable(false, None).unwrap();
        assert!(added > 0);
        assert!(db.is_summary_dirty());
        assert!(db.manifest().summary_dirty);
    }
    {
        assert!(
            Database::open_read_only(&db_p104).unwrap().is_summary_dirty(),
            "R5-P1-04 summary_dirty=true must survive reopen"
        );
        assert!(Database::read_lightweight_summary(&db_p104).unwrap().summary_dirty);
        let db = Database::open_or_create(&db_p104).unwrap();
        assert!(!db.is_summary_dirty());
        assert!((db.get_player_summary(hero_p104).unwrap().unwrap().ev_bb_sum - 19.0909).abs() < 0.002);
    }

    // 3. R5-P1-05 + R6-P2-02: Lossless splash_fee/splash_dropped + cashout_fee>0 EV parity AND SQLite
    //    `player_summary` parity across direct import, hidden->reveal duplicate merge, rollback recomputation,
    //    and deferred backfill (BOTH store_raw_text=true & false).
    for store_raw in [true, false] {
        let tmp_p105 = TempDir::new(if store_raw { "r6_p105_raw" } else { "r6_p105_noraw" });
        let opts = pd_storage::IngestOptions { store_raw_text: store_raw };

        // Direct oracle (all 3 all-in players exposed + Cashout hand)
        let db_direct_p = tmp_p105.0.join("direct.pddb");
        let mut db_dir = Database::open_or_create(&db_direct_p).unwrap();
        let sp_direct = make_coinpoker_splash_hand("991051", "As Ah", "Ks Kh", "Qs Qh", "", "raw_sp\n".into());
        let co_direct = make_cashout_fee_positive_hand("991052", "Ah As", "Kh Ks", "raw_co\n".into());
        db_dir.ingest_hands_with_options("dir.txt", vec![sp_direct, co_direct], vec![], opts).unwrap();
        let sp_uid_d = db_dir.get_hand_by_uid(1).unwrap().unwrap();
        let co_uid_d = db_dir.get_hand_by_uid(2).unwrap().unwrap();
        assert_ne!(sp_uid_d.hand.flags & hand_flags::HAS_ALLIN_EQUITY, 0);
        assert_ne!(co_uid_d.hand.flags & hand_flags::HAS_ALLIN_EQUITY, 0);

        // Hidden -> reveal all 3 all-in seats in u2 -> reveal folded seat 4 in u3 -> rollback u3 -> deferred backfill
        let db_ov_p = tmp_p105.0.join("ov.pddb");
        let mut db_ov = Database::open_or_create(&db_ov_p).unwrap();
        let sp_hidden = make_coinpoker_splash_hand("991051", "As Ah", "", "", "", "raw_sp\n".into());
        let co_hidden = make_cashout_fee_positive_hand("991052", "Ah As", "", "raw_co\n".into());
        db_ov.ingest_hands_with_options("u1.txt", vec![sp_hidden, co_hidden], vec![], opts).unwrap();

        let watched_players: Vec<(Room, &str)> = vec![
            (Room::CoinPoker, "SplashA"),
            (Room::CoinPoker, "SplashB"),
            (Room::CoinPoker, "SplashC"),
            (Room::CoinPoker, "SplashD"),
            (Room::GGPoker, "CashoutA"),
            (Room::GGPoker, "CashoutB"),
        ];
        let pid_pairs: Vec<(&str, u64, u64)> = watched_players
            .iter()
            .map(|&(room, name)| {
                let d_pid = db_dir.resolve_player_id(room, name).unwrap().unwrap();
                let o_pid = db_ov.resolve_player_id(room, name).unwrap().unwrap();
                (name, d_pid, o_pid)
            })
            .collect();
        let pre_reveal_summaries: Vec<(u64, PlayerSummaryRecord)> = pid_pairs
            .iter()
            .map(|&(_, _, o_pid)| (o_pid, db_ov.get_player_summary(o_pid).unwrap().unwrap()))
            .collect();

        let assert_sqlite_summary_parity = |db_check: &Database, stage: &str| {
            assert!(
                !db_check.is_summary_dirty(),
                "R6-P2-02 {stage} must not leave summary dirty (store_raw={store_raw})"
            );
            for &(name, d_pid, o_pid) in &pid_pairs {
                let d_sum = db_dir.get_player_summary(d_pid).unwrap().unwrap();
                let o_sum = db_check.get_player_summary(o_pid).unwrap().unwrap();
                assert_eq!(d_sum.hands, o_sum.hands, "{stage} hands mismatch for {name}");
                assert!(
                    (d_sum.net_bb_sum - o_sum.net_bb_sum).abs() < 1e-6,
                    "{stage} net_bb_sum mismatch for {name}: {} vs {}",
                    d_sum.net_bb_sum,
                    o_sum.net_bb_sum
                );
                assert!(
                    (d_sum.ev_bb_sum - o_sum.ev_bb_sum).abs() < 1e-4,
                    "{stage} ev_bb_sum mismatch for {name}: {} vs {}",
                    d_sum.ev_bb_sum,
                    o_sum.ev_bb_sum
                );
            }
        };

        let sp_rev_3 = make_coinpoker_splash_hand("991051", "As Ah", "Ks Kh", "Qs Qh", "", "raw_sp\n".into());
        let co_rev = make_cashout_fee_positive_hand("991052", "Ah As", "Kh Ks", "raw_co\n".into());
        db_ov.ingest_hands_with_options("u2.txt", vec![sp_rev_3, co_rev], vec![], opts).unwrap();

        let sp_rev_folded = make_coinpoker_splash_hand("991051", "As Ah", "Ks Kh", "Qs Qh", "5c 6c", "raw_sp\n".into());
        db_ov.ingest_hands_with_options("u3.txt", vec![sp_rev_folded], vec![], opts).unwrap();

        let sp_uid_ov = db_ov.get_hand_by_uid(1).unwrap().unwrap();
        let co_uid_ov = db_ov.get_hand_by_uid(2).unwrap().unwrap();
        for seat_no in 1u8..=3 {
            let e_dir = sp_uid_d.players.iter().find(|p| p.seat_no == seat_no).unwrap().ev_net_units;
            let e_ov = sp_uid_ov.players.iter().find(|p| p.seat_no == seat_no).unwrap().ev_net_units;
            assert_eq!(e_dir, e_ov, "R5-P1-05 splash reveal parity (store_raw={store_raw}) seat {seat_no}");
        }
        for seat_no in 1u8..=2 {
            let e_dir = co_uid_d.players.iter().find(|p| p.seat_no == seat_no).unwrap().ev_net_units;
            let e_ov = co_uid_ov.players.iter().find(|p| p.seat_no == seat_no).unwrap().ev_net_units;
            assert_eq!(e_dir, e_ov, "R5-P1-05 cashout reveal parity (store_raw={store_raw}) seat {seat_no}");
        }
        assert_sqlite_summary_parity(&db_ov, "reveal");

        // Roll back u3 (drops 5c 6c on folded seat 4 while u2 stays alive, exercising rollback EV recomputation).
        assert!(db_ov.rollback_upload(3).unwrap());
        let sp_after_rb = db_ov.get_hand_by_uid(1).unwrap().unwrap();
        for seat_no in 1u8..=3 {
            let e_dir = sp_uid_d.players.iter().find(|p| p.seat_no == seat_no).unwrap().ev_net_units;
            let e_rb = sp_after_rb.players.iter().find(|p| p.seat_no == seat_no).unwrap().ev_net_units;
            assert_eq!(e_dir, e_rb, "R5-P1-05 splash rollback parity (store_raw={store_raw}) seat {seat_no}");
        }
        assert_sqlite_summary_parity(&db_ov, "rollback");

        // Strip ev_overlay.log, restore ALL affected players' SQLite summaries back to pre-reveal u1 base EV
        // (keeping hands count intact), trigger RW open backfill, and verify BOTH hand & SQLite summary parity!
        drop(db_ov);
        let _ = fs::remove_file(db_ov_p.join("ev_overlay.log"));
        let mut mf: serde_json::Value =
            serde_json::from_slice(&fs::read(db_ov_p.join("manifest.json")).unwrap()).unwrap();
        if let Some(obj) = mf.as_object_mut() {
            obj.remove("ev_overlay_committed_count");
            obj.insert("ev_overlay_backfill_pending".into(), serde_json::json!(true));
        }
        fs::write(db_ov_p.join("manifest.json"), serde_json::to_vec_pretty(&mf).unwrap()).unwrap();
        {
            let conn = rusqlite::Connection::open(db_ov_p.join("meta.sqlite")).unwrap();
            let _ = conn.execute("DELETE FROM db_settings WHERE key = 'ev_overlay_committed_for_gen'", []);
            for (o_pid, base_sum) in &pre_reveal_summaries {
                conn.execute(
                    "UPDATE player_summary SET net_bb_sum = ?2, ev_bb_sum = ?3 WHERE player_id = ?1",
                    rusqlite::params![*o_pid as i64, base_sum.net_bb_sum, base_sum.ev_bb_sum],
                )
                .unwrap();
            }
        }
        let db_bf = Database::open_or_create(&db_ov_p).unwrap();
        let sp_bf = db_bf.get_hand_by_uid(1).unwrap().unwrap();
        let co_bf = db_bf.get_hand_by_uid(2).unwrap().unwrap();
        for seat_no in 1u8..=3 {
            let e_dir = sp_uid_d.players.iter().find(|p| p.seat_no == seat_no).unwrap().ev_net_units;
            let e_back = sp_bf.players.iter().find(|p| p.seat_no == seat_no).unwrap().ev_net_units;
            assert_eq!(e_dir, e_back, "R5-P1-05 splash backfill parity (store_raw={store_raw}) seat {seat_no}");
        }
        for seat_no in 1u8..=2 {
            let e_dir = co_uid_d.players.iter().find(|p| p.seat_no == seat_no).unwrap().ev_net_units;
            let e_back = co_bf.players.iter().find(|p| p.seat_no == seat_no).unwrap().ev_net_units;
            assert_eq!(e_dir, e_back, "R5-P1-05 cashout backfill parity (store_raw={store_raw}) seat {seat_no}");
        }
        assert_sqlite_summary_parity(&db_bf, "backfill");
    }

    // 4. R5-P2-03: Upload A holds un-flushed chunk 2 (`manifest.summary_dirty == true`); Upload B fails
    //    before publishing any segment (`build_segment` blocker); Upload A finishes and MUST clear dirty!
    let tmp_p203 = TempDir::new("r6_p2_03");
    let db_p203 = tmp_p203.0.join("p203.pddb");
    let mut db_p2 = Database::open_or_create(&db_p203).unwrap();
    let uid_a = db_p2.begin_streaming_upload("up_a.txt", pd_storage::IngestOptions::default()).unwrap();
    let mut h1 = make_turn_allin_hand("792001", "Hero", "Ah Ad", "Villain", "Kh Kd", "1\n".into());
    h1.hand_rec.dedup_key = 792_001;
    db_p2.append_upload_chunk(uid_a, vec![h1], vec![]).unwrap();
    let mut h2 = make_turn_allin_hand("792002", "Hero", "Ah Ad", "Villain", "Kh Kd", "2\n".into());
    h2.hand_rec.dedup_key = 792_002;
    db_p2.append_upload_chunk(uid_a, vec![h2], vec![]).unwrap();
    assert!(db_p2.manifest().summary_dirty, "chunk 2 holds buffered deltas");

    let seg_blocker = db_p203
        .join("segments")
        .join(format!("seg_{:06}", db_p2.manifest().next_segment_id));
    fs::write(&seg_blocker, b"block_seg_dir").unwrap();
    let mut h_fail = make_turn_allin_hand("792003", "Hero", "Ah Ad", "Villain", "Kh Kd", "3\n".into());
    h_fail.hand_rec.dedup_key = 792_003;
    let err_b = db_p2.ingest_hands("fail_b.txt", vec![h_fail], vec![]);
    assert!(err_b.is_err(), "Upload B must fail during segment build");
    let _ = fs::remove_file(&seg_blocker);

    db_p2.finish_streaming_upload(uid_a).unwrap();
    assert!(
        !db_p2.is_summary_dirty(),
        "R5-P2-03 unrelated failed Upload B must NOT leave DB structurally dirty after Upload A finishes"
    );
    assert!(!db_p2.manifest().summary_dirty);
}

fn make_cashout_plus_jackpot_hand(
    room_hand_id: &str,
    p1_cards: &str,
    p2_cards: &str,
    raw_text: String,
) -> CanonicalHand {
    let u = UNIT_SCALE;
    let bb = 2 * u;
    let mut boards = BoardSet::EMPTY;
    let bc: Vec<Card> = ["2c", "7d", "9h", "Jc", "4s"]
        .into_iter()
        .map(|s| Card::parse(s).unwrap())
        .collect();
    boards.set_board(0, &bc);

    let raw = RawParsedHand {
        room: Room::GGPoker,
        room_hand_id: room_hand_id.to_string(),
        tournament_id: None,
        table_name: "CashoutJp".to_string(),
        game_type: GameType::Nlh,
        format: GameFormat::Cash,
        currency: Currency::Usd,
        table_max: 6,
        button_seat: 1,
        timestamp_utc: 1_765_200_002,
        sb_units: u,
        bb_units: bb,
        ante_units: 0,
        straddle_units: 0,
        buyin_cents: 0,
        bounty_pool_cents: 0,
        buyin_currency: Currency::Usd,
        buyin_known: false,
        tournament_level: 0,
        rake_units: u,
        splash_fee_units: 0,
        splash_dropped_units: 0,
        jackpot_units: u,     // $1.00 jackpot (deducted from EV pot)
        cashout_fee_units: u, // $1.00 cashout insurance fee (excluded from EV fees)
        total_pot_reported: None,
        is_rit: false,
        is_two_boards: false,
        is_bomb_pot: false,
        fixed_short_bb: false,
        seats: vec![
            RawSeat {
                seat_no: 1,
                player_name: "CjpA".to_string(),
                starting_stack: 100 * u,
                bounty: 0,
                hole_cards: HoleCards::parse_tokens(p1_cards),
                is_hero: true,
                is_sitting_out: false,
                showed_hand: !p1_cards.is_empty(),
                mucked_hand: false,
            },
            RawSeat {
                seat_no: 2,
                player_name: "CjpB".to_string(),
                starting_stack: 100 * u,
                bounty: 0,
                hole_cards: HoleCards::parse_tokens(p2_cards),
                is_hero: false,
                is_sitting_out: false,
                showed_hand: !p2_cards.is_empty(),
                mucked_hand: false,
            },
        ],
        events: vec![
            RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, u),
            RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, bb),
            RawEvent::simple(1, Street::Preflop, ActionKind::Call, u),
            RawEvent::simple(2, Street::Preflop, ActionKind::Check, 0),
            RawEvent::simple(2, Street::Flop, ActionKind::Check, 0),
            RawEvent::simple(1, Street::Flop, ActionKind::Check, 0),
            RawEvent::simple(2, Street::Turn, ActionKind::AllIn, 98 * u),
            RawEvent::simple(1, Street::Turn, ActionKind::Call, 98 * u),
            RawEvent::simple(1, Street::Showdown, ActionKind::CashOut, 197 * u),
        ],
        boards,
        raw_text,
    };
    let mut ch = canonicalize_and_verify(raw, 1, 1).unwrap();
    enrich_hand(&mut ch);
    let _ = pd_equity::compute_allin_ev_in_place(&mut ch);
    ch
}

#[test]
fn r7_p1_06_07_08_09_and_p2_01_mixed_rollback_legacy_splash_segment_ext_and_compaction_barrier() {
    // 1. R6-P1-06 + R6-P2-01: Mixed upload (new hand + EV reveal) rollback must check SQLite
    //    for BOTH missing rows (subcase A) AND under-counted hands rows (subcase B), latch persistent
    //    `player_summary_dirty = "1"` across unrelated delta commits, and clear it only on rebuild.
    for undercount_instead_of_delete in [false, true] {
        let tmp = TempDir::new(if undercount_instead_of_delete {
            "r7_p1_06_undercount"
        } else {
            "r7_p1_06_delete"
        });
        let db_p = tmp.0.join("p106.pddb");
        let h1_hid = make_turn_allin_hand("796101", "HeroMix", "Ah Ad", "VilMix", "", "h1\n".into());
        let h1_rev = make_turn_allin_hand("796101", "HeroMix", "Ah Ad", "VilMix", "Kh Kd", "h1r\n".into());
        let mut h2 = make_turn_allin_hand("796102", "HeroMix", "Qh Qd", "VilMix", "Jh Jd", "h2\n".into());
        h2.hand_rec.dedup_key = 796_102;
        let mut h3 = make_simple_utf8_cash_hand("796103", "OtherA", "OtherB", "h3\n".into());
        h3.hand_rec.dedup_key = 796_103;

        let (hero_pid, other_pid, rec2_id);
        {
            let mut db = Database::open_or_create(&db_p).unwrap();
            db.ingest_hands("u1.txt", vec![h1_hid], vec![]).unwrap();
            let rec2 = db.ingest_hands("u2.txt", vec![h1_rev, h2, h3], vec![]).unwrap();
            rec2_id = rec2.upload_id;
            hero_pid = db.resolve_player_id(Room::PokerStars, "HeroMix").unwrap().unwrap();
            other_pid = db.resolve_player_id(Room::PokerStars, "OtherA").unwrap().unwrap();
            assert_eq!(db.get_player_summary(hero_pid).unwrap().unwrap().hands, 2);
        }

        {
            let conn = rusqlite::Connection::open(db_p.join("meta.sqlite")).unwrap();
            if undercount_instead_of_delete {
                conn.execute(
                    "UPDATE player_summary SET hands = 1 WHERE player_id = ?1",
                    [hero_pid as i64],
                )
                .unwrap();
            } else {
                conn.execute(
                    "DELETE FROM player_summary WHERE player_id = ?1",
                    [hero_pid as i64],
                )
                .unwrap();
            }
        }

        {
            let mut db = Database::open_or_create(&db_p).unwrap();
            assert!(db.rollback_upload(rec2_id).unwrap());
            assert!(
                db.is_summary_dirty(),
                "R6-P1-06 mixed rollback (undercount={undercount_instead_of_delete}) must mark summary dirty"
            );
            assert_eq!(
                db.get_db_setting("player_summary_dirty").unwrap().as_deref(),
                Some("1"),
                "R6-P1-06 must persist player_summary_dirty=1 in SQLite"
            );
        }

        // R6-P2-01: Unrelated delta writes via MetaStore must NOT clear `player_summary_dirty`!
        {
            let mut meta = MetaStore::open_or_create(&db_p.join("meta.sqlite"), false).unwrap();
            let _ = meta
                .apply_player_summary_deltas_with_gen_returning_unapplied(
                    &[(
                        other_pid,
                        PlayerSummaryDelta {
                            hands: 1,
                            ..Default::default()
                        },
                    )],
                    Some(99),
                )
                .unwrap();
            assert_eq!(
                meta.get_db_setting("player_summary_dirty").unwrap().as_deref(),
                Some("1"),
                "R6-P2-01 unrelated apply_player_summary_deltas MUST NOT clear player_summary_dirty"
            );
        }

        // Reopen triggers clean rebuild and clears `player_summary_dirty` only in `replace_all_player_summaries_with_gen`.
        let db = Database::open_or_create(&db_p).unwrap();
        assert!(!db.is_summary_dirty());
        assert_eq!(db.get_db_setting("player_summary_dirty").unwrap(), None);
        let hero_sum = db.get_player_summary(hero_pid).unwrap().unwrap();
        assert_eq!(hero_sum.hands, 1);
        assert!((hero_sum.net_bb_sum - 20.0).abs() < 1e-6);
        assert!((hero_sum.ev_bb_sum - 20.0).abs() < 1e-6);
    }

    // 2. R6-P1-07: Genuine pre-extension rawless legacy DB (no raw_text, no accounting_ext.bin,
    //    no `hand_accounting_ext` SQLite table) + fail-closed ambiguous splash.
    {
        let tmp_p107 = TempDir::new("r7_p1_07");
        let noraw = pd_storage::IngestOptions { store_raw_text: false };

        let db_dir_p = tmp_p107.0.join("dir.pddb");
        let mut db_dir = Database::open_or_create(&db_dir_p).unwrap();
        let sp_dir = make_coinpoker_splash_hand("881071", "As Ah", "Ks Kh", "Qs Qh", "", String::new());
        db_dir.ingest_hands_with_options("d.txt", vec![sp_dir], vec![], noraw).unwrap();
        let exp_hand = db_dir.get_hand_by_uid(1).unwrap().unwrap();

        let db_leg_p = tmp_p107.0.join("legacy.pddb");
        {
            let mut db_leg = Database::open_or_create(&db_leg_p).unwrap();
            let sp_hid = make_coinpoker_splash_hand("881071", "As Ah", "", "", "", String::new());
            let mut sp_amb = make_coinpoker_splash_hand("881072", "As Ah", "", "", "", String::new());
            sp_amb.events[0].pot_before = 0; // Ambiguous pre-fix rawless splash without pot_before / SplashDrop
            db_leg
                .ingest_hands_with_options("u1.txt", vec![sp_hid, sp_amb], vec![], noraw)
                .unwrap();
        }
        // Strip segment accounting_ext + manifest hash so disk reflects pre-extension DB layout,
        // and confirm SQLite does NOT contain `hand_accounting_ext` table.
        let seg1 = first_seg_dir(&db_leg_p);
        let _ = fs::remove_file(seg1.join("accounting_ext.bin"));
        {
            let mut mf: serde_json::Value =
                serde_json::from_slice(&fs::read(db_leg_p.join("manifest.json")).unwrap()).unwrap();
            if let Some(bindings) = mf.get_mut("segment_bindings").and_then(|v| v.as_object_mut()) {
                for b in bindings.values_mut() {
                    if let Some(bobj) = b.as_object_mut() {
                        bobj.remove("accounting_ext_hash");
                    }
                }
            }
            fs::write(db_leg_p.join("manifest.json"), serde_json::to_vec_pretty(&mf).unwrap()).unwrap();
            let conn = rusqlite::Connection::open(db_leg_p.join("meta.sqlite")).unwrap();
            let ext_tbl_cnt: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='hand_accounting_ext'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(ext_tbl_cnt, 0, "R6-P1-08 SQLite must not create hand_accounting_ext");
        }

        // RO open succeeds cleanly on pre-extension DB.
        assert!(Database::open_read_only(&db_leg_p).is_ok());

        let mut db_leg = Database::open_or_create(&db_leg_p).unwrap();
        let pids_leg: Vec<(&str, u64)> = [
            "SplashA", "SplashB", "SplashC", "SplashD",
        ]
        .into_iter()
        .map(|name| (name, db_leg.resolve_player_id(Room::CoinPoker, name).unwrap().unwrap()))
        .collect();
        let pre_rev_leg: Vec<(u64, PlayerSummaryRecord)> = pids_leg
            .iter()
            .map(|&(_, pid)| (pid, db_leg.get_player_summary(pid).unwrap().unwrap()))
            .collect();

        let sp_rev3 = make_coinpoker_splash_hand("881071", "As Ah", "Ks Kh", "Qs Qh", "", String::new());
        let mut sp_amb_rev3 = make_coinpoker_splash_hand("881072", "As Ah", "Ks Kh", "Qs Qh", "", String::new());
        sp_amb_rev3.hand_rec.splash_units = 0; // Do not supply trusted fallback_accounting on reveal -> force legacy reconstruction path!
        db_leg
            .ingest_hands_with_options("u2.txt", vec![sp_rev3, sp_amb_rev3], vec![], noraw)
            .unwrap();
        let sp_rev4 = make_coinpoker_splash_hand("881071", "As Ah", "Ks Kh", "Qs Qh", "5c 6c", String::new());
        let u3 = db_leg.ingest_hands_with_options("u3.txt", vec![sp_rev4], vec![], noraw).unwrap();

        let h1_rev = db_leg.get_hand_by_uid(1).unwrap().unwrap();
        for seat_no in 1u8..=3 {
            assert_eq!(
                exp_hand.players.iter().find(|p| p.seat_no == seat_no).unwrap().ev_net_units,
                h1_rev.players.iter().find(|p| p.seat_no == seat_no).unwrap().ev_net_units,
                "R6-P1-07 reveal parity seat {seat_no}"
            );
        }
        // Ambiguous legacy hand must fail closed: no HAS_ALLIN_EQUITY, sets ALLIN_EV_CONFLICTING_POT, ev_net == net.
        let h2_amb = db_leg.get_hand_by_uid(2).unwrap().unwrap();
        assert_eq!(h2_amb.hand.flags & hand_flags::HAS_ALLIN_EQUITY, 0);
        assert_ne!(h2_amb.hand.flags & hand_flags::ALLIN_EV_CONFLICTING_POT, 0);
        for p in &h2_amb.players {
            assert_eq!(p.ev_net_units, p.net_units);
        }

        // Rollback preserves parity on h1 + exact SQLite summary state.
        assert!(db_leg.rollback_upload(u3.upload_id).unwrap());
        let h1_rb = db_leg.get_hand_by_uid(1).unwrap().unwrap();
        for seat_no in 1u8..=3 {
            assert_eq!(
                exp_hand.players.iter().find(|p| p.seat_no == seat_no).unwrap().ev_net_units,
                h1_rb.players.iter().find(|p| p.seat_no == seat_no).unwrap().ev_net_units,
                "R6-P1-07 rollback parity seat {seat_no}"
            );
        }
        assert!(!db_leg.is_summary_dirty());
        let post_rb_leg: Vec<(&str, PlayerSummaryRecord)> = pids_leg
            .iter()
            .map(|&(name, pid)| (name, db_leg.get_player_summary(pid).unwrap().unwrap()))
            .collect();

        // Deferred backfill parity + SQLite player_summary parity (R7-P2-01).
        drop(db_leg);
        let _ = fs::remove_file(db_leg_p.join("ev_overlay.log"));
        let mut mf: serde_json::Value =
            serde_json::from_slice(&fs::read(db_leg_p.join("manifest.json")).unwrap()).unwrap();
        if let Some(obj) = mf.as_object_mut() {
            obj.remove("ev_overlay_committed_count");
            obj.insert("ev_overlay_backfill_pending".into(), serde_json::json!(true));
        }
        fs::write(db_leg_p.join("manifest.json"), serde_json::to_vec_pretty(&mf).unwrap()).unwrap();
        {
            let conn = rusqlite::Connection::open(db_leg_p.join("meta.sqlite")).unwrap();
            let _ = conn.execute("DELETE FROM db_settings WHERE key = 'ev_overlay_committed_for_gen'", []);
            for (pid, base_sum) in &pre_rev_leg {
                conn.execute(
                    "UPDATE player_summary SET net_bb_sum = ?2, ev_bb_sum = ?3 WHERE player_id = ?1",
                    rusqlite::params![*pid as i64, base_sum.net_bb_sum, base_sum.ev_bb_sum],
                )
                .unwrap();
            }
        }
        let db_bf = Database::open_or_create(&db_leg_p).unwrap();
        assert!(!db_bf.is_summary_dirty(), "R7-P2-01 backfill must keep summary clean");
        for (name, exp_sum) in &post_rb_leg {
            let got = db_bf.get_player_summary(exp_sum.player_id).unwrap().unwrap();
            assert_eq!(got.hands, exp_sum.hands, "R7-P2-01 hands parity {name}");
            assert!((got.net_bb_sum - exp_sum.net_bb_sum).abs() < 1e-6, "R7-P2-01 net parity {name}");
            assert!((got.ev_bb_sum - exp_sum.ev_bb_sum).abs() < 1e-4, "R7-P2-01 ev parity {name}: {} vs {}", got.ev_bb_sum, exp_sum.ev_bb_sum);
        }
        let h1_bf = db_bf.get_hand_by_uid(1).unwrap().unwrap();
        for seat_no in 1u8..=3 {
            assert_eq!(
                exp_hand.players.iter().find(|p| p.seat_no == seat_no).unwrap().ev_net_units,
                h1_bf.players.iter().find(|p| p.seat_no == seat_no).unwrap().ev_net_units,
                "R6-P1-07 backfill parity seat {seat_no}"
            );
        }
        let h2_bf = db_bf.get_hand_by_uid(2).unwrap().unwrap();
        assert_eq!(h2_bf.hand.flags & hand_flags::HAS_ALLIN_EQUITY, 0);
        assert_ne!(h2_bf.hand.flags & hand_flags::ALLIN_EV_CONFLICTING_POT, 0);
        for p in &h2_bf.players {
            assert_eq!(p.ev_net_units, p.net_units);
        }
    }

    // 3. R6-P1-08: Segment-atomic `accounting_ext.bin`, compaction carry-forward, tamper/rogue fail-closed.
    {
        let tmp_p108 = TempDir::new("r7_p1_08");
        let noraw = pd_storage::IngestOptions { store_raw_text: false };

        let db_dir_p = tmp_p108.0.join("dir.pddb");
        let mut db_dir = Database::open_or_create(&db_dir_p).unwrap();
        let cjp_dir = make_cashout_plus_jackpot_hand("881081", "Ah As", "Kh Ks", String::new());
        db_dir.ingest_hands_with_options("d.txt", vec![cjp_dir], vec![], noraw).unwrap();
        let exp_hand = db_dir.get_hand_by_uid(1).unwrap().unwrap();

        let db_ext_p = tmp_p108.0.join("ext.pddb");
        let (pre_rev_ext, exp_rev_ext);
        {
            let mut db_ext = Database::open_or_create(&db_ext_p).unwrap();
            let cjp_hid = make_cashout_plus_jackpot_hand("881081", "Ah As", "", String::new());
            db_ext.ingest_hands_with_options("u1.txt", vec![cjp_hid], vec![], noraw).unwrap();
            let pids_ext: Vec<(&str, u64)> = ["CjpA", "CjpB"]
                .into_iter()
                .map(|n| (n, db_ext.resolve_player_id(Room::GGPoker, n).unwrap().unwrap()))
                .collect();
            pre_rev_ext = pids_ext
                .iter()
                .map(|&(_, pid)| (pid, db_ext.get_player_summary(pid).unwrap().unwrap()))
                .collect::<Vec<_>>();
            let seg1 = first_seg_dir(&db_ext_p);
            assert!(seg1.join("accounting_ext.bin").is_file());
            let ext_hash = &db_ext.manifest().segment_bindings.get(&1).unwrap().accounting_ext_hash;
            assert!(!ext_hash.is_empty());

            // Compact segments -> must carry forward `accounting_ext.bin` + manifest `accounting_ext_hash`.
            db_ext.compact_segments().unwrap();
            let seg_cmp_id = db_ext.manifest().active_segments[0];
            let seg_cmp = db_ext.segment_by_id(seg_cmp_id).unwrap().dir().to_path_buf();
            assert!(seg_cmp.join("accounting_ext.bin").is_file());
            assert!(
                !db_ext
                    .manifest()
                    .segment_bindings
                    .get(&seg_cmp_id)
                    .unwrap()
                    .accounting_ext_hash
                    .is_empty()
            );

            // Reveal + SQLite summary parity after compaction.
            let cjp_rev = make_cashout_plus_jackpot_hand("881081", "Ah As", "Kh Ks", String::new());
            db_ext.ingest_hands_with_options("u2.txt", vec![cjp_rev], vec![], noraw).unwrap();
            let rev = db_ext.get_hand_by_uid(1).unwrap().unwrap();
            for s in 1u8..=2 {
                assert_eq!(
                    exp_hand.players.iter().find(|p| p.seat_no == s).unwrap().ev_net_units,
                    rev.players.iter().find(|p| p.seat_no == s).unwrap().ev_net_units
                );
            }
            assert!(!db_ext.is_summary_dirty());
            exp_rev_ext = pids_ext
                .iter()
                .map(|&(name, pid)| (name, db_ext.get_player_summary(pid).unwrap().unwrap()))
                .collect::<Vec<_>>();
            for (name, got) in &exp_rev_ext {
                let d_pid = db_dir.resolve_player_id(Room::GGPoker, name).unwrap().unwrap();
                let d_sum = db_dir.get_player_summary(d_pid).unwrap().unwrap();
                assert!((got.ev_bb_sum - d_sum.ev_bb_sum).abs() < 1e-4, "R7-P2-01 direct vs reveal {name}");
            }
        }
        // Deferred backfill parity + SQLite player_summary parity (R7-P2-01).
        let _ = fs::remove_file(db_ext_p.join("ev_overlay.log"));
        let mut mf: serde_json::Value =
            serde_json::from_slice(&fs::read(db_ext_p.join("manifest.json")).unwrap()).unwrap();
        if let Some(obj) = mf.as_object_mut() {
            obj.remove("ev_overlay_committed_count");
            obj.insert("ev_overlay_backfill_pending".into(), serde_json::json!(true));
        }
        fs::write(db_ext_p.join("manifest.json"), serde_json::to_vec_pretty(&mf).unwrap()).unwrap();
        {
            let conn = rusqlite::Connection::open(db_ext_p.join("meta.sqlite")).unwrap();
            let _ = conn.execute("DELETE FROM db_settings WHERE key = 'ev_overlay_committed_for_gen'", []);
            for (pid, base_sum) in &pre_rev_ext {
                conn.execute(
                    "UPDATE player_summary SET net_bb_sum = ?2, ev_bb_sum = ?3 WHERE player_id = ?1",
                    rusqlite::params![*pid as i64, base_sum.net_bb_sum, base_sum.ev_bb_sum],
                )
                .unwrap();
            }
        }
        let db_bf = Database::open_or_create(&db_ext_p).unwrap();
        assert!(!db_bf.is_summary_dirty(), "R7-P2-01 ext backfill must keep summary clean");
        for (name, exp_sum) in &exp_rev_ext {
            let got = db_bf.get_player_summary(exp_sum.player_id).unwrap().unwrap();
            assert_eq!(got.hands, exp_sum.hands, "R7-P2-01 ext hands parity {name}");
            assert!((got.net_bb_sum - exp_sum.net_bb_sum).abs() < 1e-6, "R7-P2-01 ext net parity {name}");
            assert!((got.ev_bb_sum - exp_sum.ev_bb_sum).abs() < 1e-4, "R7-P2-01 ext ev parity {name}");
        }
        let bf_h = db_bf.get_hand_by_uid(1).unwrap().unwrap();
        for s in 1u8..=2 {
            assert_eq!(
                exp_hand.players.iter().find(|p| p.seat_no == s).unwrap().ev_net_units,
                bf_h.players.iter().find(|p| p.seat_no == s).unwrap().ev_net_units
            );
        }
        drop(db_bf);

        // Deleted or corrupted `accounting_ext.bin` fails closed with StorageError::Corrupt.
        let seg_c = first_seg_dir(&db_ext_p);
        let acct_bytes = fs::read(seg_c.join("accounting_ext.bin")).unwrap();
        let mut bad_bytes = acct_bytes.clone();
        bad_bytes[16] ^= 0x55;
        fs::write(seg_c.join("accounting_ext.bin"), &bad_bytes).unwrap();
        assert!(matches!(Database::open_read_only(&db_ext_p), Err(StorageError::Corrupt { .. })));
        assert!(matches!(Database::open_or_create(&db_ext_p), Err(StorageError::Corrupt { .. })));
        fs::remove_file(seg_c.join("accounting_ext.bin")).unwrap();
        assert!(matches!(Database::open_read_only(&db_ext_p), Err(StorageError::Corrupt { .. })));
        assert!(matches!(Database::open_or_create(&db_ext_p), Err(StorageError::Corrupt { .. })));

        // Unexpected rogue `accounting_ext.bin` on a normal segment with empty manifest `accounting_ext_hash` fails closed.
        let db_normal_p = tmp_p108.0.join("normal.pddb");
        {
            let mut db_norm = Database::open_or_create(&db_normal_p).unwrap();
            let norm_h = make_turn_allin_hand("881089", "NormA", "Ah Ad", "NormB", "Kh Kd", String::new());
            db_norm.ingest_hands_with_options("n.txt", vec![norm_h], vec![], noraw).unwrap();
            assert!(
                db_norm
                    .manifest()
                    .segment_bindings
                    .get(&1)
                    .unwrap()
                    .accounting_ext_hash
                    .is_empty()
            );
        }
        let seg_clean = first_seg_dir(&db_normal_p);
        assert!(!seg_clean.join("accounting_ext.bin").exists());
        fs::write(seg_clean.join("accounting_ext.bin"), &acct_bytes).unwrap();
        assert!(matches!(Database::open_read_only(&db_normal_p), Err(StorageError::Corrupt { .. })));
        assert!(matches!(Database::open_or_create(&db_normal_p), Err(StorageError::Corrupt { .. })));
    }

    // 4. R6-P1-09: Live compaction recovery barrier + recover_pending_compaction + RW reopen recovery.
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        const FILE_SHARE_READ_ONLY: u32 = 1;

        for recover_via_reopen in [false, true] {
            let tmp_p109 = TempDir::new(if recover_via_reopen {
                "r7_p1_09_reopen"
            } else {
                "r7_p1_09_live"
            });
            let db_p = tmp_p109.0.join("p109.pddb");
            let mut db = Database::open_or_create(&db_p).unwrap();
            let h1 = make_turn_allin_hand("881091", "HeroC", "Ah Ad", "VilC", "", "c1\n".into());
            let mut h2 = make_turn_allin_hand("881092", "HeroC", "Ah Ad", "VilC", "", "c2\n".into());
            h2.hand_rec.dedup_key = 881_092;
            let h1_rev = make_turn_allin_hand("881091", "HeroC", "Ah Ad", "VilC", "Kh Kd", "c1r\n".into());
            let u1 = db.ingest_hands("c1.txt", vec![h1], vec![]).unwrap();
            let u2 = db.ingest_hands("c2.txt", vec![h2], vec![]).unwrap();
            let _u3 = db.ingest_hands("c3.txt", vec![h1_rev], vec![]).unwrap();
            let _ = u1;
            // Roll back upload 2 while keeping u1 + reveal u3 alive so compaction promotes
            // non-empty `dedup.idx.tmp`, `dedup_masks.bin.tmp`, `card_overlay.log.tmp`, and `ev_overlay.log.tmp`!
            assert!(db.rollback_upload(u2.upload_id).unwrap());

            // Hold `dedup.idx` open WITHOUT FILE_SHARE_DELETE so Phase 2 writes manifest (`compaction_dedup_pending=true`),
            // Phase 3 rename fails, and live `Database` + disk are left in interrupted compaction state!
            let lock_file = OpenOptions::new()
                .read(true)
                .share_mode(FILE_SHARE_READ_ONLY)
                .open(db_p.join("dedup.idx"))
                .unwrap();
            let cmp_err = db.compact_segments();
            drop(lock_file);
            assert!(cmp_err.is_err(), "locked dedup.idx must fail Phase 3 rename");
            assert!(db.has_compaction_dedup_pending());
            assert!(db_p.join("dedup.idx.tmp").exists());

            if !recover_via_reopen {
                let mf_before = fs::read(db_p.join("manifest.json")).unwrap();
                let mut h_new = make_turn_allin_hand("881093", "HeroC", "Ah Ad", "VilC", "", "c3\n".into());
                h_new.hand_rec.dedup_key = 881_093;
                assert!(matches!(
                    db.ingest_hands("blocked.txt", vec![h_new], vec![]),
                    Err(StorageError::Busy(_))
                ));
                assert!(matches!(
                    db.begin_streaming_upload("blocked_s.txt", pd_storage::IngestOptions::default()),
                    Err(StorageError::Busy(_))
                ));
                assert!(matches!(db.rollback_upload(3), Err(StorageError::Busy(_))));
                assert!(matches!(
                    db.backfill_missing_ev_overlays_cancellable(false, None),
                    Err(StorageError::Busy(_))
                ));
                assert_eq!(mf_before, fs::read(db_p.join("manifest.json")).unwrap());

                assert!(db.recover_pending_compaction().unwrap());
                assert!(!db.has_compaction_dedup_pending());
                assert!(!db_p.join("dedup.idx.tmp").exists());

                let mut h_ok = make_turn_allin_hand("881094", "HeroC", "Ah Ad", "VilC", "", "c4\n".into());
                h_ok.hand_rec.dedup_key = 881_094;
                db.ingest_hands("ok.txt", vec![h_ok], vec![]).unwrap();
                assert_eq!(db.fast_live_hand_count(), 2);
            } else {
                drop(db);
                // Reopen RO must fail closed while compaction is pending recovery.
                assert!(Database::open_read_only(&db_p).is_err());
                let db_healed = Database::open_or_create(&db_p).unwrap();
                assert!(!db_healed.has_compaction_dedup_pending());
                assert!(!db_p.join("dedup.idx.tmp").exists());
                let gen_ev = db_healed.get_db_setting("ev_overlay_committed_for_gen").unwrap();
                assert!(
                    gen_ev
                        .as_deref()
                        .is_some_and(|s| s.starts_with(&format!("{}:", db_healed.manifest_generation()))),
                    "open recovery must sync ev_overlay_committed_for_gen, got {gen_ev:?}"
                );
            }
        }
    }
}

fn make_declared_net_4way_hand(
    room_hand_id: &str,
    deep_a_cards: &str,
    short_cards: &str,
    deep_b_cards: &str,
    raw_text: String,
) -> CanonicalHand {
    let u = UNIT_SCALE;
    let mut boards = BoardSet::EMPTY;
    let bc: Vec<Card> = ["2c", "7d", "9h", "Js", "4s"]
        .into_iter()
        .map(|s| Card::parse(s).unwrap())
        .collect();
    boards.set_board(0, &bc);
    let raw = RawParsedHand {
        room: Room::PokerStars,
        room_hand_id: room_hand_id.to_string(),
        tournament_id: None,
        table_name: "DeclNetStorage".to_string(),
        game_type: GameType::Nlh,
        format: GameFormat::Cash,
        currency: Currency::Usd,
        table_max: 6,
        button_seat: 3,
        timestamp_utc: 1_765_300_001,
        sb_units: 50 * u,
        bb_units: 100 * u,
        ante_units: 0,
        straddle_units: 0,
        buyin_cents: 0,
        bounty_pool_cents: 0,
        buyin_currency: Currency::Usd,
        buyin_known: false,
        tournament_level: 0,
        rake_units: 10 * u,
        splash_fee_units: 0,
        splash_dropped_units: 0,
        jackpot_units: 0,
        cashout_fee_units: 0,
        total_pot_reported: Some(700 * u),
        is_rit: false,
        is_two_boards: false,
        is_bomb_pot: false,
        fixed_short_bb: false,
        seats: vec![
            RawSeat {
                seat_no: 1,
                player_name: "DeclDead".to_string(),
                starting_stack: 500 * u,
                bounty: 0,
                hole_cards: HoleCards::EMPTY,
                is_hero: false,
                is_sitting_out: false,
                showed_hand: false,
                mucked_hand: false,
            },
            RawSeat {
                seat_no: 2,
                player_name: "DeclDeepA".to_string(),
                starting_stack: 250 * u,
                bounty: 0,
                hole_cards: HoleCards::parse_tokens(deep_a_cards),
                is_hero: false,
                is_sitting_out: false,
                showed_hand: !deep_a_cards.is_empty(),
                mucked_hand: false,
            },
            RawSeat {
                seat_no: 3,
                player_name: "DeclShort".to_string(),
                starting_stack: 100 * u,
                bounty: 0,
                hole_cards: HoleCards::parse_tokens(short_cards),
                is_hero: true,
                is_sitting_out: false,
                showed_hand: !short_cards.is_empty(),
                mucked_hand: false,
            },
            RawSeat {
                seat_no: 4,
                player_name: "DeclDeepB".to_string(),
                starting_stack: 250 * u,
                bounty: 0,
                hole_cards: HoleCards::parse_tokens(deep_b_cards),
                is_hero: false,
                is_sitting_out: false,
                showed_hand: !deep_b_cards.is_empty(),
                mucked_hand: false,
            },
        ],
        events: vec![
            RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, 50 * u),
            RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, 100 * u),
            RawEvent {
                actor_seat: 3,
                street: Street::Preflop,
                action: ActionKind::AllIn,
                amount: 100 * u,
                is_raise_to: false,
                is_allin_marked: true,
                board_idx: 0,
                time_ms: 0,
                synthesized: false,
            },
            RawEvent::simple(4, Street::Preflop, ActionKind::Call, 100 * u),
            RawEvent::simple(1, Street::Preflop, ActionKind::Call, 50 * u),
            RawEvent::simple(2, Street::Preflop, ActionKind::Check, 0),
            RawEvent::simple(1, Street::Flop, ActionKind::Check, 0),
            RawEvent {
                actor_seat: 2,
                street: Street::Flop,
                action: ActionKind::AllIn,
                amount: 150 * u,
                is_raise_to: false,
                is_allin_marked: true,
                board_idx: 0,
                time_ms: 0,
                synthesized: false,
            },
            RawEvent::simple(4, Street::Flop, ActionKind::Call, 150 * u),
            RawEvent::simple(1, Street::Flop, ActionKind::Fold, 0),
            RawEvent::simple(3, Street::Showdown, ActionKind::Collect, 392 * u),
            RawEvent::simple(2, Street::Showdown, ActionKind::Collect, 298 * u),
        ],
        boards,
        raw_text,
    };
    let mut ch = canonicalize_and_verify(raw, 1, 1).unwrap();
    enrich_hand(&mut ch);
    let _ = pd_equity::compute_allin_ev_in_place(&mut ch);
    ch
}

fn assert_summary_record_eq(
    expected: &PlayerSummaryRecord,
    actual: &PlayerSummaryRecord,
    label: &str,
) {
    assert_eq!(actual.hands, expected.hands, "{label}: hands mismatch");
    assert_eq!(actual.vpip_opps, expected.vpip_opps, "{label}: vpip_opps mismatch");
    assert_eq!(actual.vpip_count, expected.vpip_count, "{label}: vpip_count mismatch");
    assert_eq!(actual.pfr_count, expected.pfr_count, "{label}: pfr_count mismatch");
    assert_eq!(actual.three_bet_opps, expected.three_bet_opps, "{label}: three_bet_opps mismatch");
    assert_eq!(actual.three_bet_count, expected.three_bet_count, "{label}: three_bet_count mismatch");
    assert_eq!(actual.saw_flop_count, expected.saw_flop_count, "{label}: saw_flop_count mismatch");
    assert_eq!(actual.wtsd_count, expected.wtsd_count, "{label}: wtsd_count mismatch");
    assert_eq!(actual.wwsf_count, expected.wwsf_count, "{label}: wwsf_count mismatch");
    assert_eq!(actual.won_sd_count, expected.won_sd_count, "{label}: won_sd_count mismatch");
    assert!(
        (actual.net_bb_sum - expected.net_bb_sum).abs() < 1e-6,
        "{label}: net_bb_sum mismatch (actual={}, expected={})",
        actual.net_bb_sum,
        expected.net_bb_sum
    );
    assert!(
        (actual.ev_bb_sum - expected.ev_bb_sum).abs() < 1e-6,
        "{label}: ev_bb_sum mismatch (actual={}, expected={})",
        actual.ev_bb_sum,
        expected.ev_bb_sum
    );
}

fn restore_player_summary_row(
    conn: &rusqlite::Connection,
    player_id: u64,
    rec: &PlayerSummaryRecord,
) {
    conn.execute(
        "UPDATE player_summary SET
            hands = ?2, vpip_opps = ?3, vpip_count = ?4, pfr_count = ?5,
            three_bet_opps = ?6, three_bet_count = ?7, saw_flop_count = ?8,
            wtsd_count = ?9, wwsf_count = ?10, won_sd_count = ?11,
            net_bb_sum = ?12, ev_bb_sum = ?13
         WHERE player_id = ?1",
        rusqlite::params![
            player_id as i64,
            rec.hands as i64,
            rec.vpip_opps as i64,
            rec.vpip_count as i64,
            rec.pfr_count as i64,
            rec.three_bet_opps as i64,
            rec.three_bet_count as i64,
            rec.saw_flop_count as i64,
            rec.wtsd_count as i64,
            rec.wwsf_count as i64,
            rec.won_sd_count as i64,
            rec.net_bb_sum,
            rec.ev_bb_sum,
        ],
    )
    .unwrap();
}

fn make_coinpoker_outside_splash_hand(
    room_hand_id: &str,
    s1_cards: &str,
    s2_cards: &str,
    s3_cards: &str,
    splash_dropped_override: i64,
    splash_fee_override: i64,
    raw_text: String,
) -> CanonicalHand {
    let u = UNIT_SCALE;
    let bb = 2 * u;
    let mut boards = BoardSet::EMPTY;
    let bc: Vec<Card> = ["2c", "7d", "9h", "Js", "4s"]
        .into_iter()
        .map(|s| Card::parse(s).unwrap())
        .collect();
    boards.set_board(0, &bc);
    // Two-layer $300 main / $200 side pot ($500 gross), $5.00 rake, $0.20 splash fee,
    // plus visible $20.00 ActionKind::SplashDrop outside collected (`splash_dropped_units == 0`).
    // Exact net layers: main $296.88 (2_968_800), side $197.92 (1_979_200), total $494.80 (`UNIT_SCALE = 10_000` per $1).
    let raw = RawParsedHand {
        room: Room::CoinPoker,
        room_hand_id: room_hand_id.to_string(),
        tournament_id: None,
        table_name: "CoinOutSplash".to_string(),
        game_type: GameType::Nlh,
        format: GameFormat::Cash,
        currency: Currency::Usdt,
        table_max: 6,
        button_seat: 3,
        timestamp_utc: 1_765_300_101,
        sb_units: u,
        bb_units: bb,
        ante_units: 0,
        straddle_units: 0,
        buyin_cents: 0,
        bounty_pool_cents: 0,
        buyin_currency: Currency::Usdt,
        buyin_known: false,
        tournament_level: 0,
        rake_units: 5 * u,
        splash_fee_units: splash_fee_override,
        splash_dropped_units: splash_dropped_override,
        jackpot_units: 0,
        cashout_fee_units: 0,
        total_pot_reported: Some(500 * u),
        is_rit: false,
        is_two_boards: false,
        is_bomb_pot: false,
        fixed_short_bb: false,
        seats: vec![
            RawSeat {
                seat_no: 1,
                player_name: "OutSpShort".to_string(),
                starting_stack: 100 * u,
                bounty: 0,
                hole_cards: HoleCards::parse_tokens(s1_cards),
                is_hero: true,
                is_sitting_out: false,
                showed_hand: !s1_cards.is_empty(),
                mucked_hand: false,
            },
            RawSeat {
                seat_no: 2,
                player_name: "OutSpDeepA".to_string(),
                starting_stack: 200 * u,
                bounty: 0,
                hole_cards: HoleCards::parse_tokens(s2_cards),
                is_hero: false,
                is_sitting_out: false,
                showed_hand: !s2_cards.is_empty(),
                mucked_hand: false,
            },
            RawSeat {
                seat_no: 3,
                player_name: "OutSpDeepB".to_string(),
                starting_stack: 200 * u,
                bounty: 0,
                hole_cards: HoleCards::parse_tokens(s3_cards),
                is_hero: false,
                is_sitting_out: false,
                showed_hand: !s3_cards.is_empty(),
                mucked_hand: false,
            },
        ],
        events: vec![
            RawEvent::simple(0, Street::Preflop, ActionKind::SplashDrop, 20 * u),
            RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, u),
            RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, bb),
            RawEvent::simple(3, Street::Preflop, ActionKind::Raise, 100 * u),
            RawEvent::simple(1, Street::Preflop, ActionKind::AllIn, 99 * u),
            RawEvent::simple(2, Street::Preflop, ActionKind::Call, 98 * u),
            RawEvent::simple(2, Street::Flop, ActionKind::AllIn, 100 * u),
            RawEvent::simple(3, Street::Flop, ActionKind::Call, 100 * u),
            RawEvent::simple(1, Street::Showdown, ActionKind::Collect, 2_968_800),
            RawEvent::simple(2, Street::Showdown, ActionKind::Collect, 1_979_200),
        ],
        boards,
        raw_text,
    };
    let mut ch = canonicalize_and_verify(raw, 1, 1).unwrap();
    enrich_hand(&mut ch);
    let _ = pd_equity::compute_allin_ev_in_place(&mut ch);
    ch
}

#[test]
fn r8_p1_04_to_12_and_p2_02_03_full_coverage() {
    use pd_model::QuarantineReason;

    // 1. R7-P1-04: Raw & rawless declared net layers (`392/298`) across ingest, reveal, rollback, compaction, backfill + v2 tamper.
    for store_raw in [true, false] {
        let tmp = TempDir::new(if store_raw { "r8_p104_raw" } else { "r8_p104_noraw" });
        let opts = pd_storage::IngestOptions { store_raw_text: store_raw };
        let summary = "*** SUMMARY ***\nTotal pot $700.00 | Main pot $392.00 | Side pot $298.00 | Rake $10.00\n";

        let prep_hand = |id: &str, a: &str, s: &str, b: &str| {
            let mut h = make_declared_net_4way_hand(id, a, s, b, summary.to_string());
            if !store_raw {
                h.raw_text.clear();
            }
            h
        };

        let db_dir_p = tmp.0.join("dir.pddb");
        let mut db_dir = Database::open_or_create(&db_dir_p).unwrap();
        db_dir
            .ingest_hands_with_options("d.txt", vec![prep_hand("882041", "Kh Kd", "As Ac", "Qh Qd")], vec![], opts)
            .unwrap();
        let exp_h = db_dir.get_hand_by_uid(1).unwrap().unwrap();
        let exp_short_ev = exp_h.players[2].ev_net_units;

        // Control proportional fallback (no declared_net_layers) must strictly differ!
        let mut h_prop = make_declared_net_4way_hand("882041", "Kh Kd", "As Ac", "Qh Qd", String::new());
        assert_ne!(h_prop.players[2].rec.ev_net_units, exp_short_ev);
        let _ = &mut h_prop;

        let db_p = tmp.0.join("decl.pddb");
        let decl_names = ["DeclDead", "DeclDeepA", "DeclShort", "DeclDeepB"];
        let mut pre_rev_rows: Vec<(u64, PlayerSummaryRecord)> = Vec::new();
        {
            let mut db = Database::open_or_create(&db_p).unwrap();
            db.ingest_hands_with_options(
                "u1.txt",
                vec![prep_hand("882041", "", "As Ac", "")],
                vec![],
                opts,
            )
            .unwrap();
            for name in decl_names {
                let pid = db.resolve_player_id(Room::PokerStars, name).unwrap().unwrap();
                let rec = db.get_player_summary(pid).unwrap().unwrap();
                pre_rev_rows.push((pid, rec));
            }
            if !store_raw {
                let seg1 = first_seg_dir(&db_p);
                assert!(seg1.join("accounting_ext.bin").is_file(), "rawless declared_net_layers must write v2 accounting_ext.bin");
            }

            // Duplicate reveal
            db.ingest_hands_with_options(
                "u2.txt",
                vec![prep_hand("882041", "Kh Kd", "As Ac", "Qh Qd")],
                vec![],
                opts,
            )
            .unwrap();
            assert_eq!(db.get_hand_by_uid(1).unwrap().unwrap().players[2].ev_net_units, exp_short_ev);

            // Second upload + rollback + compaction
            let mut extra = prep_hand("882042", "Kc Ks", "Ah Ad", "Qc Qd");
            extra.hand_rec.dedup_key = 882_042;
            let u3 = db.ingest_hands_with_options("u3.txt", vec![extra], vec![], opts).unwrap();
            assert!(db.rollback_upload(u3.upload_id).unwrap());
            db.compact_segments().unwrap();
            assert_eq!(db.get_hand_by_uid(1).unwrap().unwrap().players[2].ev_net_units, exp_short_ev);
        }

        // Backfill after compaction preserves exact 392/298 EV & FULL 12-field SQLite parity across ALL 4 players!
        let _ = fs::remove_file(db_p.join("ev_overlay.log"));
        let mut mf: serde_json::Value =
            serde_json::from_slice(&fs::read(db_p.join("manifest.json")).unwrap()).unwrap();
        if let Some(obj) = mf.as_object_mut() {
            obj.remove("ev_overlay_committed_count");
            obj.insert("ev_overlay_backfill_pending".into(), serde_json::json!(true));
        }
        fs::write(db_p.join("manifest.json"), serde_json::to_vec_pretty(&mf).unwrap()).unwrap();
        {
            let conn = rusqlite::Connection::open(db_p.join("meta.sqlite")).unwrap();
            let _ = conn.execute("DELETE FROM db_settings WHERE key = 'ev_overlay_committed_for_gen'", []);
            for (pid, rec) in &pre_rev_rows {
                restore_player_summary_row(&conn, *pid, rec);
            }
        }
        let db_bf = Database::open_or_create(&db_p).unwrap();
        assert_eq!(db_bf.get_hand_by_uid(1).unwrap().unwrap().players[2].ev_net_units, exp_short_ev);
        for name in decl_names {
            let d_pid = db_dir.resolve_player_id(Room::PokerStars, name).unwrap().unwrap();
            let bf_pid = db_bf.resolve_player_id(Room::PokerStars, name).unwrap().unwrap();
            let d_sum = db_dir.get_player_summary(d_pid).unwrap().unwrap();
            let bf_sum = db_bf.get_player_summary(bf_pid).unwrap().unwrap();
            assert_summary_record_eq(&d_sum, &bf_sum, name);
        }
        drop(db_bf);

        if !store_raw {
            let seg = first_seg_dir(&db_p);
            let mut ext_b = fs::read(seg.join("accounting_ext.bin")).unwrap();
            let last = ext_b.len() - 1;
            ext_b[last] ^= 0x42;
            fs::write(seg.join("accounting_ext.bin"), &ext_b).unwrap();
            assert!(matches!(Database::open_read_only(&db_p), Err(StorageError::Corrupt { .. })));
            assert!(matches!(Database::open_or_create(&db_p), Err(StorageError::Corrupt { .. })));
        }
    }

    // 2. R7-P1-05: Mixed positive ingest checks existing SQLite `player_summary.hands >= min_hands`
    //    BEFORE inserting newly ingested hands in the same chunk (both nonzero AND cancelling 0-sum EV).
    for zero_sum_ev in [false, true] {
        let tmp = TempDir::new(if zero_sum_ev { "r8_p105_zerosum" } else { "r8_p105_nonzero" });
        let db_p = tmp.0.join("p105.pddb");
        let h1_hid = make_turn_allin_hand("882051", "HeroP5", "Ah Ad", "VilP5", "", "h1\n".into());
        let h1_rev = make_turn_allin_hand("882051", "HeroP5", "Ah Ad", "VilP5", "Kh Kd", "h1r\n".into());
        // Swap HeroP5/VilP5 in h2 so HeroP5 receives the exact opposite EV reveal delta (-0.9091 vs +0.9091 -> net 0.0)!
        let mut h2_hid = make_turn_allin_hand("882052", "VilP5", "Ah Ad", "HeroP5", "", "h2\n".into());
        h2_hid.hand_rec.dedup_key = 882_052;
        let mut h2_rev = make_turn_allin_hand("882052", "VilP5", "Ah Ad", "HeroP5", "Kh Kd", "h2r\n".into());
        h2_rev.hand_rec.dedup_key = 882_052;
        let mut h_new = make_simple_utf8_cash_hand("882053", "HeroP5", "VilP5", "h3\n".into());
        h_new.hand_rec.dedup_key = 882_053;

        let hero_pid;
        {
            let mut db = Database::open_or_create(&db_p).unwrap();
            let mut base = vec![h1_hid];
            if zero_sum_ev {
                base.push(h2_hid);
            }
            db.ingest_hands("u1.txt", base, vec![]).unwrap();
            hero_pid = db.resolve_player_id(Room::PokerStars, "HeroP5").unwrap().unwrap();
        }
        {
            let conn = rusqlite::Connection::open(db_p.join("meta.sqlite")).unwrap();
            conn.execute("DELETE FROM player_summary WHERE player_id = ?1", [hero_pid as i64])
                .unwrap();
        }
        {
            let mut db = Database::open_or_create(&db_p).unwrap();
            let mut chunk = vec![h1_rev, h_new];
            if zero_sum_ev {
                chunk.push(h2_rev);
            }
            db.ingest_hands("u2.txt", chunk, vec![]).unwrap();
            assert!(
                db.is_summary_dirty(),
                "R7-P1-05 mixed ingest missing existing SQLite row (zero_sum={zero_sum_ev}) must mark summary_dirty"
            );
            assert_eq!(db.get_db_setting("player_summary_dirty").unwrap().as_deref(), Some("1"));
        }
        assert!(Database::open_read_only(&db_p).unwrap().is_summary_dirty());
        let db_healed = Database::open_or_create(&db_p).unwrap();
        assert!(!db_healed.is_summary_dirty());
        assert_eq!(
            db_healed.get_player_summary(hero_pid).unwrap().unwrap().hands,
            if zero_sum_ev { 3 } else { 2 }
        );
    }

    // 3. R7-P1-06: Mixed rollback cancelling EV deltas on 2 surviving hands when SQLite `hands` was undercounted to 2 (-> 1 after -1).
    {
        let tmp = TempDir::new("r8_p106_cancel");
        let db_p = tmp.0.join("p106c.pddb");
        let h1 = make_turn_allin_hand("882061", "HeroRb", "Ah Ad", "VilRb", "", "h1\n".into());
        let h1_rev = make_turn_allin_hand("882061", "HeroRb", "Ah Ad", "VilRb", "Kh Kd", "h1r\n".into());
        let mut h2 = make_turn_allin_hand("882062", "VilRb", "Ah Ad", "HeroRb", "", "h2\n".into());
        h2.hand_rec.dedup_key = 882_062;
        let mut h2_rev = make_turn_allin_hand("882062", "VilRb", "Ah Ad", "HeroRb", "Kh Kd", "h2r\n".into());
        h2_rev.hand_rec.dedup_key = 882_062;
        let mut h3 = make_simple_utf8_cash_hand("882063", "HeroRb", "VilRb", "h3\n".into());
        h3.hand_rec.dedup_key = 882_063;

        let (hero_pid, u2_id);
        {
            let mut db = Database::open_or_create(&db_p).unwrap();
            db.ingest_hands("u1.txt", vec![h1, h2], vec![]).unwrap();
            hero_pid = db.resolve_player_id(Room::PokerStars, "HeroRb").unwrap().unwrap();
            let u2 = db.ingest_hands("u2.txt", vec![h1_rev, h2_rev, h3], vec![]).unwrap();
            u2_id = u2.upload_id;
            assert_eq!(db.get_player_summary(hero_pid).unwrap().unwrap().hands, 3);
        }
        {
            let conn = rusqlite::Connection::open(db_p.join("meta.sqlite")).unwrap();
            conn.execute("UPDATE player_summary SET hands = 2 WHERE player_id = ?1", [hero_pid as i64])
                .unwrap();
        }
        let mut db = Database::open_or_create(&db_p).unwrap();
        assert!(db.rollback_upload(u2_id).unwrap());
        assert!(db.is_summary_dirty(), "R7-P1-06 undercounted surviving hands on mixed rollback must mark dirty");
        assert_eq!(db.get_db_setting("player_summary_dirty").unwrap().as_deref(), Some("1"));
    }

    // 4. R8-P2-01 + R8-P2-02: Two-layer $300/$200 CoinPoker outside-collected SplashDrop preserves
    //    `splash_dropped_units == 0` rawless across reveal & full-player summary restoration backfill.
    {
        let tmp = TempDir::new("r8_p107_coin_outside");
        let noraw = IngestOptions { store_raw_text: false };
        let mut db_dir = Database::open_or_create(&tmp.0.join("dir.pddb")).unwrap();
        let d_h = make_coinpoker_outside_splash_hand(
            "882071",
            "Ah Ad",
            "Kh Kd",
            "Qh Qd",
            0,
            2_000,
            String::new(),
        );
        // Buggy accounted-splash reconstruction (treating visible $20 drop as pot-accounted)
        // shifts EV between the $300 main and $200 side layers and must strictly differ!
        let buggy_ctrl = make_coinpoker_outside_splash_hand(
            "882072",
            "Ah Ad",
            "Kh Kd",
            "Qh Qd",
            20 * UNIT_SCALE,
            20 * UNIT_SCALE + 2_000,
            String::new(),
        );
        assert_ne!(
            d_h.players[0].rec.ev_net_units, buggy_ctrl.players[0].rec.ev_net_units,
            "two-layer $300/$200 fixture must distinguish outside vs accounted $20 splash on main pot"
        );
        assert_ne!(
            d_h.players[2].rec.ev_net_units, buggy_ctrl.players[2].rec.ev_net_units,
            "two-layer $300/$200 fixture must distinguish outside vs accounted $20 splash on side pot"
        );
        db_dir.ingest_hands_with_options("d.txt", vec![d_h], vec![], noraw).unwrap();
        let exp = db_dir.get_hand_by_uid(1).unwrap().unwrap();

        let sp_names = ["OutSpShort", "OutSpDeepA", "OutSpDeepB"];
        let mut pre_rev_sp: Vec<(u64, PlayerSummaryRecord)> = Vec::new();
        let db_p = tmp.0.join("ov.pddb");
        {
            let mut db = Database::open_or_create(&db_p).unwrap();
            let hid = make_coinpoker_outside_splash_hand(
                "882071",
                "Ah Ad",
                "",
                "",
                0,
                2_000,
                String::new(),
            );
            let rev = make_coinpoker_outside_splash_hand(
                "882071",
                "Ah Ad",
                "Kh Kd",
                "Qh Qd",
                0,
                2_000,
                String::new(),
            );
            db.ingest_hands_with_options("u1.txt", vec![hid], vec![], noraw).unwrap();
            for name in sp_names {
                let pid = db.resolve_player_id(Room::CoinPoker, name).unwrap().unwrap();
                let rec = db.get_player_summary(pid).unwrap().unwrap();
                pre_rev_sp.push((pid, rec));
            }
            db.ingest_hands_with_options("u2.txt", vec![rev], vec![], noraw).unwrap();
            let got = db.get_hand_by_uid(1).unwrap().unwrap();
            for i in 0..3 {
                assert_eq!(got.players[i].ev_net_units, exp.players[i].ev_net_units);
            }
        }
        let _ = fs::remove_file(db_p.join("ev_overlay.log"));
        let mut mf: serde_json::Value =
            serde_json::from_slice(&fs::read(db_p.join("manifest.json")).unwrap()).unwrap();
        if let Some(obj) = mf.as_object_mut() {
            obj.remove("ev_overlay_committed_count");
            obj.insert("ev_overlay_backfill_pending".into(), serde_json::json!(true));
        }
        fs::write(db_p.join("manifest.json"), serde_json::to_vec_pretty(&mf).unwrap()).unwrap();
        {
            let conn = rusqlite::Connection::open(db_p.join("meta.sqlite")).unwrap();
            let _ = conn.execute("DELETE FROM db_settings WHERE key = 'ev_overlay_committed_for_gen'", []);
            for (pid, rec) in &pre_rev_sp {
                restore_player_summary_row(&conn, *pid, rec);
            }
        }
        let db_bf = Database::open_or_create(&db_p).unwrap();
        let got_bf = db_bf.get_hand_by_uid(1).unwrap().unwrap();
        for i in 0..3 {
            assert_eq!(got_bf.players[i].ev_net_units, exp.players[i].ev_net_units);
        }
        for name in sp_names {
            let d_pid = db_dir.resolve_player_id(Room::CoinPoker, name).unwrap().unwrap();
            let bf_pid = db_bf.resolve_player_id(Room::CoinPoker, name).unwrap().unwrap();
            let d_sum = db_dir.get_player_summary(d_pid).unwrap().unwrap();
            let bf_sum = db_bf.get_player_summary(bf_pid).unwrap().unwrap();
            assert_summary_record_eq(&d_sum, &bf_sum, name);
        }
    }

    // 5. R7-P1-08: Duplicate card reveal with altered splash breakdown uses committed hand accounting, not incoming hand!
    {
        let tmp = TempDir::new("r8_p108_committed_acct");
        let noraw = pd_storage::IngestOptions { store_raw_text: false };
        let mut db_dir = Database::open_or_create(&tmp.0.join("dir.pddb")).unwrap();
        let dir_h = make_coinpoker_splash_hand("882081", "As Ah", "Ks Kh", "Qs Qh", "", String::new());
        db_dir.ingest_hands_with_options("d.txt", vec![dir_h], vec![], noraw).unwrap();
        let exp = db_dir.get_hand_by_uid(1).unwrap().unwrap();

        let mut db = Database::open_or_create(&tmp.0.join("ov.pddb")).unwrap();
        let base_hid = make_coinpoker_splash_hand("882081", "As Ah", "", "", "", String::new());
        let mut spoofed_rev = make_coinpoker_splash_hand("882081", "As Ah", "Ks Kh", "Qs Qh", "", String::new());
        // Incoming hand tries to spoof altered splash/fee breakdown ($19.80 dropped, $0 fee instead of $20 / $0.20):
        spoofed_rev.accounting.splash_dropped_units = 198_000;
        spoofed_rev.accounting.splash_fee_units = 0;
        spoofed_rev.hand_rec.splash_units = 198_000;

        db.ingest_hands_with_options("u1.txt", vec![base_hid], vec![], noraw).unwrap();
        db.ingest_hands_with_options("u2.txt", vec![spoofed_rev], vec![], noraw).unwrap();
        let got = db.get_hand_by_uid(1).unwrap().unwrap();
        for s in 1u8..=3 {
            assert_eq!(
                exp.players.iter().find(|p| p.seat_no == s).unwrap().ev_net_units,
                got.players.iter().find(|p| p.seat_no == s).unwrap().ev_net_units,
                "R7-P1-08 reveal must use committed accounting rather than incoming hand breakdown seat {s}"
            );
        }
    }

    // 6. R7-P1-09: Legacy rawless cashout+jackpot without `accounting_ext.bin` fails closed (never fabricates zero cashout).
    {
        let tmp = TempDir::new("r8_p109_legacy_cjp");
        let noraw = pd_storage::IngestOptions { store_raw_text: false };
        let db_p = tmp.0.join("leg_cjp.pddb");
        {
            let mut db = Database::open_or_create(&db_p).unwrap();
            let cjp_hid = make_cashout_plus_jackpot_hand("882091", "Ah As", "", String::new());
            db.ingest_hands_with_options("u1.txt", vec![cjp_hid], vec![], noraw).unwrap();
        }
        let seg1 = first_seg_dir(&db_p);
        fs::remove_file(seg1.join("accounting_ext.bin")).unwrap();
        let mut mf: serde_json::Value =
            serde_json::from_slice(&fs::read(db_p.join("manifest.json")).unwrap()).unwrap();
        if let Some(bindings) = mf.get_mut("segment_bindings").and_then(|v| v.as_object_mut()) {
            for b in bindings.values_mut() {
                if let Some(o) = b.as_object_mut() {
                    o.remove("accounting_ext_hash");
                }
            }
        }
        fs::write(db_p.join("manifest.json"), serde_json::to_vec_pretty(&mf).unwrap()).unwrap();

        let mut db = Database::open_or_create(&db_p).unwrap();
        let cjp_rev = make_cashout_plus_jackpot_hand("882091", "Ah As", "Kh Ks", String::new());
        db.ingest_hands_with_options("u2.txt", vec![cjp_rev], vec![], noraw).unwrap();
        let h = db.get_hand_by_uid(1).unwrap().unwrap();
        assert_eq!(h.hand.flags & hand_flags::HAS_ALLIN_EQUITY, 0, "R7-P1-09 legacy rawless cashout+jackpot must fail closed");
        assert_ne!(h.hand.flags & hand_flags::ALLIN_EV_CONFLICTING_POT, 0);
    }

    // 7. R7-P1-10: Unbound legacy manifest (`segment_bindings` cleared) validates `accounting_ext.bin`,
    //    and corrupt staged `accounting_ext.bin` fails before manifest publish.
    {
        let tmp = TempDir::new("r8_p110_unbound_ext");
        let noraw = pd_storage::IngestOptions { store_raw_text: false };

        // 7a. Unbound normal segment with rogue/corrupt `accounting_ext.bin` fails closed on open & RO open.
        let db_norm_p = tmp.0.join("unbound_norm.pddb");
        {
            let mut db = Database::open_or_create(&db_norm_p).unwrap();
            let h = make_turn_allin_hand("882101", "UnbA", "Ah Ad", "UnbB", "Kh Kd", String::new());
            db.ingest_hands_with_options("u1.txt", vec![h], vec![], noraw).unwrap();
        }
        let mut mf: serde_json::Value =
            serde_json::from_slice(&fs::read(db_norm_p.join("manifest.json")).unwrap()).unwrap();
        mf.as_object_mut().unwrap().insert("segment_bindings".into(), serde_json::json!({}));
        fs::write(db_norm_p.join("manifest.json"), serde_json::to_vec_pretty(&mf).unwrap()).unwrap();
        let seg = first_seg_dir(&db_norm_p);
        fs::write(seg.join("accounting_ext.bin"), b"CORRUPT_ROGUE_EXT").unwrap();
        assert!(matches!(Database::open_read_only(&db_norm_p), Err(StorageError::Corrupt { .. })));
        assert!(matches!(Database::open_or_create(&db_norm_p), Err(StorageError::Corrupt { .. })));

        // 7b. Unbound segment with corrupted valid-header `accounting_ext.bin` fails closed on open & RO open.
        let db_cjp_p = tmp.0.join("unbound_cjp.pddb");
        {
            let mut db = Database::open_or_create(&db_cjp_p).unwrap();
            let h = make_cashout_plus_jackpot_hand("882102", "Ah As", "Kh Ks", String::new());
            db.ingest_hands_with_options("u1.txt", vec![h], vec![], noraw).unwrap();
        }
        let mut mf2: serde_json::Value =
            serde_json::from_slice(&fs::read(db_cjp_p.join("manifest.json")).unwrap()).unwrap();
        mf2.as_object_mut().unwrap().insert("segment_bindings".into(), serde_json::json!({}));
        fs::write(db_cjp_p.join("manifest.json"), serde_json::to_vec_pretty(&mf2).unwrap()).unwrap();
        let seg2 = first_seg_dir(&db_cjp_p);
        fs::write(seg2.join("accounting_ext.bin"), b"PDAC\x01\x00\x00\x00\x01\x00\x00\x00\x00\x00\x00\x00SHORT").unwrap();
        assert!(matches!(Database::open_read_only(&db_cjp_p), Err(StorageError::Corrupt { .. })));
        assert!(matches!(Database::open_or_create(&db_cjp_p), Err(StorageError::Corrupt { .. })));

        // 7c. Corrupt staged `accounting_ext.bin` fails inside `commit_prepared_chunk` BEFORE manifest publish.
        let db_stage_p = tmp.0.join("stage_fail.pddb");
        let mut db_s = Database::open_or_create(&db_stage_p).unwrap();
        let uid = db_s.begin_streaming_upload("st.txt", noraw).unwrap();
        let h_st = make_cashout_plus_jackpot_hand("882103", "Ah As", "Kh Ks", String::new());
        let prep = db_s.prepare_upload_chunk(uid, vec![h_st], vec![]).unwrap();
        let built = prep.build_segment().unwrap();
        let mf_before = fs::read(db_stage_p.join("manifest.json")).unwrap();
        let seg_stage_dir = first_seg_dir(&db_stage_p);
        fs::write(seg_stage_dir.join("accounting_ext.bin"), b"TRUNCATED").unwrap();
        let commit_err = db_s.commit_prepared_chunk(built);
        assert!(matches!(commit_err, Err(StorageError::Corrupt { .. })));
        assert_eq!(mf_before, fs::read(db_stage_p.join("manifest.json")).unwrap());
        let _ = db_s.cancel_streaming_upload(uid, false);
    }

    // 8. R7-P1-11 + R7-P2-02 + R7-P2-03 (Windows `dedup.idx` lock forces interrupted compaction recovery).
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        const FILE_SHARE_READ_ONLY: u32 = 1;

        // 8a. R7-P1-11: Truncated `ev_overlay.log.tmp` during compaction recovery fails closed on both
        //     `recover_pending_compaction()` and `open_or_create()` independently.
        for via_reopen in [false, true] {
            let tmp = TempDir::new(if via_reopen { "r8_p111_reopen" } else { "r8_p111_live" });
            let db_p = tmp.0.join("p111.pddb");
            let mut db = Database::open_or_create(&db_p).unwrap();
            let h1 = make_turn_allin_hand("882111", "HeroK", "Ah Ad", "VilK", "", "k1\n".into());
            let mut h2 = make_turn_allin_hand("882112", "HeroK", "Ah Ad", "VilK", "", "k2\n".into());
            h2.hand_rec.dedup_key = 882_112;
            let h1_rev = make_turn_allin_hand("882111", "HeroK", "Ah Ad", "VilK", "Kh Kd", "k1r\n".into());
            db.ingest_hands("u1.txt", vec![h1], vec![]).unwrap();
            let u2 = db.ingest_hands("u2.txt", vec![h2], vec![]).unwrap();
            db.ingest_hands("u3.txt", vec![h1_rev], vec![]).unwrap();
            assert!(db.rollback_upload(u2.upload_id).unwrap());

            let lock_f = OpenOptions::new()
                .read(true)
                .share_mode(FILE_SHARE_READ_ONLY)
                .open(db_p.join("dedup.idx"))
                .unwrap();
            assert!(db.compact_segments().is_err());
            drop(lock_f);
            assert!(db.has_compaction_dedup_pending());

            let ev_tmp = db_p.join("ev_overlay.log.tmp");
            let mut ev_bytes = fs::read(&ev_tmp).unwrap();
            assert!(ev_bytes.len() > 8);
            ev_bytes.truncate(ev_bytes.len() - 5);
            fs::write(&ev_tmp, &ev_bytes).unwrap();

            if via_reopen {
                drop(db);
                assert!(matches!(Database::open_or_create(&db_p), Err(StorageError::Corrupt { .. })));
            } else {
                assert!(matches!(db.recover_pending_compaction(), Err(StorageError::Corrupt { .. })));
            }
        }

        // 8b. R7-P2-02 + R7-P2-03: Compaction recovery updates clean `summary_generation` (skipping redundant rebuild)
        //     and preserves `summary_dirty` when stale `gen - 2`, while preloaded dedup + interrupted compaction still
        //     finds all surviving keys via `lookup_hand_uids_by_dedup_keys` and `get_hand_by_dedup_key`.
        for stale_gen_minus_two in [false, true] {
            let tmp = TempDir::new(if stale_gen_minus_two { "r8_p202_stale" } else { "r8_p202_clean" });
            let db_p = tmp.0.join("p202.pddb");
            let mut db = Database::open_or_create(&db_p).unwrap();
            let mut h1 = make_turn_allin_hand("882201", "CanaryA", "Ah Ad", "CanaryB", "Kh Kd", "a1\n".into());
            h1.hand_rec.dedup_key = 882_201;
            let mut h2 = make_turn_allin_hand("882202", "CanaryA", "Ah Ad", "CanaryB", "Kh Kd", "a2\n".into());
            h2.hand_rec.dedup_key = 882_202;
            db.ingest_hands("u1.txt", vec![h1], vec![]).unwrap();
            let u2 = db.ingest_hands("u2.txt", vec![h2], vec![]).unwrap();
            assert!(db.rollback_upload(u2.upload_id).unwrap());

            let canary_pid = db.resolve_player_id(Room::PokerStars, "CanaryA").unwrap().unwrap();
            assert!(db.manifest_generation() >= 2);
            // Preload dedup index explicitly BEFORE interrupted compaction (R7-P2-03).
            drop(db.prepare_dedup_prefilter().unwrap());

            let lock_f = OpenOptions::new()
                .read(true)
                .share_mode(FILE_SHARE_READ_ONLY)
                .open(db_p.join("dedup.idx"))
                .unwrap();
            assert!(db.compact_segments().is_err());
            drop(lock_f);
            assert!(db.has_compaction_dedup_pending());

            // R7-P2-03: Even while compaction_dedup_pending = true after preloaded dedup,
            // `lookup_hand_uids_by_dedup_keys` and `get_hand_by_dedup_key` find surviving `882201`
            // and omit tombstoned `882202`!
            let keys: std::collections::HashSet<u64> = [882_201u64, 882_202u64].into_iter().collect();
            let got_during = db.lookup_hand_uids_by_dedup_keys(&keys).unwrap();
            assert!(got_during.contains_key(&882_201), "R7-P2-03 pending lookup must find live key 882201");
            assert!(!got_during.contains_key(&882_202), "R7-P2-03 pending lookup must omit tombstoned key 882202");
            assert!(db.get_hand_by_dedup_key(882_201).unwrap().is_some());
            assert!(db.get_hand_by_dedup_key(882_202).unwrap().is_none());
            drop(db);

            {
                let gen_after = {
                    let mf: serde_json::Value =
                        serde_json::from_slice(&fs::read(db_p.join("manifest.json")).unwrap()).unwrap();
                    mf["manifest_generation"].as_u64().unwrap()
                };
                let conn = rusqlite::Connection::open(db_p.join("meta.sqlite")).unwrap();
                conn.execute("UPDATE player_summary SET vpip_opps = 777 WHERE player_id = ?1", [canary_pid as i64])
                    .unwrap();
                if stale_gen_minus_two {
                    let changed = conn
                        .execute(
                            "UPDATE db_settings SET value = ?1 WHERE key = 'summary_manifest_generation'",
                            [gen_after.saturating_sub(2).to_string()],
                        )
                        .unwrap();
                    assert_eq!(changed, 1);
                }
            }

            let db_healed = Database::open_or_create(&db_p).unwrap();
            assert!(!db_healed.has_compaction_dedup_pending());
            let sum_after = db_healed.get_player_summary(canary_pid).unwrap().unwrap();
            if stale_gen_minus_two {
                // Recovery must NOT trust stale `gen - 2`, so gen_mismatch triggered clean rebuild (canary 777 overwritten).
                assert_ne!(sum_after.vpip_opps, 777, "R7-P2-02 stale gen-2 must NOT skip summary rebuild");
            } else {
                // Recovery synced `summary_generation` from `gen - 1` -> `gen`, preserving fast path without redundant rebuild.
                assert_eq!(sum_after.vpip_opps, 777, "R7-P2-02 clean compaction recovery must update summary_generation");
                assert_eq!(
                    db_healed.get_db_setting("summary_manifest_generation").unwrap().as_deref(),
                    Some(db_healed.manifest_generation().to_string()).as_deref()
                );
            }
            let got_after = db_healed.lookup_hand_uids_by_dedup_keys(&keys).unwrap();
            assert!(got_after.contains_key(&882_201));
            assert!(!got_after.contains_key(&882_202));
            assert!(db_healed.get_hand_by_dedup_key(882_201).unwrap().is_some());
        }
    }

    // 9. R7-P1-12: Simulated crash between manifest publish (`pending_upload_commit`) and SQLite commit.
    {
        let tmp = TempDir::new("r8_p112_pending_upload");
        let db_p = tmp.0.join("p112.pddb");
        let opts = pd_storage::IngestOptions::default();
        {
            let mut db = Database::open_or_create(&db_p).unwrap();
            let h0 = make_simple_utf8_cash_hand("882120", "P12A", "P12B", "h0\n".into());
            db.ingest_hands_with_options("u1.txt", vec![h0], vec![], opts).unwrap();
        }
        let pre_meta_bytes = fs::read(db_p.join("meta.sqlite")).unwrap();

        let uid2;
        {
            let mut db = Database::open_or_create(&db_p).unwrap();
            uid2 = db.begin_streaming_upload("u2_crash.txt", opts).unwrap();
            let mut h1 = make_simple_utf8_cash_hand("882121", "P12A", "P12B", "h1\n".into());
            h1.hand_rec.dedup_key = 882_121;
            let q = vec![
                ("pokerstars".to_string(), "PokerStars Hand #990001: broken A".to_string(), QuarantineReason::ParseError("bad1".into())),
                ("pokerstars".to_string(), "PokerStars Hand #990002: broken B".to_string(), QuarantineReason::ParseError("bad2".into())),
            ];
            let chunk_rec = db.append_upload_chunk(uid2, vec![h1], q).unwrap();
            assert_eq!(chunk_rec.hands_inserted, 1);
            assert_eq!(chunk_rec.hands_quarantined, 2);
            // Intentionally drop `db` WITHOUT calling `finish_streaming_upload` while `pending_upload_commit` is in `manifest.json`.
        }

        // Restore pre-chunk `meta.sqlite` (removing WAL/SHM) to simulate crash right before SQLite `tx.commit()`.
        let _ = fs::remove_file(db_p.join("meta.sqlite-wal"));
        let _ = fs::remove_file(db_p.join("meta.sqlite-shm"));
        fs::write(db_p.join("meta.sqlite"), &pre_meta_bytes).unwrap();
        let crashed_mf_bytes = fs::read(db_p.join("manifest.json")).unwrap();
        let q_jsonl_path = db_p.join("quarantine").join(format!("upload_{uid2:06}.jsonl"));
        let full_q_jsonl = fs::read(&q_jsonl_path).unwrap();

        // RO open, lightweight summary, AND inactive extraction MUST all fail closed until RW recovery completes!
        assert!(matches!(Database::open_read_only(&db_p), Err(StorageError::Corrupt { .. })));
        assert!(matches!(Database::read_lightweight_summary(&db_p), Err(StorageError::Corrupt { .. })));
        assert!(matches!(
            Database::extract_hands_from_inactive_db(&db_p, &[1, 2]),
            Err(StorageError::Corrupt { .. })
        ));

        // Truncated quarantine JSONL must fail closed on RW open!
        assert!(full_q_jsonl.len() > 10);
        fs::write(&q_jsonl_path, &full_q_jsonl[..full_q_jsonl.len() - 10]).unwrap();
        assert!(matches!(Database::open_or_create(&db_p), Err(StorageError::Corrupt { .. })));

        // R8-P2-06a: Same-length valid JSON replacement slice with altered content fails slice-hash verification.
        let mut alt_slice = full_q_jsonl.clone();
        let orig_txt = String::from_utf8(alt_slice.clone()).unwrap();
        let swapped = orig_txt.replacen("broken A", "tamper X", 1);
        assert_eq!(swapped.len(), full_q_jsonl.len());
        fs::write(&q_jsonl_path, swapped.as_bytes()).unwrap();
        assert!(matches!(Database::open_or_create(&db_p), Err(StorageError::Corrupt { .. })));
        alt_slice.clear();
        let _ = alt_slice;

        // R8-P2-06b: Even without `quarantine_jsonl_slice_hash` (e.g. legacy snapshot), mismatched `upload_id`
        // or `source_path` inside the JSONL slice must fail with Corrupt.
        let wrong_uid_txt = orig_txt.replacen(&format!("\"upload_id\":{uid2}"), "\"upload_id\":9", 1);
        let mut mf_no_qhash: serde_json::Value = serde_json::from_slice(&crashed_mf_bytes).unwrap();
        if let Some(puc) = mf_no_qhash.get_mut("pending_upload_commit").and_then(|v| v.as_object_mut()) {
            puc.remove("quarantine_jsonl_slice_hash");
        }
        fs::write(db_p.join("manifest.json"), serde_json::to_vec_pretty(&mf_no_qhash).unwrap()).unwrap();
        fs::write(&q_jsonl_path, wrong_uid_txt.as_bytes()).unwrap();
        assert!(matches!(Database::open_or_create(&db_p), Err(StorageError::Corrupt { .. })));

        let wrong_src_txt = orig_txt.replacen("u2_crash.txt", "evil_src.txt", 1);
        fs::write(&q_jsonl_path, wrong_src_txt.as_bytes()).unwrap();
        assert!(matches!(Database::open_or_create(&db_p), Err(StorageError::Corrupt { .. })));

        // Restore genuine manifest & quarantine JSONL before clean RW recovery!
        fs::write(db_p.join("manifest.json"), &crashed_mf_bytes).unwrap();
        fs::write(&q_jsonl_path, &full_q_jsonl).unwrap();

        // RW open reconciles upload totals + quarantine_log idempotently & clears `pending_upload_commit`.
        let db_rec = Database::open_or_create(&db_p).unwrap();
        let up2 = db_rec.get_upload(uid2).unwrap().expect("R7-P1-12 reconciled upload row must exist");
        assert_eq!(up2.hands_parsed, 1);
        assert_eq!(up2.hands_inserted, 1);
        assert_eq!(up2.hands_quarantined, 2);
        assert_eq!(db_rec.count_quarantine().unwrap(), 2);
        assert_eq!(db_rec.list_quarantine(Some(uid2), 10, 0).unwrap().len(), 2);
        drop(db_rec);

        // Now RO open, lightweight summary, AND inactive extraction all succeed cleanly with exact counts!
        assert_eq!(Database::read_lightweight_summary(&db_p).unwrap().stats.quarantined_hands, 2);
        let ext = Database::extract_hands_from_inactive_db(&db_p, &[1, 2]).unwrap();
        assert_eq!(ext.len(), 2);
        let db_ro = Database::open_read_only(&db_p).unwrap();
        assert_eq!(db_ro.get_upload(uid2).unwrap().unwrap().hands_inserted, 1);
        drop(db_ro);

        // Idempotent replay when `pending_upload_commit` snapshot still matches an already-applied seq!
        fs::write(db_p.join("manifest.json"), &crashed_mf_bytes).unwrap();
        let db_idem = Database::open_or_create(&db_p).unwrap();
        assert_eq!(db_idem.count_quarantine().unwrap(), 2, "R7-P1-12 idempotent replay must not duplicate quarantine_log");
    }
}

fn make_15max_seats_hand(
    room_hand_id: &str,
    s14_cards: &str,
    s15_cards: &str,
    raw_text: String,
) -> CanonicalHand {
    let bb = UNIT_SCALE;
    let mut boards = BoardSet::EMPTY;
    let bc: Vec<Card> = ["As", "7d", "2c", "Ks", "9h"]
        .into_iter()
        .map(|s| Card::parse(s).unwrap())
        .collect();
    boards.set_board(0, &bc);
    let raw = RawParsedHand {
        room: Room::PokerStars,
        room_hand_id: room_hand_id.to_string(),
        tournament_id: None,
        table_name: "Table15Max".to_string(),
        game_type: GameType::Nlh,
        format: GameFormat::Cash,
        currency: Currency::Usd,
        table_max: 15,
        button_seat: 14,
        timestamp_utc: 1_765_400_100,
        sb_units: bb / 2,
        bb_units: bb,
        ante_units: 0,
        straddle_units: 0,
        buyin_cents: 0,
        bounty_pool_cents: 0,
        buyin_currency: Currency::Usd,
        buyin_known: false,
        tournament_level: 0,
        rake_units: 0,
        splash_fee_units: 0,
        splash_dropped_units: 0,
        jackpot_units: 0,
        cashout_fee_units: 0,
        total_pot_reported: Some(40 * bb),
        is_rit: false,
        is_two_boards: false,
        is_bomb_pot: false,
        fixed_short_bb: false,
        seats: vec![
            RawSeat {
                seat_no: 14,
                player_name: "Seat14P".to_string(),
                starting_stack: 20 * bb,
                bounty: 0,
                hole_cards: HoleCards::parse_tokens(s14_cards),
                is_hero: true,
                is_sitting_out: false,
                showed_hand: !s14_cards.is_empty(),
                mucked_hand: false,
            },
            RawSeat {
                seat_no: 15,
                player_name: "Seat15P".to_string(),
                starting_stack: 20 * bb,
                bounty: 0,
                hole_cards: HoleCards::parse_tokens(s15_cards),
                is_hero: false,
                is_sitting_out: false,
                showed_hand: !s15_cards.is_empty(),
                mucked_hand: false,
            },
        ],
        events: vec![
            RawEvent::simple(14, Street::Preflop, ActionKind::PostSb, bb / 2),
            RawEvent::simple(15, Street::Preflop, ActionKind::PostBb, bb),
            RawEvent::simple(14, Street::Preflop, ActionKind::Call, bb / 2),
            RawEvent::simple(15, Street::Preflop, ActionKind::Check, 0),
            RawEvent::simple(15, Street::Flop, ActionKind::Check, 0),
            RawEvent::simple(14, Street::Flop, ActionKind::Check, 0),
            RawEvent::simple(15, Street::Turn, ActionKind::Bet, 19 * bb),
            RawEvent::simple(14, Street::Turn, ActionKind::Call, 19 * bb),
            RawEvent::simple(14, Street::Showdown, ActionKind::Collect, 40 * bb),
        ],
        boards,
        raw_text,
    };
    let mut ch = canonicalize_and_verify(raw, 1, 1).unwrap();
    enrich_hand(&mut ch);
    let _ = pd_equity::compute_allin_ev_in_place(&mut ch);
    ch
}

#[test]
fn r8_domain2_storage_and_recovery_regressions() {
    // 1. R8-P1-09: Collision-free seat exposure masks for seats >= 14 (`14` vs `15` must never alias).
    {
        assert_ne!(seat_exposed_bit(14), seat_exposed_bit(15));
        let h_s14_only = make_15max_seats_hand("891001", "Ah Ad", "", "s14\n".into());
        let h_s15_rev = make_15max_seats_hand("891001", "", "Kh Kd", "s15\n".into());
        let dkey = h_s14_only.hand_rec.dedup_key;

        // 1a. Active streaming upload keeps collision-free u64 masks loaded in RAM before finish unloads them:
        //     seat 14 exposed skips repeat seat-14 input while STILL allowing seat-15 reveal merge.
        let tmp_ram = TempDir::new("r8_p1_09_seats14_15_ram");
        let db_ram_p = tmp_ram.0.join("seats15_ram.pddb");
        let mut db_ram = Database::open_or_create(&db_ram_p).unwrap();
        let uid_ram = db_ram
            .begin_streaming_upload("s14_ram.txt", IngestOptions::default())
            .unwrap();
        let c1 = db_ram
            .append_upload_chunk(uid_ram, vec![h_s14_only.clone()], vec![])
            .unwrap();
        assert_eq!(c1.hands_inserted, 1);

        let pre1 = db_ram.prepare_dedup_prefilter().unwrap();
        assert!(
            pre1.can_fast_skip_duplicate(dkey, seat_exposed_bit(14)),
            "R8-P1-09 active RAM u64 mask must recognize seat 14 as exposed"
        );
        assert!(
            !pre1.can_fast_skip_duplicate(dkey, seat_exposed_bit(15)),
            "R8-P1-09 seat 14 exposed must NOT cause seat 15 reveal to fast-skip"
        );
        drop(pre1);

        let c2 = db_ram
            .append_upload_chunk(uid_ram, vec![h_s15_rev.clone()], vec![])
            .unwrap();
        assert_eq!(c2.hands_deduped, 1);
        assert_eq!(c2.cards_merged, 1, "R8-P1-09 seat 15 cards must merge via overlay");

        let pre2 = db_ram.prepare_dedup_prefilter().unwrap();
        assert!(pre2.can_fast_skip_duplicate(dkey, seat_exposed_bit(14) | seat_exposed_bit(15)));
        drop(pre2);
        db_ram.finish_streaming_upload(uid_ram).unwrap();
        let stored_ram = db_ram.get_hand_by_uid(1).unwrap().unwrap();
        assert_eq!(
            stored_ram.players.iter().find(|p| p.seat_no == 15).unwrap().hole_len,
            2
        );
        drop(db_ram);

        // 1b. After `ingest_hands` unloads RAM dedup (persisting 0x8000 for seats >= 14 in 2-byte disk masks)
        //     and after reopen, prefilter conservatively refuses fast-skip so per-seat check still merges seat 15 cleanly.
        let tmp = TempDir::new("r8_p1_09_seats14_15_disk");
        let db_p = tmp.0.join("seats15.pddb");
        let mut db = Database::open_or_create(&db_p).unwrap();
        let u1 = db.ingest_hands("s14.txt", vec![h_s14_only], vec![]).unwrap();
        assert_eq!(u1.hands_inserted, 1);

        let pre_disk = db.prepare_dedup_prefilter().unwrap();
        assert!(!pre_disk.can_fast_skip_duplicate(dkey, seat_exposed_bit(15)));
        drop(pre_disk);

        let u2 = db
            .ingest_hands("s15.txt", vec![h_s15_rev.clone()], vec![])
            .unwrap();
        assert_eq!(u2.hands_deduped, 1);
        assert_eq!(u2.cards_merged, 1);
        let stored = db.get_hand_by_uid(1).unwrap().unwrap();
        assert_eq!(stored.players.iter().find(|p| p.seat_no == 15).unwrap().hole_len, 2);
        drop(db);

        let mut db_re = Database::open_or_create(&db_p).unwrap();
        let pre3 = db_re.prepare_dedup_prefilter().unwrap();
        assert!(!pre3.can_fast_skip_duplicate(dkey, seat_exposed_bit(15)));
        drop(pre3);
        let u3 = db_re.ingest_hands("s15_again.txt", vec![h_s15_rev], vec![]).unwrap();
        assert_eq!(u3.cards_merged, 0);
        assert_eq!(db_re.get_hand_by_uid(1).unwrap().unwrap().players[1].hole_len, 2);
    }

    // 2. R8-P1-10: Exact Astra counterexample — unrelated pending Upload A MUST NOT hide a missing
    //    SQLite summary row for preexisting Hand X revealed by Upload B.
    {
        let tmp = TempDir::new("r8_p1_10_astra");
        let db_p = tmp.0.join("p1_10.pddb");
        let h_x = make_turn_allin_hand("891010", "Hero10", "Ah Ad", "Vil10", "", "x\n".into());
        let h_x_rev = make_turn_allin_hand("891010", "Hero10", "Ah Ad", "Vil10", "Kh Kd", "xr\n".into());
        let mut h_spacer = make_turn_allin_hand("891011", "Spacer10A", "5c 5d", "Spacer10B", "4c 4d", "sp\n".into());
        h_spacer.hand_rec.dedup_key = 891_011;
        let mut h_y = make_turn_allin_hand("891012", "Hero10", "Ah Ad", "Vil10", "", "y\n".into());
        h_y.hand_rec.dedup_key = 891_012;

        let hero_pid;
        {
            let mut db = Database::open_or_create(&db_p).unwrap();
            db.ingest_hands("u1_x.txt", vec![h_x], vec![]).unwrap();
            hero_pid = db.resolve_player_id(Room::PokerStars, "Hero10").unwrap().unwrap();
        }
        // Delete Hero10's SQLite summary row while X remains committed on disk!
        {
            let conn = rusqlite::Connection::open(db_p.join("meta.sqlite")).unwrap();
            conn.execute("DELETE FROM player_summary WHERE player_id = ?1", [hero_pid as i64])
                .unwrap();
        }
        {
            let mut db = Database::open_or_create(&db_p).unwrap();
            let u_a = db.begin_streaming_upload("ua.txt", IngestOptions::default()).unwrap();
            // Chunk 1 of A flushes (Spacer only).
            db.append_upload_chunk(u_a, vec![h_spacer], vec![]).unwrap();
            // Chunk 2 of A stays buffered in RAM (`Hero10` has 1 unflushed hand Y: +20 bb).
            db.append_upload_chunk(u_a, vec![h_y], vec![]).unwrap();

            // Upload B reveals pre-existing Hand X in chunk 1 (flushes immediately)!
            let u_b = db.begin_streaming_upload("ub.txt", IngestOptions::default()).unwrap();
            db.append_upload_chunk(u_b, vec![h_x_rev], vec![]).unwrap();

            assert!(
                db.is_summary_dirty(),
                "R8-P1-10 missing SQLite row for Hand X must NOT be masked by Upload A's Hand Y"
            );
            assert_eq!(
                db.get_db_setting("player_summary_dirty").unwrap().as_deref(),
                Some("1"),
                "R8-P1-10 must persist player_summary_dirty=1 immediately even with Upload A active"
            );

            db.finish_streaming_upload(u_b).unwrap();
            db.finish_streaming_upload(u_a).unwrap();
            assert!(
                db.is_summary_dirty(),
                "finishing B then A must keep summary_dirty=true until full rebuild"
            );
        }
        // Reopen RO still reports dirty; reopen RW rebuilds Hero10 to exact 2 hands / 40.0 net / 39.0909 EV!
        assert!(Database::open_read_only(&db_p).unwrap().is_summary_dirty());
        let db_healed = Database::open_or_create(&db_p).unwrap();
        assert!(!db_healed.is_summary_dirty());
        let rec = db_healed.get_player_summary(hero_pid).unwrap().unwrap();
        assert_eq!(rec.hands, 2);
        assert!((rec.net_bb_sum - 40.0).abs() < 1e-6, "got {}", rec.net_bb_sum);
        assert!((rec.ev_bb_sum - 39.0909).abs() < 0.002, "got {}", rec.ev_bb_sum);
    }

    // 3. R8-P1-11: Deleting required staged `accounting_ext.bin` between writer finish and manifest
    //    publication must fail with `Corrupt` in BOTH ingest (`commit_prepared_chunk`) and `commit_compaction`.
    {
        let tmp = TempDir::new("r8_p1_11_missing_staged_ext");
        let noraw = IngestOptions { store_raw_text: false };

        // 3a. Missing staged `accounting_ext.bin` during `commit_prepared_chunk` (rawless declared net):
        let db_ing_p = tmp.0.join("ing.pddb");
        let mut db_i = Database::open_or_create(&db_ing_p).unwrap();
        let uid = db_i.begin_streaming_upload("decl_noraw.txt", noraw).unwrap();
        let h_decl = make_declared_net_4way_hand(
            "891020",
            "Kh Kd",
            "As Ac",
            "Qh Qd",
            "*** SUMMARY ***\nTotal pot $700.00 | Main pot $392.00 | Side pot $298.00 | Rake $10.00\n"
                .into(),
        );
        let mut h_decl_nr = h_decl.clone();
        h_decl_nr.raw_text.clear();
        let prep = db_i.prepare_upload_chunk(uid, vec![h_decl_nr], vec![]).unwrap();
        let built = prep.build_segment().unwrap();
        let mf_before = fs::read(db_ing_p.join("manifest.json")).unwrap();
        let staged_seg = first_seg_dir(&db_ing_p);
        assert!(staged_seg.join("accounting_ext.bin").is_file());
        fs::remove_file(staged_seg.join("accounting_ext.bin")).unwrap();
        let err = db_i.commit_prepared_chunk(built);
        assert!(
            matches!(err, Err(StorageError::Corrupt { .. })),
            "missing staged accounting_ext.bin must fail Corrupt, got {err:?}"
        );
        assert_eq!(mf_before, fs::read(db_ing_p.join("manifest.json")).unwrap());
        let _ = db_i.cancel_streaming_upload(uid, false);

        // 3b. Missing staged `accounting_ext.bin` during `commit_compaction`:
        let db_cmp_p = tmp.0.join("cmp.pddb");
        let mut db_c = Database::open_or_create(&db_cmp_p).unwrap();
        let mut h_decl_nr2 = h_decl;
        h_decl_nr2.raw_text.clear();
        h_decl_nr2.hand_rec.dedup_key = 891_021;
        db_c.ingest_hands_with_options("seed.txt", vec![h_decl_nr2], vec![], noraw).unwrap();

        let cancel = std::sync::atomic::AtomicBool::new(false);
        let mut plan = db_c.begin_compaction_plan().unwrap();
        let mut batch = CompactionBatch::new(&plan);
        let mut noop = |_p: CompactionProgress| {};
        for seg_id in plan.old_seg_ids.clone() {
            let mut li = 0usize;
            loop {
                match db_c
                    .compact_plan_segment(&mut plan, &mut batch, seg_id, &mut li, &cancel, &mut noop)
                    .unwrap()
                {
                    CompactSegmentStep::SegmentDone => break,
                    CompactSegmentStep::NeedFlush(ready) => batch.finish_ready_writer(ready).unwrap(),
                }
            }
        }
        if let Some(final_w) = batch.take_final_writer() {
            batch.finish_ready_writer(final_w).unwrap();
        }
        let staged_cmp_seg = db_cmp_p
            .join("segments")
            .join(pd_storage::segment_dir_name(batch.new_seg_ids[0]));
        assert!(staged_cmp_seg.join("accounting_ext.bin").is_file());
        let mf_cmp_before = fs::read(db_cmp_p.join("manifest.json")).unwrap();
        fs::remove_file(staged_cmp_seg.join("accounting_ext.bin")).unwrap();
        let cmp_err = db_c.commit_compaction(&plan, batch);
        assert!(
            matches!(cmp_err, Err(StorageError::Corrupt { .. })),
            "missing compacted staged accounting_ext.bin must fail Corrupt, got {cmp_err:?}"
        );
        assert_eq!(mf_cmp_before, fs::read(db_cmp_p.join("manifest.json")).unwrap());
    }

    // 4. R8-P1-12: Removing a compaction `.tmp` replacement while the obsolete live log still has
    //    `>= new committed count` records must fail closed on BOTH `recover_pending_compaction()` and
    //    `Database::open_or_create()`, without truncating the live log or clearing `compaction_dedup_pending`.
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        const FILE_SHARE_READ_ONLY: u32 = 1;

        for missing_name in ["card_overlay.log.tmp", "ev_overlay.log.tmp", "dedup.idx.tmp"] {
            let tmp = TempDir::new(&format!("r8_p1_12_{}", missing_name.replace('.', "_")));
            let db_p = tmp.0.join("p112_cmp.pddb");
            let h1 = make_turn_allin_hand("891031", "Hero12", "Ah Ad", "Vil12", "", "h1\n".into());
            let mut h2 = make_turn_allin_hand("891032", "Hero12", "Ah Ad", "Vil12", "", "h2\n".into());
            h2.hand_rec.dedup_key = 891_032;
            let mut h2_rev = make_turn_allin_hand("891032", "Hero12", "Ah Ad", "Vil12", "Kh Kd", "h2r\n".into());
            h2_rev.hand_rec.dedup_key = 891_032;
            let h1_rev = make_turn_allin_hand("891031", "Hero12", "Ah Ad", "Vil12", "Kh Kd", "h1r\n".into());

            let mut db = Database::open_or_create(&db_p).unwrap();
            db.ingest_hands("u1.txt", vec![h1, h2], vec![]).unwrap();
            // Upload 2 (A, tombstoned) adds 1 card + 1 EV overlay before upload 3 (B, live) adds 1 card + 1 EV overlay.
            // Obsolete live logs therefore hold [A (tombstoned), B (live)] (2 records) while compacted `.tmp` holds [B] (1 record)!
            let u2 = db.ingest_hands("u2_ovA.txt", vec![h2_rev], vec![]).unwrap();
            db.ingest_hands("u3_ovB.txt", vec![h1_rev], vec![]).unwrap();
            assert!(db.rollback_upload(u2.upload_id).unwrap());

            let lock_f = OpenOptions::new()
                .read(true)
                .share_mode(FILE_SHARE_READ_ONLY)
                .open(db_p.join("dedup.idx"))
                .unwrap();
            assert!(db.compact_segments().is_err());
            drop(lock_f);
            assert!(db.has_compaction_dedup_pending());

            let live_before = fs::read(db_p.join("card_overlay.log")).unwrap();
            let ev_before = fs::read(db_p.join("ev_overlay.log")).unwrap();
            let dedup_before = fs::read(db_p.join("dedup.idx")).unwrap();
            fs::remove_file(db_p.join(missing_name)).unwrap();

            assert!(
                matches!(db.recover_pending_compaction(), Err(StorageError::Corrupt { .. })),
                "missing {missing_name} must fail recover_pending_compaction() with Corrupt"
            );
            assert!(db.has_compaction_dedup_pending());
            assert_eq!(fs::read(db_p.join("card_overlay.log")).unwrap(), live_before);
            assert_eq!(fs::read(db_p.join("ev_overlay.log")).unwrap(), ev_before);
            assert_eq!(fs::read(db_p.join("dedup.idx")).unwrap(), dedup_before);
            drop(db);

            assert!(
                matches!(Database::open_or_create(&db_p), Err(StorageError::Corrupt { .. })),
                "missing {missing_name} must fail reopen with Corrupt without promoting obsolete log"
            );
            assert_eq!(fs::read(db_p.join("card_overlay.log")).unwrap(), live_before);
            assert_eq!(fs::read(db_p.join("ev_overlay.log")).unwrap(), ev_before);
            assert_eq!(fs::read(db_p.join("dedup.idx")).unwrap(), dedup_before);
        }
    }

    // 5. R8-P2-05: `read_lightweight_summary` must report `summary_dirty: true` on generation mismatch
    //    matching `open_read_only` even when manifest/sqlite explicit dirty flags are false.
    {
        let tmp = TempDir::new("r8_p2_05_lw_gen");
        let db_p = tmp.0.join("p2_05.pddb");
        {
            let mut db = Database::open_or_create(&db_p).unwrap();
            let h = make_simple_utf8_cash_hand("891050", "GenA", "GenB", "g1\n".into());
            db.ingest_hands("u1.txt", vec![h], vec![]).unwrap();
            assert!(!db.is_summary_dirty());
        }
        assert!(!Database::read_lightweight_summary(&db_p).unwrap().summary_dirty);

        {
            let mf: serde_json::Value =
                serde_json::from_slice(&fs::read(db_p.join("manifest.json")).unwrap()).unwrap();
            let mf_gen = mf["manifest_generation"].as_u64().unwrap();
            assert!(mf_gen >= 1);
            let conn = rusqlite::Connection::open(db_p.join("meta.sqlite")).unwrap();
            conn.execute(
                "UPDATE db_settings SET value = ?1 WHERE key = 'summary_manifest_generation'",
                [mf_gen.saturating_sub(1).to_string()],
            )
            .unwrap();
        }
        assert!(
            Database::read_lightweight_summary(&db_p).unwrap().summary_dirty,
            "R8-P2-05 read_lightweight_summary must detect summary generation mismatch"
        );
        assert!(Database::open_read_only(&db_p).unwrap().is_summary_dirty());
    }
}

#[test]
fn r9_p1_11_two_upload_both_orders_and_too_many_players_overlay_roundtrip() {
    let h_x = make_turn_allin_hand("991010", "Hero11", "Ah Ad", "Vil11", "", "x\n".into());
    let h_x_rev = make_turn_allin_hand("991010", "Hero11", "Ah Ad", "Vil11", "Kh Kd", "xr\n".into());
    let mut h_sp1 =
        make_turn_allin_hand("991011", "Spacer11A", "5c 5d", "Spacer11B", "4c 4d", "sp1\n".into());
    h_sp1.hand_rec.dedup_key = 991_011;
    let mut h_sp2 =
        make_turn_allin_hand("991012", "Spacer11C", "6c 6d", "Spacer11D", "3c 3d", "sp2\n".into());
    h_sp2.hand_rec.dedup_key = 991_012;
    let mut h_y = make_turn_allin_hand("991013", "Hero11", "Ah Ad", "Vil11", "", "y\n".into());
    h_y.hand_rec.dedup_key = 991_013;

    // 1) Missing SQLite row for Hero11 with deferred chunk 2 on BOTH uploads; test both finish orders.
    for finish_a_first in [true, false] {
        let tmp = TempDir::new(if finish_a_first {
            "r9_p1_11_miss_afirst"
        } else {
            "r9_p1_11_miss_bfirst"
        });
        let db_p = tmp.0.join("p1_11.pddb");
        let hero_pid;
        {
            let mut db = Database::open_or_create(&db_p).unwrap();
            db.ingest_hands("u1_x.txt", vec![h_x.clone()], vec![]).unwrap();
            hero_pid = db.resolve_player_id(Room::PokerStars, "Hero11").unwrap().unwrap();
        }
        {
            let conn = rusqlite::Connection::open(db_p.join("meta.sqlite")).unwrap();
            conn.execute("DELETE FROM player_summary WHERE player_id = ?1", [hero_pid as i64])
                .unwrap();
        }
        {
            let mut db = Database::open_or_create(&db_p).unwrap();
            let u_a = db.begin_streaming_upload("ua.txt", IngestOptions::default()).unwrap();
            let u_b = db.begin_streaming_upload("ub.txt", IngestOptions::default()).unwrap();
            db.append_upload_chunk(u_a, vec![h_sp1.clone()], vec![]).unwrap();
            db.append_upload_chunk(u_b, vec![h_sp2.clone()], vec![]).unwrap();

            // Chunk 2 of A stays deferred (`h_y`: +1 new hand for Hero11).
            db.append_upload_chunk(u_a, vec![h_y.clone()], vec![]).unwrap();
            // Chunk 2 of B stays deferred (`h_x_rev`: EV overlay targeting SQLite Hand X!).
            db.append_upload_chunk(u_b, vec![h_x_rev.clone()], vec![]).unwrap();

            assert!(
                db.is_summary_dirty(),
                "deferred EV overlay targeting missing SQLite row must latch dirty immediately"
            );

            if finish_a_first {
                db.finish_streaming_upload(u_a).unwrap();
                db.finish_streaming_upload(u_b).unwrap();
            } else {
                db.finish_streaming_upload(u_b).unwrap();
                db.finish_streaming_upload(u_a).unwrap();
            }
            assert!(
                db.is_summary_dirty(),
                "summary_dirty must remain latched regardless of flush order (a_first={finish_a_first})"
            );
        }
        let healed = Database::open_or_create(&db_p).unwrap();
        assert!(!healed.is_summary_dirty());
        let rec = healed.get_player_summary(hero_pid).unwrap().unwrap();
        assert_eq!(rec.hands, 2);
        assert!((rec.net_bb_sum - 40.0).abs() < 1e-6);
        assert!((rec.ev_bb_sum - 39.0909).abs() < 0.002);
    }

    // 1b) Extra-flushed-hands race: SQLite row exists during deferred chunk 2, disappears BEFORE U_A
    //     flushes +1 hand (`h_y`); U_B flushing afterward must see SQLite 1 < 2 required hands and latch dirty!
    {
        let tmp = TempDir::new("r9_p1_11_extra_flushed_race");
        let db_p = tmp.0.join("p1_11_race.pddb");
        let hero_pid;
        {
            let mut db = Database::open_or_create(&db_p).unwrap();
            db.ingest_hands("u1_x.txt", vec![h_x.clone()], vec![]).unwrap();
            hero_pid = db.resolve_player_id(Room::PokerStars, "Hero11").unwrap().unwrap();
        }
        {
            let mut db = Database::open_or_create(&db_p).unwrap();
            let u_a = db.begin_streaming_upload("ua.txt", IngestOptions::default()).unwrap();
            let u_b = db.begin_streaming_upload("ub.txt", IngestOptions::default()).unwrap();
            db.append_upload_chunk(u_a, vec![h_sp1.clone()], vec![]).unwrap();
            db.append_upload_chunk(u_b, vec![h_sp2.clone()], vec![]).unwrap();
            db.append_upload_chunk(u_a, vec![h_y.clone()], vec![]).unwrap();
            db.append_upload_chunk(u_b, vec![h_x_rev.clone()], vec![]).unwrap();
            assert!(
                db.is_summary_dirty(),
                "deferred streaming chunks keep manifest.summary_dirty until finish"
            );
            {
                let conn = rusqlite::Connection::open(db_p.join("meta.sqlite")).unwrap();
                match conn.query_row(
                    "SELECT value FROM db_settings WHERE key = 'player_summary_dirty'",
                    [],
                    |r| r.get::<_, String>(0),
                ) {
                    Ok(v) => assert_ne!(v, "1", "healthy SQLite row must not dirty before DELETE"),
                    Err(rusqlite::Error::QueryReturnedNoRows) => {}
                    Err(e) => panic!("unexpected db_settings error: {e}"),
                }
                conn.execute("DELETE FROM player_summary WHERE player_id = ?1", [hero_pid as i64])
                    .unwrap();
            }

            db.finish_streaming_upload(u_a).unwrap();
            db.finish_streaming_upload(u_b).unwrap();
            assert!(
                db.is_summary_dirty(),
                "extra_flushed_hands_for_pid must detect missing Hand X despite U_A flushing +1 hand"
            );
        }
        let healed = Database::open_or_create(&db_p).unwrap();
        assert!(!healed.is_summary_dirty());
        let rec = healed.get_player_summary(hero_pid).unwrap().unwrap();
        assert_eq!(rec.hands, 2);
        assert!((rec.net_bb_sum - 40.0).abs() < 1e-6);
        assert!((rec.ev_bb_sum - 39.0909).abs() < 0.002);
    }

    // 1c) R10-P1-11: Reveal-after-finish ordering (A buffers Y and FINISHES before B even
    //     receives the reveal for X while X's SQLite row is missing).
    {
        let tmp = TempDir::new("r10_p1_11_reveal_after_finish");
        let db_p = tmp.0.join("p1_11_raf.pddb");
        let hero_pid;
        {
            let mut db = Database::open_or_create(&db_p).unwrap();
            db.ingest_hands("u1_x.txt", vec![h_x.clone()], vec![]).unwrap();
            hero_pid = db.resolve_player_id(Room::PokerStars, "Hero11").unwrap().unwrap();
        }
        {
            let conn = rusqlite::Connection::open(db_p.join("meta.sqlite")).unwrap();
            conn.execute("DELETE FROM player_summary WHERE player_id = ?1", [hero_pid as i64])
                .unwrap();
        }
        {
            let mut db = Database::open_or_create(&db_p).unwrap();
            let u_a = db.begin_streaming_upload("ua.txt", IngestOptions::default()).unwrap();
            let u_b = db.begin_streaming_upload("ub.txt", IngestOptions::default()).unwrap();
            db.append_upload_chunk(u_a, vec![h_sp1.clone()], vec![]).unwrap();
            db.append_upload_chunk(u_b, vec![h_sp2.clone()], vec![]).unwrap();

            // A buffers Y and finishes BEFORE B receives X's reveal; SQLite now has only Y (1 row).
            db.append_upload_chunk(u_a, vec![h_y.clone()], vec![]).unwrap();
            db.finish_streaming_upload(u_a).unwrap();

            // Now B receives X's reveal and finishes: must detect live count 2 > SQLite 1!
            db.append_upload_chunk(u_b, vec![h_x_rev.clone()], vec![]).unwrap();
            assert!(
                db.is_summary_dirty(),
                "R10-P1-11: B receiving reveal after A finished must immediately flag dirty"
            );
            db.finish_streaming_upload(u_b).unwrap();
            assert!(
                db.is_summary_dirty(),
                "R10-P1-11: summary_dirty must remain latched after B finishes"
            );
        }
        let healed = Database::open_or_create(&db_p).unwrap();
        assert!(!healed.is_summary_dirty());
        let rec = healed.get_player_summary(hero_pid).unwrap().unwrap();
        assert_eq!(rec.hands, 2);
        assert!((rec.net_bb_sum - 40.0).abs() < 1e-6);
        assert!((rec.ev_bb_sum - 39.0909).abs() < 0.002);
    }
    for finish_a_first in [true, false] {
        let tmp = TempDir::new(if finish_a_first {
            "r9_p1_11_ok_afirst"
        } else {
            "r9_p1_11_ok_bfirst"
        });
        let db_p = tmp.0.join("p1_11_ok.pddb");
        let mut db = Database::open_or_create(&db_p).unwrap();
        db.ingest_hands("u1_x.txt", vec![h_x.clone()], vec![]).unwrap();
        let hero_pid = db.resolve_player_id(Room::PokerStars, "Hero11").unwrap().unwrap();

        let u_a = db.begin_streaming_upload("ua.txt", IngestOptions::default()).unwrap();
        let u_b = db.begin_streaming_upload("ub.txt", IngestOptions::default()).unwrap();
        db.append_upload_chunk(u_a, vec![h_sp1.clone()], vec![]).unwrap();
        db.append_upload_chunk(u_b, vec![h_sp2.clone()], vec![]).unwrap();
        db.append_upload_chunk(u_a, vec![h_y.clone()], vec![]).unwrap();
        db.append_upload_chunk(u_b, vec![h_x_rev.clone()], vec![]).unwrap();

        assert!(
            db.is_summary_dirty(),
            "deferred streaming chunks keep manifest.summary_dirty until finish"
        );
        {
            let conn = rusqlite::Connection::open(db_p.join("meta.sqlite")).unwrap();
            match conn.query_row(
                "SELECT value FROM db_settings WHERE key = 'player_summary_dirty'",
                [],
                |r| r.get::<_, String>(0),
            ) {
                Ok(v) => assert_ne!(
                    v, "1",
                    "healthy SQLite row must NOT falsely dirty on deferred EV chunk"
                ),
                Err(rusqlite::Error::QueryReturnedNoRows) => {}
                Err(e) => panic!("unexpected db_settings error: {e}"),
            }
        }
        if finish_a_first {
            db.finish_streaming_upload(u_a).unwrap();
            db.finish_streaming_upload(u_b).unwrap();
        } else {
            db.finish_streaming_upload(u_b).unwrap();
            db.finish_streaming_upload(u_a).unwrap();
        }
        assert!(
            !db.is_summary_dirty(),
            "healthy two-upload concurrent flush must clear dirty cleanly (a_first={finish_a_first})"
        );
        let rec = db.get_player_summary(hero_pid).unwrap().unwrap();
        assert_eq!(rec.hands, 2);
        assert!((rec.net_bb_sum - 40.0).abs() < 1e-6);
        assert!((rec.ev_bb_sum - 39.0909).abs() < 0.002);
    }

    // 3) R9-P2-01: EV_OVERLAY_FLAG_TOO_MANY_PLAYERS survives EV overlay merge & reopen cleanly.
    {
        let tmp = TempDir::new("r9_p2_01_ev_overlay");
        let db_p = tmp.0.join("ev_too_many.pddb");
        let hole_strs = [
            "Ah Ad", "Kh Kd", "Qh Qd", "Jh Jd", "Th Td", "9h 9d", "7h 7d", "6h 6d", "5h 5d",
            "8c 8s", "As Ac",
        ];
        let u = UNIT_SCALE;
        let mut bs = BoardSet::EMPTY;
        bs.set_board(
            0,
            &["2c", "3c", "4c", "Kc", "Qc"]
                .iter()
                .map(|c| Card::parse(c).unwrap())
                .collect::<Vec<_>>(),
        );
        let mk_11 = |reveal_s11: bool| {
            let mut seats = Vec::with_capacity(11);
            let mut events = Vec::new();
            for (i, hc) in hole_strs.iter().enumerate() {
                let s = (i + 1) as u8;
                let st_stack = if i == 10 { 5 * u } else { 100 * u };
                let cards = if i == 10 && !reveal_s11 { "" } else { hc };
                seats.push(RawSeat {
                    seat_no: s,
                    player_name: format!("P{s}"),
                    starting_stack: st_stack,
                    bounty: 0,
                    hole_cards: HoleCards::parse_tokens(cards),
                    is_hero: i == 0,
                    is_sitting_out: false,
                    showed_hand: !cards.is_empty(),
                    mucked_hand: false,
                });
            }
            events.push(RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, 5 * u));
            events.push(RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, 10 * u));
            for i in 2..11 {
                let s = (i + 1) as u8;
                if i == 10 {
                    events.push(RawEvent {
                        actor_seat: s,
                        street: Street::Preflop,
                        action: ActionKind::AllIn,
                        amount: 5 * u,
                        is_raise_to: false,
                        is_allin_marked: true,
                        board_idx: 0,
                        time_ms: 0,
                        synthesized: false,
                    });
                } else {
                    events.push(RawEvent::simple(s, Street::Preflop, ActionKind::Call, 10 * u));
                }
            }
            events.push(RawEvent::simple(1, Street::Preflop, ActionKind::Call, 5 * u));
            events.push(RawEvent::simple(2, Street::Preflop, ActionKind::Check, 0));
            for st in [Street::Flop, Street::Turn, Street::River] {
                for i in 0..10 {
                    events.push(RawEvent::simple((i + 1) as u8, st, ActionKind::Check, 0));
                }
            }
            events.push(RawEvent::simple(11, Street::Showdown, ActionKind::Collect, 55 * u));
            events.push(RawEvent::simple(10, Street::Showdown, ActionKind::Collect, 50 * u));
            let mut ch = canonicalize_and_verify(
                RawParsedHand {
                    room: Room::PokerStars,
                    room_hand_id: "991099".into(),
                    tournament_id: None,
                    table_name: "11Max".into(),
                    game_type: GameType::Nlh,
                    format: GameFormat::Cash,
                    currency: Currency::Usd,
                    table_max: 11,
                    button_seat: 11,
                    timestamp_utc: 1_797_200_300,
                    sb_units: 5 * u,
                    bb_units: 10 * u,
                    ante_units: 0,
                    straddle_units: 0,
                    buyin_cents: 0,
                    bounty_pool_cents: 0,
                    buyin_currency: Currency::Usd,
                    buyin_known: false,
                    tournament_level: 0,
                    rake_units: 0,
                    splash_fee_units: 0,
                    splash_dropped_units: 0,
                    jackpot_units: 0,
                    cashout_fee_units: 0,
                    total_pot_reported: Some(105 * u),
                    is_rit: false,
                    is_two_boards: false,
                    is_bomb_pot: false,
                    fixed_short_bb: false,
                    seats,
                    events,
                    boards: bs.clone(),
                    raw_text: String::new(),
                },
                if reveal_s11 { 991_099 } else { 991_098 },
                1,
            )
            .unwrap();
            let _ = pd_equity::compute_allin_ev_in_place(&mut ch);
            ch
        };

        let mut h_hidden = mk_11(false);
        // Simulate a pre-flag stored segment before EV overlay merge sets ALLIN_EV_TOO_MANY_PLAYERS.
        h_hidden.hand_rec.flags &= !hand_flags::ALLIN_EV_TOO_MANY_PLAYERS;
        assert_eq!(h_hidden.hand_rec.flags & hand_flags::ALLIN_EV_TOO_MANY_PLAYERS, 0);
        let h_full = mk_11(true);
        assert_ne!(h_full.hand_rec.flags & hand_flags::ALLIN_EV_TOO_MANY_PLAYERS, 0);
        let dedup_key = h_hidden.hand_rec.dedup_key;

        {
            let mut db = Database::open_or_create(&db_p).unwrap();
            db.ingest_hands("u1.txt", vec![h_hidden], vec![]).unwrap();
            db.ingest_hands("u2.txt", vec![h_full], vec![]).unwrap();
            let stored = db.get_hand_by_dedup_key(dedup_key).unwrap().unwrap();
            assert_ne!(
                stored.hand.flags & hand_flags::ALLIN_EV_TOO_MANY_PLAYERS,
                0,
                "EV overlay merge must set ALLIN_EV_TOO_MANY_PLAYERS on stored hand"
            );
        }
        let reopened = Database::open_read_only(&db_p).unwrap();
        let stored_ro = reopened.get_hand_by_dedup_key(dedup_key).unwrap().unwrap();
        assert_ne!(
            stored_ro.hand.flags & hand_flags::ALLIN_EV_TOO_MANY_PLAYERS,
            0,
            "ALLIN_EV_TOO_MANY_PLAYERS must persist across reopen in ev_overlay.log"
        );
    }
}

#[test]
fn r11_domain1_real_db_ingest_reopen_ev_roundtrip_parity() {
    let dir = TempDir::new("r11_ev_roundtrip");
    let db_p = dir.0.join("ev_roundtrip_db");
        let u = UNIT_SCALE;

        let parse_cards = |s: &str| -> Vec<Card> {
            s.split_whitespace()
                .map(|c| Card::parse(c).unwrap())
                .collect()
        };
        let mk_seat = |seat_no: u8, name: &str, stack: i64, cards: &str| RawSeat {
            seat_no,
            player_name: name.into(),
            starting_stack: stack,
            bounty: 0,
            hole_cards: HoleCards::parse_tokens(cards),
            is_hero: seat_no == 1,
            is_sitting_out: false,
            showed_hand: true,
            mucked_hand: false,
        };

        // (a) 3-layer tied partial-net hand (r10_p1_08 style): stacks 10k/20k/30k/30k, rake 600.
        let mut h_a = {
            let mut bs = BoardSet::EMPTY;
            bs.set_board(0, &parse_cards("2c 7d 9h Js 4s"));
            canonicalize_and_verify(
                RawParsedHand {
                    room: Room::PokerStars,
                    room_hand_id: "992001".into(),
                    tournament_id: None,
                    table_name: "Ev3Layer".into(),
                    game_type: GameType::Nlh,
                    format: GameFormat::Cash,
                    currency: Currency::Usd,
                    table_max: 6,
                    button_seat: 1,
                    timestamp_utc: 1_797_310_001,
                    sb_units: 500,
                    bb_units: 1_000,
                    ante_units: 0,
                    straddle_units: 0,
                    buyin_cents: 0,
                    bounty_pool_cents: 0,
                    buyin_currency: Currency::Usd,
                    buyin_known: false,
                    tournament_level: 0,
                    rake_units: 600,
                    splash_fee_units: 0,
                    splash_dropped_units: 0,
                    jackpot_units: 0,
                    cashout_fee_units: 0,
                    total_pot_reported: Some(90_000),
                    is_rit: false,
                    is_two_boards: false,
                    is_bomb_pot: false,
                    fixed_short_bb: false,
                    seats: vec![
                        mk_seat(1, "A1", 10_000, "5c 6d"),
                        mk_seat(2, "A2", 20_000, "5d 6c"),
                        mk_seat(3, "A3", 30_000, "As Ks"),
                        mk_seat(4, "A4", 30_000, "Ad Kd"),
                    ],
                    events: vec![
                        RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, 500),
                        RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, 1_000),
                        RawEvent {
                            actor_seat: 3,
                            street: Street::Preflop,
                            action: ActionKind::Raise,
                            amount: 30_000,
                            is_raise_to: true,
                            is_allin_marked: true,
                            board_idx: 0,
                            time_ms: 0,
                            synthesized: false,
                        },
                        RawEvent {
                            actor_seat: 4,
                            street: Street::Preflop,
                            action: ActionKind::Call,
                            amount: 30_000,
                            is_raise_to: false,
                            is_allin_marked: true,
                            board_idx: 0,
                            time_ms: 0,
                            synthesized: false,
                        },
                        RawEvent {
                            actor_seat: 1,
                            street: Street::Preflop,
                            action: ActionKind::Call,
                            amount: 9_500,
                            is_raise_to: false,
                            is_allin_marked: true,
                            board_idx: 0,
                            time_ms: 0,
                            synthesized: false,
                        },
                        RawEvent {
                            actor_seat: 2,
                            street: Street::Preflop,
                            action: ActionKind::Call,
                            amount: 19_000,
                            is_raise_to: false,
                            is_allin_marked: true,
                            board_idx: 0,
                            time_ms: 0,
                            synthesized: false,
                        },
                        RawEvent::simple(3, Street::Showdown, ActionKind::Collect, 44_700),
                        RawEvent::simple(4, Street::Showdown, ActionKind::Collect, 44_700),
                    ],
                    boards: bs,
                    raw_text: "*** SUMMARY ***\nTotal pot $9.00 Main pot $3.98. Side pot $2.98 | Rake $0.06\n".into(),
                },
                992_001,
                1,
            )
            .unwrap()
        };
        assert_eq!(h_a.accounting.declared_net_layers, vec![39_800, 29_800, 19_800]);
        assert!(pd_equity::compute_allin_ev_in_place(&mut h_a));

        // (b) 4-layer 5-player Main-only $4.90 hand (r11_p1_08): stacks 10k/20k/30k/40k/40k, rake 5k.
        let mut h_b = {
            let mut bs = BoardSet::EMPTY;
            bs.set_board(0, &parse_cards("As Ks Qh 8d 6c"));
            canonicalize_and_verify(
                RawParsedHand {
                    room: Room::PokerStars,
                    room_hand_id: "992002".into(),
                    tournament_id: None,
                    table_name: "Ev4LayerMain".into(),
                    game_type: GameType::Nlh,
                    format: GameFormat::Cash,
                    currency: Currency::Usd,
                    table_max: 6,
                    button_seat: 1,
                    timestamp_utc: 1_797_310_002,
                    sb_units: 5_000,
                    bb_units: 10_000,
                    ante_units: 0,
                    straddle_units: 0,
                    buyin_cents: 0,
                    bounty_pool_cents: 0,
                    buyin_currency: Currency::Usd,
                    buyin_known: false,
                    tournament_level: 0,
                    rake_units: 5_000,
                    splash_fee_units: 0,
                    splash_dropped_units: 0,
                    jackpot_units: 0,
                    cashout_fee_units: 0,
                    total_pot_reported: Some(140_000),
                    is_rit: false,
                    is_two_boards: false,
                    is_bomb_pot: false,
                    fixed_short_bb: false,
                    seats: vec![
                        mk_seat(1, "B1", 10_000, "2s 3s"),
                        mk_seat(2, "B2", 20_000, "Ah Ad"),
                        mk_seat(3, "B3", 30_000, "7d 4c"),
                        mk_seat(4, "B4", 40_000, "Kc Qc"),
                        mk_seat(5, "B5", 40_000, "4d 5d"),
                    ],
                    events: vec![
                        RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, 5_000),
                        RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, 10_000),
                        RawEvent {
                            actor_seat: 3,
                            street: Street::Preflop,
                            action: ActionKind::Raise,
                            amount: 30_000,
                            is_raise_to: true,
                            is_allin_marked: true,
                            board_idx: 0,
                            time_ms: 0,
                            synthesized: false,
                        },
                        RawEvent {
                            actor_seat: 4,
                            street: Street::Preflop,
                            action: ActionKind::Raise,
                            amount: 40_000,
                            is_raise_to: true,
                            is_allin_marked: true,
                            board_idx: 0,
                            time_ms: 0,
                            synthesized: false,
                        },
                        RawEvent {
                            actor_seat: 5,
                            street: Street::Preflop,
                            action: ActionKind::Call,
                            amount: 40_000,
                            is_raise_to: false,
                            is_allin_marked: true,
                            board_idx: 0,
                            time_ms: 0,
                            synthesized: false,
                        },
                        RawEvent {
                            actor_seat: 1,
                            street: Street::Preflop,
                            action: ActionKind::Call,
                            amount: 5_000,
                            is_raise_to: false,
                            is_allin_marked: true,
                            board_idx: 0,
                            time_ms: 0,
                            synthesized: false,
                        },
                        RawEvent {
                            actor_seat: 2,
                            street: Street::Preflop,
                            action: ActionKind::Call,
                            amount: 10_000,
                            is_raise_to: false,
                            is_allin_marked: true,
                            board_idx: 0,
                            time_ms: 0,
                            synthesized: false,
                        },
                        RawEvent::simple(2, Street::Showdown, ActionKind::Collect, 88_000),
                        RawEvent::simple(4, Street::Showdown, ActionKind::Collect, 47_000),
                    ],
                    boards: bs,
                    raw_text: "*** SUMMARY ***\nTotal pot $14.00 Main pot $4.90 | Rake $0.50\n".into(),
                },
                992_002,
                1,
            )
            .unwrap()
        };
        assert_eq!(h_b.accounting.declared_net_layers[0], 49_000);
        assert_eq!(h_b.accounting.declared_net_layers[1], 39_000);
        assert!(pd_equity::compute_allin_ev_in_place(&mut h_b));

        // (c) WPN 3-way mixed gross hand (r11_p1_02): stacks 1u/2u/2u, gross 3u/2u, rake 0.25u -> net 2.85u/1.90u.
        let mut h_c = {
            let mut bs = BoardSet::EMPTY;
            bs.set_board(0, &parse_cards("2c 7d 9h Js 4s"));
            canonicalize_and_verify(
                RawParsedHand {
                    room: Room::Wpn,
                    room_hand_id: "992003".into(),
                    tournament_id: None,
                    table_name: "EvWpnMix".into(),
                    game_type: GameType::Nlh,
                    format: GameFormat::Cash,
                    currency: Currency::Usd,
                    table_max: 6,
                    button_seat: 1,
                    timestamp_utc: 1_797_310_003,
                    sb_units: 500,
                    bb_units: 1_000,
                    ante_units: 0,
                    straddle_units: 0,
                    buyin_cents: 0,
                    bounty_pool_cents: 0,
                    buyin_currency: Currency::Usd,
                    buyin_known: false,
                    tournament_level: 0,
                    rake_units: 2_500,
                    splash_fee_units: 0,
                    splash_dropped_units: 0,
                    jackpot_units: 0,
                    cashout_fee_units: 0,
                    total_pot_reported: Some(5 * u),
                    is_rit: false,
                    is_two_boards: false,
                    is_bomb_pot: false,
                    fixed_short_bb: false,
                    seats: vec![
                        mk_seat(1, "W1", u, "Ad As"),
                        mk_seat(2, "W2", 2 * u, "Kh Kd"),
                        mk_seat(3, "W3", 2 * u, "Qc Qd"),
                    ],
                    events: vec![
                        RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 500),
                        RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, 1_000),
                        RawEvent {
                            actor_seat: 1,
                            street: Street::Preflop,
                            action: ActionKind::Raise,
                            amount: u,
                            is_raise_to: true,
                            is_allin_marked: true,
                            board_idx: 0,
                            time_ms: 0,
                            synthesized: false,
                        },
                        RawEvent {
                            actor_seat: 2,
                            street: Street::Preflop,
                            action: ActionKind::Raise,
                            amount: 2 * u,
                            is_raise_to: true,
                            is_allin_marked: true,
                            board_idx: 0,
                            time_ms: 0,
                            synthesized: false,
                        },
                        RawEvent {
                            actor_seat: 3,
                            street: Street::Preflop,
                            action: ActionKind::Call,
                            amount: 2 * u - 1_000,
                            is_raise_to: false,
                            is_allin_marked: true,
                            board_idx: 0,
                            time_ms: 0,
                            synthesized: false,
                        },
                        RawEvent::simple(1, Street::Showdown, ActionKind::Collect, 28_500),
                        RawEvent::simple(2, Street::Showdown, ActionKind::Collect, 19_000),
                    ],
                    boards: bs,
                    raw_text: "W1 collected   $3.00 from main pot\nW2\tcollected $2.00 from pot\n*** SUMMARY ***\nTotal pot $5.00 Main pot $2.85 | Rake $0.25\n".into(),
                },
                992_003,
                1,
            )
            .unwrap()
        };
        assert_eq!(h_c.accounting.declared_net_layers, vec![28_500, 19_000]);
        assert!(pd_equity::compute_allin_ev_in_place(&mut h_c));

        let expected: Vec<_> = [&h_a, &h_b, &h_c]
            .into_iter()
            .map(|h| {
                let evs: Vec<(u8, i64)> = h
                    .players
                    .iter()
                    .map(|p| (p.rec.seat_no, p.rec.ev_net_units))
                    .collect();
                (h.hand_rec.dedup_key, evs)
            })
            .collect();

        {
            let mut db = Database::open_or_create(&db_p).unwrap();
            let res = db.ingest_hands("roundtrip.txt", vec![h_a, h_b, h_c], vec![]).unwrap();
            assert_eq!(res.hands_inserted, 3);
            assert_eq!(res.hands_quarantined, 0);
        }

        let ro = Database::open_read_only(&db_p).unwrap();
        for (dk, exp_evs) in expected {
            let stored = ro.get_hand_by_dedup_key(dk).unwrap().unwrap();
            assert_ne!(stored.hand.flags & hand_flags::HAS_ALLIN_EQUITY, 0);
            let got_evs: Vec<(u8, i64)> = stored
                .players
                .iter()
                .map(|p| (p.seat_no, p.ev_net_units))
                .collect();
            assert_eq!(got_evs, exp_evs, "DB roundtrip EV mismatch for dedup_key={dk:#x}");
        }
}

#[test]
fn r12_domain2_storage_raw_text_reopen_recomputed_ev_parity() {
    let dir = std::env::temp_dir().join(format!(
        "pd_r12_st_reopen_ev_{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let db_p = dir.join("ev_raw_reopen.pddb");

    // 7 non-trivial strict 4-layer Main-only PokerStars raw-text variants (`$1/$2/$3/$4/$4`,
    // layers `$5.00/$4.00/$3.00/$2.00` net `$4.90/$3.85/$2.85/$1.90`, Turn all-in -> exact EV)
    // plus the R12-P1-13 tied `$6.75/$6.72` variant.
    let board_strict = "[9s 7d 6c] [2h]";
    let mk_turn_4layer = |id: u64,
                          board_flop: &str,
                          board_turn: &str,
                          board_river: &str,
                          cards: [&str; 5],
                          collects: [(u8, &str); 5],
                          rake_s: &str| {
        let mut s = format!(
            "PokerStars Hand #{id}: Hold'em No Limit ($0.25/$0.50 USD) - 2026/12/15 10:00:{ts_sec:02} UTC\n\
             Table 'R12ReopenEV' 6-max Seat #5 is the button\n\
             Seat 1: P1 ($1.00 in chips)\n\
             Seat 2: P2 ($2.00 in chips)\n\
             Seat 3: P3 ($3.00 in chips)\n\
             Seat 4: P4 ($4.00 in chips)\n\
             Seat 5: P5 ($4.00 in chips)\n\
             P1: posts small blind $0.25\n\
             P2: posts big blind $0.50\n\
             *** HOLE CARDS ***\n\
             P3: calls $0.50\n\
             P4: calls $0.50\n\
             P5: calls $0.50\n\
             P1: calls $0.25\n\
             P2: checks\n\
             *** FLOP *** {board_flop}\n\
             P1: checks\n\
             P2: checks\n\
             P3: checks\n\
             P4: checks\n\
             P5: checks\n\
             *** TURN *** {board_flop} {board_turn}\n\
             P1: bets $0.50 and is all-in\n\
             P2: raises $1.00 to $1.50 and is all-in\n\
             P3: raises $1.00 to $2.50 and is all-in\n\
             P4: raises $1.00 to $3.50 and is all-in\n\
             P5: calls $3.50 and is all-in\n\
             *** RIVER *** {board_river}\n\
             *** SHOW DOWN ***\n\
             P1: shows [{c0}]\n\
             P2: shows [{c1}]\n\
             P3: shows [{c2}]\n\
             P4: shows [{c3}]\n\
             P5: shows [{c4}]\n",
            ts_sec = (id % 50) + 1,
            c0 = cards[0],
            c1 = cards[1],
            c2 = cards[2],
            c3 = cards[3],
            c4 = cards[4],
        );
        for (seat_no, col_s) in collects {
            if !col_s.is_empty() {
                s.push_str(&format!("P{seat_no} collected {col_s} from pot\n"));
            }
        }
        s.push_str(&format!(
            "*** SUMMARY ***\nTotal pot $14.00 Main pot $4.90. | Rake {rake_s}\n"
        ));
        s
    };

    let _ = board_strict;
    let r1 = "As Ah";
    let r2 = "Ks Kh";
    let r3 = "Qs Qh";
    let r4 = "Js Jh";
    let r5 = "3c 4s";

    let raw_hands: Vec<String> = vec![
        // 1: (P1, P2, P3, P4)
        mk_turn_4layer(993_001, "[9s 7d 6c]", "[2h]", "[9s 7d 6c 2h] [2d]", [r1, r2, r3, r4, r5], [(1, "$4.90"), (2, "$3.85"), (3, "$2.85"), (4, "$1.90"), (5, "")], "$0.50"),
        // 2: (P1, P2, P4, P4)
        mk_turn_4layer(993_002, "[9s 7d 6c]", "[2h]", "[9s 7d 6c 2h] [2d]", [r1, r2, r4, r3, r5], [(1, "$4.90"), (2, "$3.85"), (4, "$4.75"), (3, ""), (5, "")], "$0.50"),
        // 3: (P1, P3, P3, P4)
        mk_turn_4layer(993_003, "[9s 7d 6c]", "[2h]", "[9s 7d 6c 2h] [2d]", [r1, r4, r2, r3, r5], [(1, "$4.90"), (3, "$6.70"), (4, "$1.90"), (2, ""), (5, "")], "$0.50"),
        // 4: (P1, P4, P4, P4)
        mk_turn_4layer(993_004, "[9s 7d 6c]", "[2h]", "[9s 7d 6c 2h] [2d]", [r1, r3, r4, r2, r5], [(1, "$4.90"), (4, "$8.60"), (2, ""), (3, ""), (5, "")], "$0.50"),
        // 5: (P2, P2, P3, P4)
        mk_turn_4layer(993_005, "[9s 7d 6c]", "[2h]", "[9s 7d 6c 2h] [2d]", [r4, r1, r2, r3, r5], [(2, "$8.75"), (3, "$2.85"), (4, "$1.90"), (1, ""), (5, "")], "$0.50"),
        // 6: (P2, P2, P4, P4)
        mk_turn_4layer(993_006, "[9s 7d 6c]", "[2h]", "[9s 7d 6c 2h] [2d]", [r3, r1, r4, r2, r5], [(2, "$8.75"), (4, "$4.75"), (1, ""), (3, ""), (5, "")], "$0.50"),
        // 7: (P3, P3, P3, P4)
        mk_turn_4layer(993_007, "[9s 7d 6c]", "[2h]", "[9s 7d 6c 2h] [2d]", [r3, r4, r1, r2, r5], [(3, "$11.60"), (4, "$1.90"), (1, ""), (2, ""), (5, "")], "$0.50"),
        // 8: R12-P1-13 tied P4=$6.75 / P5=$6.72 across all 4 layers
        mk_turn_4layer(993_008, "[As Kh Qh]", "[7d]", "[As Kh Qh 7d] [2s]", ["4s 6c", "Th 2d", "5c 6h", "Kc Qc", "Kd Qd"], [(4, "$6.75"), (5, "$6.72"), (1, ""), (2, ""), (3, "")], "$0.53"),
    ];

    let mut dks = Vec::with_capacity(raw_hands.len());
    let mut canonicals = Vec::with_capacity(raw_hands.len());
    for (idx, txt) in raw_hands.iter().enumerate() {
        let parsed = pd_parsers::parse_hand_auto(txt).unwrap();
        let mut ch = pd_model::canonicalize_and_verify(parsed, (idx as u64) + 1, 1).unwrap();
        assert_eq!(ch.accounting.declared_net_layers.len(), 4);
        assert!(pd_equity::compute_allin_ev_in_place(&mut ch));
        dks.push(ch.hand_rec.dedup_key);
        canonicals.push(ch);
    }

    {
        let mut db = Database::open_or_create(&db_p).unwrap();
        let res = db.ingest_hands("r12_reopen_ev.txt", canonicals, vec![]).unwrap();
        assert_eq!(res.hands_inserted, 8);
        assert_eq!(res.hands_quarantined, 0);
    }

    let ro = Database::open_read_only(&db_p).unwrap();
    for dk in dks {
        let stored = ro.get_hand_by_dedup_key(dk).unwrap().unwrap();
        assert!(!stored.raw_text.is_empty());
        assert_ne!(stored.hand.flags & hand_flags::HAS_ALLIN_EQUITY, 0);
        let parsed_re = pd_parsers::parse_hand_auto(&stored.raw_text).unwrap();
        let mut recomputed =
            pd_model::canonicalize_and_verify(parsed_re, stored.hand.hand_uid, 1).unwrap();
        assert!(pd_equity::compute_allin_ev_in_place(&mut recomputed));
        let stored_evs: Vec<(u8, i64)> = stored
            .players
            .iter()
            .map(|p| (p.seat_no, p.ev_net_units))
            .collect();
        let rec_evs: Vec<(u8, i64)> = recomputed
            .players
            .iter()
            .map(|p| (p.rec.seat_no, p.rec.ev_net_units))
            .collect();
        assert_eq!(
            stored_evs, rec_evs,
            "reopened raw_text -> recomputed EV mismatch for dedup_key={dk:#x}"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn r14_storage_config_ro_manifest_and_checked_csr() {
    use pd_storage::GlobalConfigStore;

    // 1. R13-P2-02: Unsuccessful alias update / batch folder update must NOT persist orphan folders.
    let tmp = TempDir::new("r14_storage");
    let cfg_path = tmp.0.join("cfg.sqlite");
    {
        let mut cfg = GlobalConfigStore::open_or_create(&cfg_path).unwrap();
        assert!(!cfg
            .update_alias_with_folder(999_999, "Ghost", "[1]", Some("GhostDir"))
            .unwrap());
        assert!(
            cfg.list_alias_folders().unwrap().is_empty(),
            "R13-P2-02 failed update_alias_with_folder must not persist GhostDir"
        );
        assert_eq!(
            cfg.set_aliases_folder_batch(&[999_999], "BatchGhostDir")
                .unwrap(),
            0
        );
        assert!(
            cfg.list_alias_folders().unwrap().is_empty(),
            "R13-P2-02 empty set_aliases_folder_batch must not persist BatchGhostDir"
        );

        let rec = cfg.upsert_alias("RealAlias", "[1]").unwrap();
        assert!(cfg
            .update_alias_with_folder(rec.alias_id, "RealAlias", "[1]", Some("RealDir"))
            .unwrap());
        assert_eq!(cfg.list_alias_folders().unwrap(), vec!["RealDir".to_string()]);
    }

    // 2. R13-P2-03: Legacy manifest opened read-only must derive ev_overlay_backfill_pending in memory
    //    without touching manifest.json on disk, while clean manifest reports false.
    let ro_db_path = tmp.0.join("r14_ro_manifest.pddb");
    let alpha_pid;
    {
        let mut db = Database::open_or_create(&ro_db_path).unwrap();
        db.ingest_hands(
            "hidden.txt",
            vec![make_turn_allin_hand(
                "994001",
                "Hero",
                "Ah Ad",
                "Villain",
                "",
                "PokerStars Hand #994001 hidden\n".into(),
            )],
            vec![],
        )
        .unwrap();
        db.ingest_hands(
            "reveal.txt",
            vec![make_turn_allin_hand(
                "994001",
                "Hero",
                "Ah Ad",
                "Villain",
                "Kh Kd",
                "PokerStars Hand #994001 reveal\n".into(),
            )],
            vec![],
        )
        .unwrap();
        alpha_pid = db.resolve_player_id(Room::PokerStars, "Hero").unwrap().unwrap();
    }
    let manifest_p = ro_db_path.join("manifest.json");
    let mut mf: serde_json::Value = serde_json::from_slice(&fs::read(&manifest_p).unwrap()).unwrap();
    if let Some(obj) = mf.as_object_mut() {
        obj.remove("ev_overlay_committed_count");
        obj.remove("ev_overlay_backfill_pending");
    }
    let legacy_bytes = serde_json::to_vec_pretty(&mf).unwrap();
    fs::write(&manifest_p, &legacy_bytes).unwrap();
    {
        let ro = Database::open_read_only(&ro_db_path).unwrap();
        assert!(
            ro.has_ev_overlay_backfill_pending(),
            "R13-P2-03 legacy RO DB with live card overlay and missing ev_overlay_committed_count must report pending=true"
        );
        assert_eq!(
            fs::read(&manifest_p).unwrap(),
            legacy_bytes,
            "R13-P2-03 read-only open must not mutate manifest.json on disk"
        );
    }
    {
        let mut rw = Database::open_or_create(&ro_db_path).unwrap();
        rw.compact_segments().unwrap();
    }
    {
        let ro_clean = Database::open_read_only(&ro_db_path).unwrap();
        assert!(
            !ro_clean.has_ev_overlay_backfill_pending(),
            "R13-P2-03 clean compacted RO DB must report pending=false"
        );
    }

    // 3. R13-P2-05: Unbounded time-window hand counts use checked CSR and fail on corrupt player_csr.idx.
    {
        let ro_ok = Database::open_read_only(&ro_db_path).unwrap();
        assert_eq!(
            ro_ok.count_player_hands_in_time_window(alpha_pid, None, None).unwrap(),
            1
        );
        assert_eq!(
            ro_ok
                .count_player_hands_in_time_windows(alpha_pid, &[(None, None)])
                .unwrap(),
            1
        );
    }
    let seg = first_seg_dir(&ro_db_path);
    let idx_p = seg.join("player_csr.idx");
    let mut idx_bytes = fs::read(&idx_p).unwrap();
    let pid_le = alpha_pid.to_le_bytes();
    for chunk in idx_bytes.chunks_exact_mut(24) {
        if chunk[..8] == pid_le {
            chunk[16..20].fill(0);
        }
    }
    fs::write(&idx_p, &idx_bytes).unwrap();
    let ro_bad = Database::open_read_only(&ro_db_path).unwrap();
    assert!(
        ro_bad
            .count_player_hands_in_time_window(alpha_pid, None, None)
            .is_err(),
        "R13-P2-05 count_player_hands_in_time_window(None, None) must fail on corrupt CSR"
    );
    assert!(
        ro_bad
            .count_player_hands_in_time_windows(alpha_pid, &[(None, None)])
            .is_err(),
        "R13-P2-05 count_player_hands_in_time_windows(&[(None, None)]) must fail on corrupt CSR"
    );
}

#[test]
fn r15_storage_lightweight_pending_and_alias_helpers() {
    use pd_storage::{parse_alias_members_array, parse_room_str, resolve_alias_member_room};

    // 1. Shared strict alias validation & portable room resolution (R14-P2-01, R14-P2-02)
    assert_eq!(parse_room_str("PokerStars"), Some(Room::PokerStars));
    assert_eq!(parse_room_str("ps"), Some(Room::PokerStars));
    assert_eq!(parse_room_str("GG"), Some(Room::GGPoker));
    assert_eq!(parse_room_str("unknown_room_xyz"), None);

    let ok_portable = parse_alias_members_array(
        "Port",
        r#"[{"room":"pokerstars","player_name":"CliHero"},{"player_id":7}]"#,
    )
    .unwrap();
    assert_eq!(ok_portable.len(), 2);
    assert_eq!(
        resolve_alias_member_room(ok_portable[0].as_object().unwrap()),
        Some(Room::PokerStars)
    );

    for bad in [
        "{bad json",
        "123",
        "[\"raw_string\"]",
        "[{\"player_id\":\"bad\"}]",
        "[{}]",
    ] {
        assert!(
            parse_alias_members_array("BadAlias", bad).is_err(),
            "malformed members_json `{bad}` must fail closed"
        );
    }

    // 2. Legacy manifest without ev_overlay_committed_count/pending consistently reports
    //    ev_overlay_backfill_pending=true across open_read_only, read_lightweight_summary,
    //    AND peek_manifest_meta (R14-P2-04), then returns false after compaction.
    let tmp = TempDir::new("r15_lw_pending");
    let db_path = tmp.0.join("r15_lw_ev.pddb");
    {
        let mut db = Database::open_or_create(&db_path).unwrap();
        db.ingest_hands(
            "h.txt",
            vec![make_turn_allin_hand(
                "995001",
                "Hero",
                "Ah Ad",
                "Villain",
                "",
                "PokerStars Hand #995001 hidden\n".into(),
            )],
            vec![],
        )
        .unwrap();
        db.ingest_hands(
            "r.txt",
            vec![make_turn_allin_hand(
                "995001",
                "Hero",
                "Ah Ad",
                "Villain",
                "Kh Kd",
                "PokerStars Hand #995001 reveal\n".into(),
            )],
            vec![],
        )
        .unwrap();
    }
    let manifest_p = db_path.join("manifest.json");
    let mut mf: serde_json::Value = serde_json::from_slice(&fs::read(&manifest_p).unwrap()).unwrap();
    if let Some(obj) = mf.as_object_mut() {
        obj.remove("ev_overlay_committed_count");
        obj.remove("ev_overlay_backfill_pending");
    }
    let legacy_bytes = serde_json::to_vec_pretty(&mf).unwrap();
    fs::write(&manifest_p, &legacy_bytes).unwrap();

    let quick = Database::peek_manifest_meta(&db_path).unwrap();
    assert!(
        quick.ev_overlay_backfill_pending,
        "R14-P2-04 peek_manifest_meta must report pending=true on legacy overlay DB"
    );
    let lw = Database::read_lightweight_summary(&db_path).unwrap();
    assert!(
        lw.ev_overlay_backfill_pending,
        "R14-P2-04 read_lightweight_summary must report pending=true on legacy overlay DB"
    );
    assert_eq!(lw.stats.card_overlays_live, 1);
    let ro = Database::open_read_only(&db_path).unwrap();
    assert!(ro.has_ev_overlay_backfill_pending());
    assert_eq!(fs::read(&manifest_p).unwrap(), legacy_bytes);
    drop(ro);

    {
        let mut rw = Database::open_or_create(&db_path).unwrap();
        rw.compact_segments().unwrap();
    }
    assert!(!Database::peek_manifest_meta(&db_path).unwrap().ev_overlay_backfill_pending);
    assert!(!Database::read_lightweight_summary(&db_path).unwrap().ev_overlay_backfill_pending);
    assert!(!Database::open_read_only(&db_path).unwrap().has_ev_overlay_backfill_pending());

    // 3. R15-P2-03: Divergent legacy manifest (no ev_overlay_committed_count) with matching SQLite
    //    committed EV gen OR only tombstoned overlays must agree across peek_manifest_meta,
    //    read_lightweight_summary, and open_read_only.
    let tmp3 = TempDir::new("r15_p203_peek_parity");
    let db3_path = tmp3.0.join("p203.pddb");
    let overlay_upload_id = {
        let mut db = Database::open_or_create(&db3_path).unwrap();
        db.ingest_hands(
            "h.txt",
            vec![make_turn_allin_hand(
                "995002",
                "Hero",
                "Ah Ad",
                "Villain",
                "",
                "PokerStars Hand #995002 hidden\n".into(),
            )],
            vec![],
        )
        .unwrap();
        let rc2 = db
            .ingest_hands(
                "r.txt",
                vec![make_turn_allin_hand(
                    "995002",
                    "Hero",
                    "Ah Ad",
                    "Villain",
                    "Kh Kd",
                    "PokerStars Hand #995002 reveal\n".into(),
                )],
                vec![],
            )
            .unwrap();
        rc2.upload_id
    };
    let mf3_p = db3_path.join("manifest.json");
    // Simulate legacy backfill completing SQLite `ev_overlay_committed_for_gen` while retaining live `card_overlay.log`
    fs::write(db3_path.join("ev_overlay.log"), b"").unwrap();
    let mut mf3_pre: serde_json::Value = serde_json::from_slice(&fs::read(&mf3_p).unwrap()).unwrap();
    if let Some(obj) = mf3_pre.as_object_mut() {
        obj.remove("ev_overlay_committed_count");
        obj.insert("ev_overlay_backfill_pending".into(), serde_json::json!(true));
    }
    fs::write(&mf3_p, serde_json::to_vec_pretty(&mf3_pre).unwrap()).unwrap();
    {
        let _bf_db = Database::open_or_create(&db3_path).unwrap();
    }
    let mut mf3: serde_json::Value = serde_json::from_slice(&fs::read(&mf3_p).unwrap()).unwrap();
    if let Some(obj) = mf3.as_object_mut() {
        obj.remove("ev_overlay_committed_count");
        obj.insert("ev_overlay_backfill_pending".into(), serde_json::json!(false));
    }
    fs::write(&mf3_p, serde_json::to_vec_pretty(&mf3).unwrap()).unwrap();
    assert_eq!(
        Database::peek_manifest_meta(&db3_path).unwrap().ev_overlay_backfill_pending,
        Database::read_lightweight_summary(&db3_path).unwrap().ev_overlay_backfill_pending,
        "R15-P2-03 Case A: SQLite committed EV gen must match lightweight & peek"
    );
    assert!(
        !Database::peek_manifest_meta(&db3_path).unwrap().ev_overlay_backfill_pending,
        "R15-P2-03 Case A must report pending=false"
    );

    // Case B: Non-empty `card_overlay.log` whose overlays are exclusively tombstoned (via rollback)
    // and manifest lacks `ev_overlay_committed_count`.
    {
        let mut db = Database::open_or_create(&db3_path).unwrap();
        db.rollback_upload(overlay_upload_id).unwrap();
    }
    let mut mf3b: serde_json::Value = serde_json::from_slice(&fs::read(&mf3_p).unwrap()).unwrap();
    if let Some(obj) = mf3b.as_object_mut() {
        obj.remove("ev_overlay_committed_count");
        obj.insert("ev_overlay_backfill_pending".into(), serde_json::json!(false));
    }
    fs::write(&mf3_p, serde_json::to_vec_pretty(&mf3b).unwrap()).unwrap();
    assert!(!Database::read_lightweight_summary(&db3_path).unwrap().ev_overlay_backfill_pending);
    assert!(!Database::peek_manifest_meta(&db3_path).unwrap().ev_overlay_backfill_pending);
    assert!(!Database::open_read_only(&db3_path).unwrap().has_ev_overlay_backfill_pending());
}
