use bytemuck::cast_slice_mut;
use pd_model::{
    canonicalize_and_verify, ActionKind, BoardSet, CanonicalHand, Currency, GameFormat, GameType,
    HoleCards, RawEvent, RawParsedHand, RawSeat, Room, Street, UNIT_SCALE,
};
use pd_storage::segment::{EventBlockEntry, SegmentReader};
use pd_storage::{Database, StorageError};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "pd_v5098_sc_{tag}_{}.pddb",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn make_hand(uid_idx: usize, empty_events: bool) -> CanonicalHand {
    let bb = 10_000;
    let seats = vec![
        RawSeat {
            seat_no: 1,
            player_name: format!("P_{}", (uid_idx * 3) % 7),
            starting_stack: 100 * bb,
            bounty: 0,
            is_hero: true,
            is_sitting_out: false,
            hole_cards: HoleCards::parse_tokens("Ah Kd"),
            showed_hand: true,
            mucked_hand: false,
        },
        RawSeat {
            seat_no: 2,
            player_name: format!("P_{}", (uid_idx * 3 + 1) % 7),
            starting_stack: 100 * bb,
            bounty: 0,
            is_hero: false,
            is_sitting_out: false,
            hole_cards: HoleCards::EMPTY,
            showed_hand: false,
            mucked_hand: false,
        },
        RawSeat {
            seat_no: 3,
            player_name: format!("P_{}", (uid_idx * 3 + 2) % 7),
            starting_stack: 100 * bb,
            bounty: 0,
            is_hero: false,
            is_sitting_out: false,
            hole_cards: HoleCards::EMPTY,
            showed_hand: false,
            mucked_hand: false,
        },
    ];
    let events = if empty_events {
        Vec::new()
    } else {
        vec![
            RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, bb / 2),
            RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, bb),
            RawEvent {
                actor_seat: 1,
                street: Street::Preflop,
                action: ActionKind::Raise,
                amount: 25_000,
                is_raise_to: true,
                is_allin_marked: false,
                board_idx: 0,
                time_ms: 900,
                synthesized: false,
            },
            RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
            RawEvent::simple(3, Street::Preflop, ActionKind::Fold, 0),
            RawEvent::simple(1, Street::Preflop, ActionKind::UncalledReturn, 15_000),
            RawEvent::simple(1, Street::Showdown, ActionKind::Collect, 25_000),
        ]
    };
    let raw = RawParsedHand {
        room: Room::PokerStars,
        room_hand_id: format!("sc_h_{uid_idx}"),
        tournament_id: Some("9090".into()),
        table_name: "SC1".into(),
        game_type: GameType::Nlh,
        format: GameFormat::Mtt,
        currency: Currency::Chips,
        table_max: 6,
        button_seat: 1,
        timestamp_utc: 1_700_000_000 + uid_idx as i64 * 10,
        sb_units: bb / 2,
        bb_units: bb,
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
        total_pot_reported: if empty_events {
            Some(0)
        } else {
            Some(25_000)
        },
        is_rit: false,
        is_two_boards: false,
        is_bomb_pot: false,
        fixed_short_bb: false,
        seats,
        events,
        boards: BoardSet::EMPTY,
        raw_text: String::new(),
    };
    canonicalize_and_verify(raw, 1, 1).unwrap()
}

fn copy_dir_recursive(src: &std::path::Path, dst: &std::path::Path) {
    fs::create_dir_all(dst).unwrap();
    for e in fs::read_dir(src).unwrap() {
        let e = e.unwrap();
        let sp = e.path();
        let dp = dst.join(e.file_name());
        if sp.is_dir() {
            copy_dir_recursive(&sp, &dp);
        } else {
            fs::copy(&sp, &dp).unwrap();
        }
    }
}

#[test]
fn v5098_event_superchunk_and_player_bulk_match_per_block_reads_exactly() {
    let tmp = TempDir::new("parity");
    let mut db = Database::open_or_create(&tmp.0).unwrap();

    // 1,600 hands x 3 players = 4,800 PlayerHandRecs (>=2 player blocks), >=25 V3 event blocks,
    // including an entire zero-event middle block (hands 128..192 have 0 events -> compressed_len == 0).
    let hands: Vec<CanonicalHand> = (0..1_600)
        .map(|i| make_hand(i, (128..192).contains(&i)))
        .collect();
    db.ingest_hands("bulk_test.txt", hands, vec![]).unwrap();

    let seg = &db.segments()[0];
    let n_ev_blocks = seg.event_block_count();
    assert!(
        n_ev_blocks >= 8,
        "expected >= 8 event blocks to test multi-block superchunks, got {n_ev_blocks}"
    );

    // 1. Compare single-block superchunk, 5-block partial superchunk, full superchunk, OOB, & zero max_blocks
    assert!(seg.read_event_superchunk_raw(n_ev_blocks, 64, &mut Vec::new()).unwrap().is_none());
    assert!(seg.read_event_superchunk_raw(0, 0, &mut Vec::new()).unwrap().is_none());

    let mut raw_buf = Vec::new();
    let mut sc_ev = Vec::new();
    let mut ref_ev = Vec::new();

    // Full multi-block read including the empty middle block 2
    let (full_end, full_base, full_len) = seg
        .read_event_superchunk_raw(0, 64, &mut raw_buf)
        .unwrap()
        .expect("v3 multi-block superchunk should succeed");
    assert_eq!(full_end, n_ev_blocks);
    for b in 0..n_ev_blocks {
        let got = seg
            .decompress_event_block_from_superchunk(b, full_base, &raw_buf[..full_len], &mut sc_ev)
            .unwrap();
        let expected = seg.read_event_block_into(b, &mut ref_ev).unwrap();
        assert_eq!(
            got.map(|(hs, he, boff, len)| (hs, he, boff, len, bytemuck::cast_slice::<_, u8>(&sc_ev[..len]).to_vec())),
            expected.map(|(hs, he, boff, len)| (hs, he, boff, len, bytemuck::cast_slice::<_, u8>(&ref_ev[..len]).to_vec())),
            "block {b} mismatch in full superchunk"
        );
    }

    // 2. Single-block superchunk read + OOB fallback when decompressing a block outside the superchunk slice
    let (single_end, single_base, single_len) = seg
        .read_event_superchunk_raw(1, 1, &mut raw_buf)
        .unwrap()
        .expect("single-block superchunk should succeed");
    assert_eq!(single_end, 2);
    let fallback_b = n_ev_blocks - 1;
    let got_fb = seg
        .decompress_event_block_from_superchunk(
            fallback_b,
            single_base,
            &raw_buf[..single_len],
            &mut sc_ev,
        )
        .unwrap();
    let exp_fb = seg.read_event_block_into(fallback_b, &mut ref_ev).unwrap();
    assert_eq!(
        got_fb.map(|(hs, he, boff, len)| (hs, he, boff, len, bytemuck::cast_slice::<_, u8>(&sc_ev[..len]).to_vec())),
        exp_fb.map(|(hs, he, boff, len)| (hs, he, boff, len, bytemuck::cast_slice::<_, u8>(&ref_ev[..len]).to_vec())),
        "out-of-window fallback mismatch"
    );

    // 3. Player block bulk reader exact parity & cancellation vs per-block reader
    let mut bulk_chunks: Vec<Vec<u8>> = Vec::new();
    let mut ref_chunks: Vec<Vec<u8>> = Vec::new();
    let mut blk_buf = Vec::new();
    let mut comp_buf = Vec::new();
    let no_cancel = AtomicBool::new(false);

    seg.for_each_player_block_bulk_cancellable(Some(&no_cancel), &mut blk_buf, &mut comp_buf, |blk| {
        bulk_chunks.push(bytemuck::cast_slice::<_, u8>(blk).to_vec());
    })
    .unwrap();
    seg.for_each_player_block_into_cancellable(Some(&no_cancel), &mut blk_buf, |blk| {
        ref_chunks.push(bytemuck::cast_slice::<_, u8>(blk).to_vec());
    })
    .unwrap();
    assert!(bulk_chunks.len() >= 2, "expected >= 2 player blocks");
    assert_eq!(bulk_chunks, ref_chunks, "bulk vs single player-block chunks must match byte-for-byte");

    let cancel_now = AtomicBool::new(true);
    let err = seg
        .for_each_player_block_bulk_cancellable(Some(&cancel_now), &mut blk_buf, &mut comp_buf, |_| {})
        .unwrap_err();
    assert!(matches!(err, StorageError::Cancelled));

    // Mid-stream cancellation on 2nd block
    let cancel_mid = AtomicBool::new(false);
    let mut seen_blocks = 0usize;
    let err_mid = seg
        .for_each_player_block_bulk_cancellable(Some(&cancel_mid), &mut blk_buf, &mut comp_buf, |_| {
            seen_blocks += 1;
            cancel_mid.store(true, std::sync::atomic::Ordering::Relaxed);
        })
        .unwrap_err();
    assert!(matches!(err_mid, StorageError::Cancelled));
    assert_eq!(seen_blocks, 1);

    // 4. Synthetic non-monotonic / gap / oversized-block fallback tests on a temp segment copy
    let seg_dir = seg.dir().to_path_buf();
    let copy_base = tmp.0.join("_seg_corrupt_tests");

    // (a) Oversized block (>32 MiB cap) -> plan_superchunk_span returns Ok(None) cleanly
    let seg_oversized = copy_base.join("oversized");
    copy_dir_recursive(&seg_dir, &seg_oversized);
    {
        let ev_zst_path = seg_oversized.join("events.zst");
        let zst_len = fs::metadata(&ev_zst_path).unwrap().len();
        let pad = vec![0u8; (34 * 1024 * 1024) - zst_len as usize];
        let mut f = fs::OpenOptions::new().append(true).open(&ev_zst_path).unwrap();
        std::io::Write::write_all(&mut f, &pad).unwrap();

        let idx_path = seg_oversized.join("event_blocks.idx");
        let mut idx_bytes = fs::read(&idx_path).unwrap();
        let entries: &mut [EventBlockEntry] = cast_slice_mut(&mut idx_bytes);
        entries[0].compressed_len = 33 * 1024 * 1024;
        fs::write(&idx_path, &idx_bytes).unwrap();
    }
    let sr_over = SegmentReader::open(&seg_oversized).unwrap();
    assert!(sr_over.read_event_superchunk_raw(0, 64, &mut raw_buf).unwrap().is_none());

    // (b) Gap > 1 MiB between block 0 and block 1 -> superchunk splits at block 1 cleanly
    let seg_gap = copy_base.join("gap");
    copy_dir_recursive(&seg_dir, &seg_gap);
    {
        let idx_path = seg_gap.join("event_blocks.idx");
        let mut idx_bytes = fs::read(&idx_path).unwrap();
        let entries: &mut [EventBlockEntry] = cast_slice_mut(&mut idx_bytes);
        let orig_ev_bytes = fs::read(seg_gap.join("events.zst")).unwrap();
        let b1_off = entries[1].block_offset as usize;
        let gap_bytes = 1_100_000usize;
        let mut gapped = Vec::with_capacity(orig_ev_bytes.len() + gap_bytes);
        gapped.extend_from_slice(&orig_ev_bytes[..b1_off]);
        gapped.resize(b1_off + gap_bytes, 0);
        gapped.extend_from_slice(&orig_ev_bytes[b1_off..]);
        fs::write(seg_gap.join("events.zst"), &gapped).unwrap();
        for e in entries[1..].iter_mut() {
            if e.compressed_len > 0 {
                e.block_offset += gap_bytes as u64;
            }
        }
        fs::write(&idx_path, &idx_bytes).unwrap();
    }
    let sr_gap = SegmentReader::open(&seg_gap).unwrap();
    let (end0, base0, len0) = sr_gap.read_event_superchunk_raw(0, 64, &mut raw_buf).unwrap().unwrap();
    assert_eq!(end0, 1, "superchunk must stop before >1 MiB gap");
    let got0 = sr_gap.decompress_event_block_from_superchunk(0, base0, &raw_buf[..len0], &mut sc_ev).unwrap();
    let exp0 = seg.read_event_block_into(0, &mut ref_ev).unwrap();
    assert_eq!(got0.map(|x| (x.0, x.1, x.2, x.3)), exp0.map(|x| (x.0, x.1, x.2, x.3)));
    let (end1, base1, len1) = sr_gap.read_event_superchunk_raw(1, 64, &mut raw_buf).unwrap().unwrap();
    assert_eq!(end1, n_ev_blocks);
    let got1 = sr_gap.decompress_event_block_from_superchunk(1, base1, &raw_buf[..len1], &mut sc_ev).unwrap();
    let exp1 = seg.read_event_block_into(1, &mut ref_ev).unwrap();
    assert_eq!(got1.map(|x| (x.0, x.1, x.2, x.3)), exp1.map(|x| (x.0, x.1, x.2, x.3)));

    // (c) Non-monotonic offset (block 1 offset < block 0 offset) -> returns Ok(None) fallback cleanly
    let seg_nonmono = copy_base.join("nonmono");
    copy_dir_recursive(&seg_dir, &seg_nonmono);
    {
        let idx_path = seg_nonmono.join("event_blocks.idx");
        let mut idx_bytes = fs::read(&idx_path).unwrap();
        let entries: &mut [EventBlockEntry] = cast_slice_mut(&mut idx_bytes);
        let b0_len = entries[0].compressed_len;
        let b1_len = entries[1].compressed_len;
        entries[0].block_offset = entries[1].block_offset;
        entries[0].compressed_len = b1_len;
        entries[1].block_offset = 0;
        entries[1].compressed_len = b0_len;
        fs::write(&idx_path, &idx_bytes).unwrap();
    }
    let sr_nonmono = SegmentReader::open(&seg_nonmono).unwrap();
    assert!(sr_nonmono.read_event_superchunk_raw(0, 64, &mut raw_buf).unwrap().is_none());

    let _ = UNIT_SCALE;
}
