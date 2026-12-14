use pd_model::{
    canonicalize_and_verify, ActionKind, BoardSet, CanonicalHand, Currency, EventV2Rec, GameFormat,
    GameType, HoleCards, PlayerCsrEntry, PlayerHandRec, RawEvent, RawParsedHand, RawSeat, Room,
    SegmentHeader, Street,
};
use pd_storage::segment::{compress_block, EventBlockEntry, PlayerBlockEntry, SegmentReader};
use pd_storage::{Database, StorageError};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

fn segment_dirs_sorted(db_path: &Path) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(db_path.join("segments"))
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.join("hands.bin").is_file())
        .collect();
    dirs.sort();
    dirs
}

fn first_segment_dir(db_path: &Path) -> PathBuf {
    segment_dirs_sorted(db_path)
        .into_iter()
        .next()
        .unwrap_or_else(|| panic!("no segment dir in {}", db_path.display()))
}

fn make_2p_canonical(uid: u64, p1_name: &str, p2_name: &str) -> CanonicalHand {
    let raw = RawParsedHand {
        room: Room::PokerStars,
        room_hand_id: format!("{}", 700_000 + uid),
        tournament_id: None,
        table_name: format!("B2_{uid}"),
        game_type: GameType::Nlh,
        format: GameFormat::Cash,
        currency: Currency::Usd,
        table_max: 6,
        button_seat: 1,
        timestamp_utc: 1_764_590_400 + uid as i64,
        sb_units: 5_000,
        bb_units: 10_000,
        ante_units: 0,
        straddle_units: 0,
        buyin_cents: 0,
        bounty_pool_cents: 0,
        tournament_level: 0,
        rake_units: 0,
        splash_fee_units: 0,
        splash_dropped_units: 0,
        jackpot_units: 0,
        cashout_fee_units: 0,
        total_pot_reported: Some(10_000),
        is_rit: false,
        is_two_boards: false,
        is_bomb_pot: false,
        buyin_currency: Currency::Chips,
        buyin_known: false,
        fixed_short_bb: false,
        seats: vec![
            RawSeat {
                seat_no: 1,
                player_name: p1_name.into(),
                starting_stack: 500_000,
                bounty: 0,
                hole_cards: HoleCards::parse_tokens("As Ah"),
                is_hero: true,
                is_sitting_out: false,
                showed_hand: false,
                mucked_hand: false,
            },
            RawSeat {
                seat_no: 2,
                player_name: p2_name.into(),
                starting_stack: 500_000,
                bounty: 0,
                hole_cards: HoleCards::EMPTY,
                is_hero: false,
                is_sitting_out: false,
                showed_hand: false,
                mucked_hand: false,
            },
        ],
        events: vec![
            RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, 5_000),
            RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, 10_000),
            RawEvent::simple(1, Street::Preflop, ActionKind::Fold, 0),
            RawEvent::simple(2, Street::Preflop, ActionKind::UncalledReturn, 5_000),
            RawEvent::simple(2, Street::Preflop, ActionKind::Collect, 10_000),
        ],
        boards: BoardSet::EMPTY,
        raw_text: format!("PokerStars Hand #{}", 700_000 + uid),
    };
    canonicalize_and_verify(raw, uid, 1).unwrap()
}

fn make_n_player_db(dir: &Path, n_players_total: usize, extra_hands_for_second: usize) -> Database {
    let mut hands = Vec::new();
    let mut uid = 1u64;
    for i in 1..n_players_total {
        let reps = if i == 1 { 1 + extra_hands_for_second } else { 1 };
        let peer = format!("P{i:04}");
        for _ in 0..reps {
            hands.push(make_2p_canonical(uid, "P0000", &peer));
            uid += 1;
        }
    }
    let mut db = Database::open_or_create(dir).unwrap();
    db.ingest_hands("b2_corpus.txt", hands, vec![]).unwrap();
    db
}

/// Three-upload sparse gap setup matching `gap.py` with guaranteed deterministic PIDs:
/// Upload 1 (`seg_000001`): registers `P0000` (1), `P0001` (2).
/// Upload 2 (`seg_000002`): registers `P0001_GAP` (3).
/// Upload 3 (`seg_000003`): contains `n_seg3_players` players (`P0000`, `P0001`, `P0002..`) WITHOUT `P0001_GAP`
/// -> guaranteed `[1, 2, 4, ...]` sortable CSR in `seg_000003/player_csr.idx`!
fn make_sparse_gap_db(dir: &Path, n_seg3_players: usize) -> (Database, u64, u64) {
    assert!(n_seg3_players >= 3);
    let mut db = Database::open_or_create(dir).unwrap();
    db.ingest_hands(
        "gap_u1.txt",
        vec![make_2p_canonical(1, "P0000", "P0001")],
        vec![],
    )
    .unwrap();
    db.ingest_hands(
        "gap_u2.txt",
        vec![make_2p_canonical(2, "P0000", "P0001_GAP")],
        vec![],
    )
    .unwrap();

    let mut seg3_hands = Vec::new();
    let mut uid = 3u64;
    for j in 1..n_seg3_players {
        let peer_name = if j == 1 {
            "P0001".to_string()
        } else {
            format!("P{j:04}")
        };
        let reps = if j == 1 { 3 } else { 1 };
        for _ in 0..reps {
            seg3_hands.push(make_2p_canonical(uid, "P0000", &peer_name));
            uid += 1;
        }
    }
    db.ingest_hands("gap_u3.txt", seg3_hands, vec![]).unwrap();
    let p1_pid = db.resolve_player_id(Room::PokerStars, "P0001").unwrap().unwrap();
    let gap_pid = db.resolve_player_id(Room::PokerStars, "P0001_GAP").unwrap().unwrap();
    (db, p1_pid, gap_pid)
}

#[test]
fn b2_gap_mutation_3_and_198_keys_rejected_with_and_without_csr_integrity() {
    for n_players in [3usize, 198usize] {
        for drop_integ in [false, true] {
            let dir = std::env::temp_dir().join(format!(
                "pd_b2_gap_{}_{}_{}",
                n_players,
                drop_integ,
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let db_path = dir.join("gap.pddb");

            let (db_orig, p1_pid, gap_pid) = make_sparse_gap_db(&db_path, n_players);
            assert!(p1_pid < gap_pid);
            drop(db_orig);

            let seg_dirs = segment_dirs_sorted(&db_path);
            assert_eq!(seg_dirs.len(), 3);
            let seg3_dir = &seg_dirs[2];
            let csr_path = seg3_dir.join("player_csr.idx");
            let mut csr_bytes = std::fs::read(&csr_path).unwrap();
            let mut entries: Vec<PlayerCsrEntry> = bytemuck::cast_slice(&csr_bytes).to_vec();
            assert_eq!(entries.len(), n_players);
            let idx_p1 = entries.iter().position(|e| e.player_id == p1_pid).unwrap();
            assert!(gap_pid > entries[idx_p1 - 1].player_id && gap_pid < entries[idx_p1 + 1].player_id);
            entries[idx_p1].player_id = gap_pid;
            csr_bytes.copy_from_slice(bytemuck::cast_slice(&entries));
            std::fs::write(&csr_path, &csr_bytes).unwrap();

            if drop_integ {
                std::fs::remove_file(seg3_dir.join("csr_integrity.bin")).unwrap();
            }

            let seg3 = SegmentReader::open(seg3_dir).unwrap();
            let tag = format!("n={n_players} drop_integ={drop_integ}");
            assert!(
                matches!(seg3.checked_player_csr_entry(p1_pid), Err(StorageError::Corrupt { .. })),
                "{tag}: checked_player_csr_entry must reject [1,2,4]->[1,3,4]"
            );
            assert!(
                matches!(seg3.read_player_hands_ephemeral(p1_pid), Err(StorageError::Corrupt { .. })),
                "{tag}: read_player_hands_ephemeral must reject"
            );
            assert!(
                matches!(seg3.read_player_hands(p1_pid), Err(StorageError::Corrupt { .. })),
                "{tag}: read_player_hands must reject"
            );
            assert!(
                matches!(
                    seg3.try_for_each_player_hand_rec_while(p1_pid, |_| Ok(true)),
                    Err(StorageError::Corrupt { .. })
                ),
                "{tag}: try_for_each_player_hand_rec_while must reject"
            );
            assert!(
                matches!(
                    seg3.read_multi_player_hands_ephemeral(&[(p1_pid, None, None)], 0, false, |_, _, _| true),
                    Err(StorageError::Corrupt { .. })
                ),
                "{tag}: read_multi_player_hands_ephemeral must reject"
            );
            if !drop_integ {
                let db_bad = Database::open_read_only(&db_path).unwrap();
                assert!(
                    matches!(db_bad.get_hand_by_uid(3), Err(StorageError::Corrupt { .. })),
                    "{tag}: get_hand_by_uid must reject when csr_integrity.bin mismatches"
                );
            }

            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}

#[test]
fn b2_balanced_neighbor_shift_and_row21_dup_seat_rejected() {
    for drop_integ in [false, true] {
        let dir = std::env::temp_dir().join(format!(
            "pd_b2_bal_{}_{}",
            drop_integ,
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("bal.pddb");

        let mut hands = Vec::new();
        for i in 0..5u64 {
            hands.push(make_2p_canonical(i + 1, "Alpha", "Bravo"));
        }
        let mut db = Database::open_or_create(&db_path).unwrap();
        db.ingest_hands("bal.txt", hands, vec![]).unwrap();
        drop(db);

        let seg_dir = first_segment_dir(&db_path);
        let csr_path = seg_dir.join("player_csr.idx");
        let mut csr_bytes = std::fs::read(&csr_path).unwrap();
        let entries: &mut [PlayerCsrEntry] = bytemuck::cast_slice_mut(&mut csr_bytes);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].count, 5);
        assert_eq!(entries[1].count, 5);
        entries[0].count = 4;
        entries[1].offset = 4;
        entries[1].count = 6;
        let p0 = entries[0].player_id;
        let p1 = entries[1].player_id;
        std::fs::write(&csr_path, &csr_bytes).unwrap();

        if drop_integ {
            std::fs::remove_file(seg_dir.join("csr_integrity.bin")).unwrap();
        }

        let seg = SegmentReader::open(&seg_dir).unwrap();
        assert!(matches!(seg.checked_player_csr_entry(p0), Err(StorageError::Corrupt { .. })));
        assert!(matches!(seg.checked_player_csr_entry(p1), Err(StorageError::Corrupt { .. })));
        assert!(matches!(seg.read_player_hands_ephemeral(p0), Err(StorageError::Corrupt { .. })));
        assert!(matches!(seg.read_player_hands_ephemeral(p1), Err(StorageError::Corrupt { .. })));
        assert!(matches!(
            seg.try_for_each_player_hand_rec_while(p0, |_| Ok(true)),
            Err(StorageError::Corrupt { .. })
        ));
        assert!(matches!(
            seg.read_multi_player_hands_ephemeral(&[(p0, None, None)], 0, false, |_, _, _| true),
            Err(StorageError::Corrupt { .. })
        ));

        let _ = std::fs::remove_dir_all(&dir);
    }

    // Row-21 duplicate seat_no with intact hand_players.idx rejected by `read_multi_player_hands_ephemeral`,
    // `read_player_hands_ephemeral`, and `try_for_each_player_hand_rec_while`.
    let dir = std::env::temp_dir().join(format!("pd_b2_r21_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let db_path = dir.join("r21.pddb");
    let db = make_n_player_db(&db_path, 3, 2);
    let pid0 = db.resolve_player_id(Room::PokerStars, "P0000").unwrap().unwrap();
    let pid1 = db.resolve_player_id(Room::PokerStars, "P0001").unwrap().unwrap();
    drop(db);

    let seg_dir = first_segment_dir(&db_path);
    let seg = SegmentReader::open(&seg_dir).unwrap();
    let mut recs = seg.read_all_player_hands_ephemeral().unwrap();
    let target_pos = recs
        .iter()
        .position(|r| r.hand_local_idx == 0 && r.player_id == pid1)
        .unwrap();
    let peer_sn = recs
        .iter()
        .find(|r| r.hand_local_idx == 0 && r.player_id == pid0)
        .unwrap()
        .seat_no;
    recs[target_pos].seat_no = peer_sn;
    drop(seg);

    let raw_bytes: &[u8] = bytemuck::cast_slice(&recs);
    let recompressed = compress_block(raw_bytes, 1).unwrap();
    std::fs::write(seg_dir.join("player_hands.zst"), &recompressed).unwrap();
    let blk = PlayerBlockEntry {
        first_rec_idx: 0,
        rec_count: recs.len() as u32,
        compressed_len: recompressed.len() as u32,
        block_offset: 0,
    };
    std::fs::write(seg_dir.join("player_blocks.idx"), bytemuck::bytes_of(&blk)).unwrap();

    let seg_bad = SegmentReader::open(&seg_dir).unwrap();
    assert!(matches!(
        seg_bad.read_player_hands_ephemeral(pid0),
        Err(StorageError::Corrupt { .. })
    ));
    assert!(matches!(
        seg_bad.try_for_each_player_hand_rec_while(pid0, |_| Ok(true)),
        Err(StorageError::Corrupt { .. })
    ));
    assert!(matches!(
        seg_bad.read_multi_player_hands_ephemeral(&[(pid0, None, None)], 0, false, |_, _, _| true),
        Err(StorageError::Corrupt { .. })
    ));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn b2_clean_zstd_repack_and_missing_hand_players_idx_remain_valid() {
    let dir = std::env::temp_dir().join(format!("pd_b2_clean_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let db_path = dir.join("clean.pddb");

    let db = make_n_player_db(&db_path, 4, 2);
    let pid = db.resolve_player_id(Room::PokerStars, "P0001").unwrap().unwrap();
    drop(db);

    let seg_dir = first_segment_dir(&db_path);
    let seg0 = SegmentReader::open(&seg_dir).unwrap();
    let orig_recs = seg0.read_all_player_hands_ephemeral().unwrap();
    let orig_p1 = seg0.read_player_hands_ephemeral(pid).unwrap();
    drop(seg0);

    let raw_bytes: &[u8] = bytemuck::cast_slice(&orig_recs);
    let recompressed = compress_block(raw_bytes, 5).unwrap();
    std::fs::write(seg_dir.join("player_hands.zst"), &recompressed).unwrap();
    let blk = PlayerBlockEntry {
        first_rec_idx: 0,
        rec_count: orig_recs.len() as u32,
        compressed_len: recompressed.len() as u32,
        block_offset: 0,
    };
    std::fs::write(seg_dir.join("player_blocks.idx"), bytemuck::bytes_of(&blk)).unwrap();

    let seg1 = SegmentReader::open(&seg_dir).unwrap();
    assert_eq!(seg1.ensure_csr_integrity().unwrap(), true);
    assert_eq!(seg1.read_player_hands_ephemeral(pid).unwrap().len(), orig_p1.len());
    let mut blk_cache = HashMap::new();
    assert_eq!(seg1.try_hand_players_cached(0, &mut blk_cache).unwrap().len(), 2);
    drop(seg1);

    std::fs::remove_file(seg_dir.join("hand_players.idx")).unwrap();
    let seg2 = SegmentReader::open(&seg_dir).unwrap();
    assert_eq!(seg2.checked_player_csr_entry(pid).unwrap().is_some(), true);
    assert_eq!(seg2.read_player_hands_ephemeral(pid).unwrap().len(), orig_p1.len());
    assert_eq!(seg2.try_hand_players(0).unwrap().len(), 2);
    let mut blk_cache2 = HashMap::new();
    assert_eq!(seg2.try_hand_players_cached(0, &mut blk_cache2).unwrap().len(), 2);
    drop(seg2);

    std::fs::remove_file(seg_dir.join("csr_integrity.bin")).unwrap();
    let seg3 = SegmentReader::open(&seg_dir).unwrap();
    assert_eq!(seg3.ensure_csr_integrity().unwrap(), false);
    assert_eq!(seg3.read_player_hands_ephemeral(pid).unwrap().len(), orig_p1.len());
    assert_eq!(seg3.try_hand_players(0).unwrap().len(), 2);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn b2_wave5b_513_legacy_gap_balanced_2049_dupe_and_peer_room_rejected() {
    // 1. 513-player legacy (`!csr_integrity.bin`) gap + balanced across H1 and H0
    for drop_hp in [false, true] {
        let dir = std::env::temp_dir().join(format!(
            "pd_b2_513_{drop_hp}_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let gap_db = dir.join("gap513.pddb");
        let (db_g, p1_pid, gap_pid) = make_sparse_gap_db(&gap_db, 513);
        drop(db_g);
        let seg_dirs = segment_dirs_sorted(&gap_db);
        let seg3_dir = &seg_dirs[2];
        let mut csr_b = std::fs::read(seg3_dir.join("player_csr.idx")).unwrap();
        let entries: &mut [PlayerCsrEntry] = bytemuck::cast_slice_mut(&mut csr_b);
        assert_eq!(entries.len(), 513);
        let idx_p1 = entries.iter().position(|e| e.player_id == p1_pid).unwrap();
        entries[idx_p1].player_id = gap_pid;
        std::fs::write(seg3_dir.join("player_csr.idx"), &csr_b).unwrap();
        std::fs::remove_file(seg3_dir.join("csr_integrity.bin")).unwrap();
        if drop_hp {
            std::fs::remove_file(seg3_dir.join("hand_players.idx")).unwrap();
        }
        let db_ro = Database::open_read_only(&gap_db).unwrap();
        let seg3 = &db_ro.segments()[2];
        assert!(matches!(seg3.checked_player_csr_entry(p1_pid), Err(StorageError::Corrupt { .. })));
        assert!(matches!(seg3.ensure_legacy_csr_endpoints_valid(), Err(StorageError::Corrupt { .. })));
        assert!(matches!(seg3.try_hand_players(0), Err(StorageError::Corrupt { .. })));
        assert!(matches!(db_ro.get_hand_by_uid(3), Err(StorageError::Corrupt { .. })));
        drop(db_ro);

        let bal_db = dir.join("bal513.pddb");
        let db_b = make_n_player_db(&bal_db, 513, 2);
        drop(db_b);
        let bal_seg = first_segment_dir(&bal_db);
        let mut csr_bal = std::fs::read(bal_seg.join("player_csr.idx")).unwrap();
        let b_entries: &mut [PlayerCsrEntry] = bytemuck::cast_slice_mut(&mut csr_bal);
        assert_eq!(b_entries.len(), 513);
        let b_p0 = b_entries[0].player_id;
        b_entries[0].count += 1;
        b_entries[1].offset += 1;
        b_entries[1].count -= 1;
        std::fs::write(bal_seg.join("player_csr.idx"), &csr_bal).unwrap();
        std::fs::remove_file(bal_seg.join("csr_integrity.bin")).unwrap();
        if drop_hp {
            std::fs::remove_file(bal_seg.join("hand_players.idx")).unwrap();
        }
        let db_bro = Database::open_read_only(&bal_db).unwrap();
        let b_seg = &db_bro.segments()[0];
        assert!(matches!(b_seg.checked_player_csr_entry(b_p0), Err(StorageError::Corrupt { .. })));
        assert!(matches!(b_seg.ensure_legacy_csr_endpoints_valid(), Err(StorageError::Corrupt { .. })));
        assert!(matches!(b_seg.try_hand_players(0), Err(StorageError::Corrupt { .. })));
        assert!(matches!(db_bro.get_hand_by_uid(1), Err(StorageError::Corrupt { .. })));
        drop(db_bro);

        let _ = std::fs::remove_dir_all(&dir);
    }

    // 2. 2049-hand segment (> 1 PlayerBlock of 4096 recs) duplicate seat_no rejected by streaming check
    {
        let dir = std::env::temp_dir().join(format!("pd_b2_2049_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("h2049.pddb");

        let mut hands = Vec::with_capacity(2049);
        for i in 0..2049u64 {
            hands.push(make_2p_canonical(i + 1, "Alpha", "Bravo"));
        }
        let mut db = Database::open_or_create(&db_path).unwrap();
        db.ingest_hands("h2049.txt", hands, vec![]).unwrap();
        let p0_pid = db.resolve_player_id(Room::PokerStars, "Alpha").unwrap().unwrap();
        let p1_pid = db.resolve_player_id(Room::PokerStars, "Bravo").unwrap().unwrap();
        drop(db);

        let seg_dir = first_segment_dir(&db_path);
        let seg0 = SegmentReader::open(&seg_dir).unwrap();
        let mut recs = seg0.read_all_player_hands_ephemeral().unwrap();
        drop(seg0);
        let sn_alpha = recs
            .iter()
            .find(|r| r.hand_local_idx == 0 && r.player_id == p0_pid)
            .unwrap()
            .seat_no;
        let idx_bravo_h0 = recs
            .iter()
            .position(|r| r.hand_local_idx == 0 && r.player_id == p1_pid)
            .unwrap();
        recs[idx_bravo_h0].seat_no = sn_alpha;

        let mut zst_out = Vec::new();
        let mut blk_entries = Vec::new();
        let mut offset = 0u64;
        for (bi, chunk) in recs.chunks(pd_storage::PLAYER_BLOCK_RECS).enumerate() {
            let compressed = compress_block(bytemuck::cast_slice(chunk), 1).unwrap();
            blk_entries.push(PlayerBlockEntry {
                first_rec_idx: (bi * pd_storage::PLAYER_BLOCK_RECS) as u64,
                rec_count: chunk.len() as u32,
                compressed_len: compressed.len() as u32,
                block_offset: offset,
            });
            offset += compressed.len() as u64;
            zst_out.extend_from_slice(&compressed);
        }
        std::fs::write(seg_dir.join("player_hands.zst"), &zst_out).unwrap();
        std::fs::write(
            seg_dir.join("player_blocks.idx"),
            bytemuck::cast_slice(&blk_entries),
        )
        .unwrap();

        let seg_bad = SegmentReader::open(&seg_dir).unwrap();
        assert!(matches!(
            seg_bad.ensure_all_player_hands_valid_streaming(),
            Err(StorageError::Corrupt { .. })
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    // 3. Peer room_id mismatch (`Alpha` mutated to room 2 while querying PokerStars seg)
    {
        let dir = std::env::temp_dir().join(format!("pd_b2_peer_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("peer.pddb");

        let mut db = Database::open_or_create(&db_path).unwrap();
        db.ingest_hands("peer.txt", vec![make_2p_canonical(1, "Alpha", "Bravo")], vec![])
            .unwrap();
        let alpha_pid = db.resolve_player_id(Room::PokerStars, "Alpha").unwrap().unwrap();
        drop(db);

        {
            let sql = rusqlite::Connection::open(db_path.join("meta.sqlite")).unwrap();
            sql.execute(
                "UPDATE players SET room_id = ?1 WHERE player_id = ?2",
                rusqlite::params![Room::CoinPoker as i64, alpha_pid as i64],
            )
            .unwrap();
        }

        let db_ro = Database::open_read_only(&db_path).unwrap();
        assert!(matches!(
            db_ro.validate_segment_csr_rooms(&db_ro.segments()[0]),
            Err(StorageError::Corrupt { .. })
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }
}

fn make_room_2p_canonical(
    room: Room,
    uid: u64,
    p1_name: &str,
    p2_name: &str,
    p1_cards: HoleCards,
    p2_cards: HoleCards,
    upload_id: u32,
) -> CanonicalHand {
    let ts_sec = (uid % 60) as u64;
    let ts_min = ((uid / 60) % 60) as u64;
    let ts_hr = (12 + (uid / 3600) % 10) as u64;
    let raw_hdr = match room {
        Room::GGPoker => format!(
            "Poker Hand #HD{}: Hold'em No Limit ($0.50/$1.00) - 2026/12/01 {ts_hr:02}:{ts_min:02}:{ts_sec:02}",
            800_000 + uid
        ),
        _ => format!(
            "PokerStars Hand #{}: Hold'em No Limit ($0.50/$1.00 USD) - 2026/12/01 {ts_hr:02}:{ts_min:02}:{ts_sec:02} UTC",
            800_000 + uid
        ),
    };
    let raw = RawParsedHand {
        room,
        room_hand_id: format!("R{}_{}", room as u8, 800_000 + uid),
        tournament_id: None,
        table_name: format!("W6_{}_{}", room as u8, uid),
        game_type: GameType::Nlh,
        format: GameFormat::Cash,
        currency: Currency::Usd,
        table_max: 6,
        button_seat: 1,
        timestamp_utc: 1_764_590_400 + uid as i64,
        sb_units: 5_000,
        bb_units: 10_000,
        ante_units: 0,
        straddle_units: 0,
        buyin_cents: 0,
        bounty_pool_cents: 0,
        tournament_level: 0,
        rake_units: 0,
        splash_fee_units: 0,
        splash_dropped_units: 0,
        jackpot_units: 0,
        cashout_fee_units: 0,
        total_pot_reported: Some(10_000),
        is_rit: false,
        is_two_boards: false,
        is_bomb_pot: false,
        buyin_currency: Currency::Chips,
        buyin_known: false,
        fixed_short_bb: false,
        seats: vec![
            RawSeat {
                seat_no: 1,
                player_name: p1_name.into(),
                starting_stack: 500_000,
                bounty: 0,
                hole_cards: p1_cards,
                is_hero: true,
                is_sitting_out: false,
                showed_hand: !p1_cards.is_empty(),
                mucked_hand: false,
            },
            RawSeat {
                seat_no: 2,
                player_name: p2_name.into(),
                starting_stack: 500_000,
                bounty: 0,
                hole_cards: p2_cards,
                is_hero: false,
                is_sitting_out: false,
                showed_hand: !p2_cards.is_empty(),
                mucked_hand: false,
            },
        ],
        events: vec![
            RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, 5_000),
            RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, 10_000),
            RawEvent::simple(1, Street::Preflop, ActionKind::Fold, 0),
            RawEvent::simple(2, Street::Preflop, ActionKind::UncalledReturn, 5_000),
            RawEvent::simple(2, Street::Preflop, ActionKind::Collect, 10_000),
        ],
        boards: BoardSet::EMPTY,
        raw_text: raw_hdr,
    };
    canonicalize_and_verify(raw, uid, upload_id).unwrap()
}

#[test]
fn v5100_wave6_b2_cast_mix_pdcsr002_and_b1_sig() {
    use pd_storage::{MetaStore, PlayerSummaryQuery};

    let base_dir = std::env::temp_dir().join(format!("pd_w6_b2_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base_dir);
    std::fs::create_dir_all(&base_dir).unwrap();

    // A. R6-B2-CAST: SQLite out-of-range room_id (259 / -253) and non-positive player_id rejected
    {
        let db_path = base_dir.join("cast_guard.pddb");
        let alpha_pid = {
            let mut db = Database::open_or_create(&db_path).unwrap();
            db.ingest_hands("c.txt", vec![make_2p_canonical(1, "Alpha", "Bravo")], vec![])
                .unwrap();
            db.resolve_player_id(Room::PokerStars, "Alpha").unwrap().unwrap()
        };
        let sqlite_path = db_path.join("meta.sqlite");
        for bad_room in [259i64, -253i64] {
            let db_copy = base_dir.join(format!("cast_{bad_room}.pddb"));
            let mut db_src = Database::open_or_create(&db_copy).unwrap();
            db_src
                .ingest_hands("c.txt", vec![make_2p_canonical(1, "Alpha", "Bravo")], vec![])
                .unwrap();
            drop(db_src);
            let conn = rusqlite::Connection::open(db_copy.join("meta.sqlite")).unwrap();
            conn.execute(
                "INSERT OR REPLACE INTO player_summary (player_id, hands) VALUES (?1, 1)",
                rusqlite::params![alpha_pid as i64],
            )
            .unwrap();
            conn.execute(
                "UPDATE players SET room_id = ?1 WHERE player_id = ?2",
                rusqlite::params![bad_room, alpha_pid as i64],
            )
            .unwrap();
            drop(conn);

            let meta = MetaStore::open_or_create(&db_copy.join("meta.sqlite"), true).unwrap();
            assert!(meta.load_all_players().is_err(), "load_all_players must reject {bad_room}");
            assert!(meta.list_players(None, None, 50, 0).is_err(), "list_players must reject {bad_room}");
            assert!(meta.resolve_players_by_exact_name("Alpha").is_err(), "resolve_players_by_exact_name must reject {bad_room}");
            assert!(meta.get_player(alpha_pid).is_err(), "get_player must reject {bad_room}");
            assert!(meta.get_players_batch(&[alpha_pid]).is_err(), "get_players_batch must reject {bad_room}");
            assert!(meta.list_player_rooms().is_err(), "list_player_rooms must reject {bad_room}");
            assert!(
                meta.query_player_summaries(&PlayerSummaryQuery::default()).is_err(),
                "query_player_summaries must reject {bad_room}"
            );
            drop(meta);

            let ro = Database::open_read_only(&db_copy).unwrap();
            assert!(ro.validate_segment_csr_rooms(&ro.segments()[0]).is_err());
            drop(ro);

            let conn2 = rusqlite::Connection::open(db_copy.join("meta.sqlite")).unwrap();
            conn2
                .execute(
                    "UPDATE players SET room_id = ?1 WHERE player_id = ?2",
                    rusqlite::params![Room::PokerStars as i64, alpha_pid as i64],
                )
                .unwrap();
            conn2
                .execute(
                    "INSERT INTO player_marks (room_id, player_name, mark, note, updated_at) VALUES (?1, 'Bad', 'fish', '', 1)",
                    rusqlite::params![bad_room],
                )
                .unwrap();
            conn2
                .execute(
                    "INSERT INTO tournament_summaries (room_id, tournament_hash, tournament_id, title, buyin_currency, updated_at) VALUES (?1, 42, '42', 'T', 0, 1)",
                    rusqlite::params![bad_room],
                )
                .unwrap();
            drop(conn2);

            let meta2 = MetaStore::open_or_create(&db_copy.join("meta.sqlite"), true).unwrap();
            assert!(meta2.list_player_marks(None).is_err(), "list_player_marks must reject {bad_room}");
            assert!(meta2.list_tournament_summaries().is_err(), "list_tournament_summaries must reject {bad_room}");
        }
        let conn = rusqlite::Connection::open(&sqlite_path).unwrap();
        conn.execute_batch("PRAGMA foreign_keys = OFF;").unwrap();
        conn.execute("UPDATE players SET player_id = 0 WHERE player_id = ?1", rusqlite::params![alpha_pid as i64])
            .unwrap();
        drop(conn);
        let meta = MetaStore::open_or_create(&sqlite_path, true).unwrap();
        assert!(meta.list_player_rooms().is_err(), "list_player_rooms must reject player_id=0");
    }

    // B. R6-B2-MIX: single-segment PS+GG peer swap caught in H1 and L0
    {
        let db_path = base_dir.join("mix_single_seg.pddb");
        let (alpha_pid, bravo_pid) = {
            let mut db = Database::open_or_create(&db_path).unwrap();
            let mixed_hands = vec![
                make_room_2p_canonical(Room::PokerStars, 1, "Alpha", "Bravo", HoleCards::parse_tokens("As Ah"), HoleCards::EMPTY, 1),
                make_room_2p_canonical(Room::PokerStars, 2, "Alpha", "Bravo", HoleCards::parse_tokens("Ks Kh"), HoleCards::EMPTY, 1),
                make_room_2p_canonical(Room::GGPoker, 3, "Gamma", "Delta", HoleCards::parse_tokens("Qs Qh"), HoleCards::EMPTY, 1),
                make_room_2p_canonical(Room::GGPoker, 4, "Gamma", "Delta", HoleCards::parse_tokens("Js Jh"), HoleCards::EMPTY, 1),
            ];
            db.ingest_hands("mix.txt", mixed_hands, vec![]).unwrap();
            let ap = db.resolve_player_id(Room::PokerStars, "Alpha").unwrap().unwrap();
            let bp = db.resolve_player_id(Room::PokerStars, "Bravo").unwrap().unwrap();
            let mut cache = HashMap::new();
            db.validate_segment_csr_rooms(&db.segments()[0]).unwrap();
            db.validate_pid_hands_in_segment(&db.segments()[0], ap, &mut cache).unwrap();
            db.validate_segment_all_player_rooms_and_recs(&db.segments()[0]).unwrap();
            (ap, bp)
        };

        let conn = rusqlite::Connection::open(db_path.join("meta.sqlite")).unwrap();
        conn.execute(
            "UPDATE players SET room_id = ?1 WHERE player_id = ?2",
            rusqlite::params![Room::GGPoker as i64, bravo_pid as i64],
        )
        .unwrap();
        drop(conn);

        let ro_h1 = Database::open_read_only(&db_path).unwrap();
        let seg_h1 = &ro_h1.segments()[0];
        let mut cache_h1 = HashMap::new();
        assert!(matches!(ro_h1.validate_segment_csr_rooms(seg_h1), Err(StorageError::Corrupt { .. })));
        assert!(matches!(
            ro_h1.validate_pid_hands_in_segment(seg_h1, alpha_pid, &mut cache_h1),
            Err(StorageError::Corrupt { .. })
        ));
        assert!(matches!(
            ro_h1.validate_segment_all_player_rooms_and_recs(seg_h1),
            Err(StorageError::Corrupt { .. })
        ));
        drop(ro_h1);

        let seg_dir = first_segment_dir(&db_path);
        std::fs::remove_file(seg_dir.join("csr_integrity.bin")).unwrap();
        std::fs::remove_file(seg_dir.join("hand_players.idx")).unwrap();
        let ro_l0 = Database::open_read_only(&db_path).unwrap();
        let seg_l0 = &ro_l0.segments()[0];
        let mut cache_l0 = HashMap::new();
        assert!(matches!(ro_l0.validate_segment_csr_rooms(seg_l0), Err(StorageError::Corrupt { .. })));
        assert!(matches!(
            ro_l0.validate_pid_hands_in_segment(seg_l0, alpha_pid, &mut cache_l0),
            Err(StorageError::Corrupt { .. })
        ));
        assert!(matches!(
            ro_l0.validate_segment_all_player_rooms_and_recs(seg_l0),
            Err(StorageError::Corrupt { .. })
        ));
        drop(ro_l0);

        // Pure legacy L0 with `_pad == 0` (stripped room tags) must still reject untagged multi-room mix
        let csr_path = seg_dir.join("player_csr.idx");
        let mut csr_raw = std::fs::read(&csr_path).unwrap();
        let csr_entries: &mut [PlayerCsrEntry] = bytemuck::cast_slice_mut(&mut csr_raw);
        for e in csr_entries.iter_mut() {
            e._pad = 0;
        }
        std::fs::write(&csr_path, &csr_raw).unwrap();
        let ro_l0_untagged = Database::open_read_only(&db_path).unwrap();
        let seg_untagged = &ro_l0_untagged.segments()[0];
        assert!(matches!(
            ro_l0_untagged.validate_segment_csr_rooms(seg_untagged),
            Err(StorageError::Corrupt { .. })
        ));
    }

    // C. PDCSR002: zstd-9 repack passes, 2049th-hand last-block mutation rejects immediately (H1 and L1)
    {
        let db_path = base_dir.join("pdcsr002_2049.pddb");
        let alpha_pid = {
            let mut db = Database::open_or_create(&db_path).unwrap();
            let mut hands = Vec::with_capacity(2049);
            for i in 0..2049u64 {
                hands.push(make_room_2p_canonical(
                    Room::PokerStars,
                    100 + i,
                    "Alpha",
                    "Bravo",
                    HoleCards::parse_tokens("As Ah"),
                    HoleCards::EMPTY,
                    1,
                ));
            }
            db.ingest_hands("2049.txt", hands, vec![]).unwrap();
            db.resolve_player_id(Room::PokerStars, "Alpha").unwrap().unwrap()
        };
        let seg_dir = first_segment_dir(&db_path);
        let seg = SegmentReader::open(&seg_dir).unwrap();
        let recs = seg.read_all_player_hands_ephemeral().unwrap();
        assert_eq!(recs.len(), 4098);
        drop(seg);

        let repack_recs = |rows: &[pd_model::PlayerHandRec]| {
            let mut zst_out = Vec::new();
            let mut blk_entries = Vec::new();
            let mut offset = 0u64;
            for (bi, chunk) in rows.chunks(pd_storage::PLAYER_BLOCK_RECS).enumerate() {
                let comp = compress_block(bytemuck::cast_slice(chunk), 9).unwrap();
                blk_entries.push(PlayerBlockEntry {
                    first_rec_idx: (bi * pd_storage::PLAYER_BLOCK_RECS) as u64,
                    rec_count: chunk.len() as u32,
                    compressed_len: comp.len() as u32,
                    block_offset: offset,
                });
                offset += comp.len() as u64;
                zst_out.extend_from_slice(&comp);
            }
            std::fs::write(seg_dir.join("player_hands.zst"), &zst_out).unwrap();
            std::fs::write(seg_dir.join("player_blocks.idx"), bytemuck::cast_slice(&blk_entries)).unwrap();
        };
        repack_recs(&recs);

        {
            let ro = Database::open_read_only(&db_path).unwrap();
            let s = &ro.segments()[0];
            assert!(s.ensure_csr_integrity().unwrap());
            let mut cache = HashMap::new();
            ro.validate_pid_hands_in_segment(s, alpha_pid, &mut cache).unwrap();
            ro.validate_segment_all_player_rooms_and_recs(s).unwrap();
        }

        let mut mut_recs = recs;
        let last_bravo_idx = mut_recs
            .iter()
            .position(|r| r.hand_local_idx == 2048 && r.seat_no == 2)
            .unwrap();
        mut_recs[last_bravo_idx].seat_no = 1;
        repack_recs(&mut_recs);

        {
            let ro = Database::open_read_only(&db_path).unwrap();
            let s = &ro.segments()[0];
            assert!(matches!(s.ensure_csr_integrity(), Err(StorageError::Corrupt { .. })));
            let mut cache = HashMap::new();
            assert!(matches!(
                ro.validate_pid_hands_in_segment(s, alpha_pid, &mut cache),
                Err(StorageError::Corrupt { .. })
            ));
            assert!(matches!(
                ro.validate_segment_all_player_rooms_and_recs(s),
                Err(StorageError::Corrupt { .. })
            ));
        }

        // L1 (strip csr_integrity.bin, keep hand_players.idx): multi-player scan + PID validate still catch block 1 dupe!
        std::fs::remove_file(seg_dir.join("csr_integrity.bin")).unwrap();
        {
            let ro = Database::open_read_only(&db_path).unwrap();
            let s = &ro.segments()[0];
            let mut cache = HashMap::new();
            assert!(matches!(
                ro.validate_pid_hands_in_segment(s, alpha_pid, &mut cache),
                Err(StorageError::Corrupt { .. })
            ));
            assert!(matches!(
                s.read_multi_player_hands_ephemeral(&[(alpha_pid, None, None)], 0, false, |_, _, _| true),
                Err(StorageError::Corrupt { .. })
            ));
            assert!(matches!(
                ro.read_multi_player_hands_checked(s, &[(alpha_pid, None, None)], 0, false, None, |_, _, _| true),
                Err(StorageError::Corrupt { .. })
            ));
        }
    }

    // D. R6-B1-SIG: peek_manifest_meta().db_snapshot_sig matches Database::db_snapshot_sig() across empty, overlay, rollback
    {
        let db_path = base_dir.join("b1_sig.pddb");
        let sig_empty_peek = {
            let mut db = Database::open_or_create(&db_path).unwrap();
            let r1 = db
                .ingest_hands(
                    "u1.txt",
                    vec![make_room_2p_canonical(
                        Room::PokerStars,
                        1,
                        "Alpha",
                        "Bravo",
                        HoleCards::parse_tokens("As Ah"),
                        HoleCards::EMPTY,
                        1,
                    )],
                    vec![],
                )
                .unwrap();
            assert!(r1.upload_id > 0);
            db.db_snapshot_sig()
        };
        let peek_empty = Database::read_lightweight_summary(&db_path).unwrap();
        assert_eq!(peek_empty.db_snapshot_sig, sig_empty_peek);

        let u2_id = {
            let mut db = Database::open_or_create(&db_path).unwrap();
            let r2 = db
                .ingest_hands(
                    "u2.txt",
                    vec![make_room_2p_canonical(
                        Room::PokerStars,
                        1,
                        "Alpha",
                        "Bravo",
                        HoleCards::parse_tokens("As Ah"),
                        HoleCards::parse_tokens("Kd Qc"),
                        2,
                    )],
                    vec![],
                )
                .unwrap();
            assert_eq!(r2.cards_merged, 1);
            let open_sig = db.db_snapshot_sig();
            drop(db);
            let peek_ov = Database::read_lightweight_summary(&db_path).unwrap();
            assert_eq!(peek_ov.db_snapshot_sig, open_sig);
            assert_ne!(peek_ov.db_snapshot_sig, sig_empty_peek);
            r2.upload_id
        };

        let mut db = Database::open_or_create(&db_path).unwrap();
        assert!(db.rollback_upload(u2_id).unwrap());
        let open_rb = db.db_snapshot_sig();
        drop(db);
        let peek_rb = Database::read_lightweight_summary(&db_path).unwrap();
        assert_eq!(peek_rb.db_snapshot_sig, open_rb);
        assert_eq!(peek_rb.stats.card_overlays_live, 0);
    }

    let _ = std::fs::remove_dir_all(&base_dir);
}

fn copy_dir_recursive(src: &Path, dst: &Path) {
    fn rec(s: &Path, d: &Path) {
        std::fs::create_dir_all(d).unwrap();
        for entry in std::fs::read_dir(s).unwrap() {
            let entry = entry.unwrap();
            let sp = entry.path();
            let dp = d.join(entry.file_name());
            if sp.is_dir() {
                rec(&sp, &dp);
            } else {
                std::fs::copy(&sp, &dp).unwrap();
            }
        }
    }
    let _ = std::fs::remove_dir_all(dst);
    rec(src, dst);
}

#[test]
fn v5100_wave7_pdcsr003_and_old_mix_l1() {
    let base_dir = std::env::temp_dir().join(format!("pd_wave7_b2_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base_dir);
    std::fs::create_dir_all(&base_dir).unwrap();

    let copy_dir = copy_dir_recursive;

    let repack_seg_recs = |seg_dir: &Path, level: i32, recs: &[pd_model::PlayerHandRec]| {
        let blk_bytes = std::fs::read(seg_dir.join("player_blocks.idx")).unwrap();
        let mut blks: Vec<PlayerBlockEntry> = bytemuck::cast_slice(&blk_bytes).to_vec();
        let mut out_zst = Vec::new();
        for blk in &mut blks {
            let start = blk.first_rec_idx as usize;
            let end = start + blk.rec_count as usize;
            let raw: &[u8] = bytemuck::cast_slice(&recs[start..end]);
            let comp = compress_block(raw, level).unwrap();
            blk.block_offset = out_zst.len() as u64;
            blk.compressed_len = comp.len() as u32;
            out_zst.extend_from_slice(&comp);
        }
        std::fs::write(seg_dir.join("player_hands.zst"), &out_zst).unwrap();
        std::fs::write(seg_dir.join("player_blocks.idx"), bytemuck::cast_slice(&blks)).unwrap();
    };

    let strip_csr_tags = |seg_dir: &Path| {
        let csr_path = seg_dir.join("player_csr.idx");
        let csr_bytes = std::fs::read(&csr_path).unwrap();
        let mut entries: Vec<PlayerCsrEntry> = bytemuck::cast_slice(&csr_bytes).to_vec();
        for e in &mut entries {
            e._pad = 0;
        }
        std::fs::write(&csr_path, bytemuck::cast_slice(&entries)).unwrap();
    };

    let make_2p_gg = |uid: u64, p1: &str, p2: &str| -> CanonicalHand {
        let raw = RawParsedHand {
            room: Room::GGPoker,
            room_hand_id: format!("GG{}", 900_000 + uid),
            tournament_id: None,
            table_name: format!("B2GG_{uid}"),
            game_type: GameType::Nlh,
            format: GameFormat::Cash,
            currency: Currency::Usd,
            table_max: 6,
            button_seat: 1,
            timestamp_utc: 1_764_590_400 + uid as i64,
            sb_units: 5_000,
            bb_units: 10_000,
            ante_units: 0,
            straddle_units: 0,
            buyin_cents: 0,
            bounty_pool_cents: 0,
            tournament_level: 0,
            rake_units: 0,
            splash_fee_units: 0,
            splash_dropped_units: 0,
            jackpot_units: 0,
            cashout_fee_units: 0,
            total_pot_reported: Some(10_000),
            is_rit: false,
            is_two_boards: false,
            is_bomb_pot: false,
            buyin_currency: Currency::Chips,
            buyin_known: false,
            fixed_short_bb: false,
            seats: vec![
                RawSeat {
                    seat_no: 1,
                    player_name: p1.into(),
                    starting_stack: 500_000,
                    bounty: 0,
                    hole_cards: HoleCards::parse_tokens("As Ah"),
                    is_hero: true,
                    is_sitting_out: false,
                    showed_hand: false,
                    mucked_hand: false,
                },
                RawSeat {
                    seat_no: 2,
                    player_name: p2.into(),
                    starting_stack: 500_000,
                    bounty: 0,
                    hole_cards: HoleCards::EMPTY,
                    is_hero: false,
                    is_sitting_out: false,
                    showed_hand: false,
                    mucked_hand: false,
                },
            ],
            events: vec![
                RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, 5_000),
                RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, 10_000),
                RawEvent::simple(1, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(2, Street::Preflop, ActionKind::UncalledReturn, 5_000),
                RawEvent::simple(2, Street::Preflop, ActionKind::Collect, 10_000),
            ],
            boards: BoardSet::EMPTY,
            raw_text: format!("Poker Hand #HD{}", 900_000 + uid),
        };
        canonicalize_and_verify(raw, uid, 1).unwrap()
    };

    // --- 1. PDCSR003: equal-length bit flip + Block 1 mutation caught even when querying Block 0 PID ---
    {
        let db_path = base_dir.join("pdcsr003_4100.pddb");
        let mut hands = Vec::with_capacity(2050);
        for i in 0..2048u64 {
            hands.push(make_2p_canonical(1 + i, "Alpha", "Bravo"));
        }
        hands.push(make_2p_canonical(5000, "Charlie", "Delta"));
        hands.push(make_2p_gg(5001, "GgA", "GgB"));

        let mut db = Database::open_or_create(&db_path).unwrap();
        db.ingest_hands("pdcsr003.txt", hands, vec![]).unwrap();
        let alpha_pid = db.resolve_player_id(Room::PokerStars, "Alpha").unwrap().unwrap();
        let bravo_pid = db.resolve_player_id(Room::PokerStars, "Bravo").unwrap().unwrap();
        let delta_pid = db.resolve_player_id(Room::PokerStars, "Delta").unwrap().unwrap();
        drop(db);

        let orig_seg = first_segment_dir(&db_path);
        let csr_bytes = std::fs::read(orig_seg.join("player_csr.idx")).unwrap();
        let csrs: Vec<PlayerCsrEntry> = bytemuck::cast_slice(&csr_bytes).to_vec();
        let alpha_csr = csrs.iter().find(|c| c.player_id == alpha_pid).unwrap();
        let bravo_csr = csrs.iter().find(|c| c.player_id == bravo_pid).unwrap();
        assert!(alpha_csr.offset + alpha_csr.count as u64 <= 4096);
        assert!(bravo_csr.offset + bravo_csr.count as u64 <= 4096);
        let blk_bytes = std::fs::read(orig_seg.join("player_blocks.idx")).unwrap();
        let blks: Vec<PlayerBlockEntry> = bytemuck::cast_slice(&blk_bytes).to_vec();
        assert_eq!(blks.len(), 2);
        assert_eq!(blks[0].rec_count, 4096);

        let orig_recs = SegmentReader::open(&orig_seg)
            .unwrap()
            .read_all_player_hands_ephemeral()
            .unwrap();

        // 1a. Clean zstd-9 repack (different .zst bytes, identical uncompressed blocks) MUST pass
        let db_repack = base_dir.join("pdcsr003_repack.pddb");
        copy_dir(&db_path, &db_repack);
        repack_seg_recs(&first_segment_dir(&db_repack), 9, &orig_recs);
        {
            let ro = Database::open_read_only(&db_repack).unwrap();
            let s = &ro.segments()[0];
            s.ensure_csr_integrity().unwrap();
            let recs = ro
                .read_multi_player_hands_checked(
                    s,
                    &[(alpha_pid, None, None)],
                    0,
                    false,
                    None,
                    |_, _, _| true,
                )
                .unwrap();
            assert_eq!(recs.len(), 2048);
        }

        // 1b. Equal-length 1-bit flip in Block 1 of player_hands.zst (touching nothing else) -> REJECTED!
        let db_flip = base_dir.join("pdcsr003_flip_blk1.pddb");
        copy_dir(&db_path, &db_flip);
        let flip_seg = first_segment_dir(&db_flip);
        let zst_path = flip_seg.join("player_hands.zst");
        let mut zst_bytes = std::fs::read(&zst_path).unwrap();
        *zst_bytes.last_mut().unwrap() ^= 1;
        std::fs::write(&zst_path, &zst_bytes).unwrap();
        {
            let ro = Database::open_read_only(&db_flip).unwrap();
            let s = &ro.segments()[0];
            assert!(matches!(s.ensure_csr_integrity(), Err(StorageError::Corrupt { .. })));
            assert!(matches!(
                ro.read_multi_player_hands_checked(s, &[(alpha_pid, None, None)], 0, false, None, |_, _, _| true),
                Err(StorageError::Corrupt { .. })
            ));
        }

        // 1c. Mutate Delta's seat_no in Block 1 and recompress keeping Block 0 & csr_integrity.bin untouched -> REJECTED!
        let db_mut = base_dir.join("pdcsr003_mut_blk1.pddb");
        copy_dir(&db_path, &db_mut);
        let mut mut_recs = orig_recs;
        let delta_rec = mut_recs.iter_mut().find(|r| r.player_id == delta_pid).unwrap();
        delta_rec.seat_no = 1;
        repack_seg_recs(&first_segment_dir(&db_mut), 3, &mut_recs);
        {
            let ro = Database::open_read_only(&db_mut).unwrap();
            let s = &ro.segments()[0];
            assert!(matches!(s.ensure_csr_integrity(), Err(StorageError::Corrupt { .. })));
            assert!(matches!(
                ro.read_multi_player_hands_checked(s, &[(alpha_pid, None, None)], 0, false, None, |_, _, _| true),
                Err(StorageError::Corrupt { .. })
            ));
        }
    }

    // --- 2. oldMix*L1: _pad == 0 + csr_integrity.bin removed + hand_players.idx KEPT on multi-room segment ---
    {
        let db_path = base_dir.join("old_mix_base.pddb");
        let mut db = Database::open_or_create(&db_path).unwrap();
        // Upload 1: register GgC (pid=1) & GgA (pid=2) in Room::GGPoker
        db.ingest_hands("mix_u1.txt", vec![make_2p_gg(10, "GgC", "GgA")], vec![])
            .unwrap();
        // Upload 2: mixed-room segment (PokerStars Bravo/Alpha x2049 -> 4098 recs across Block 0..1 + GGPoker GgC/GgD x1)
        let mut u2 = Vec::with_capacity(2050);
        for i in 0..2049u64 {
            u2.push(make_2p_canonical(100 + i, "Bravo", "Alpha"));
        }
        u2.push(make_2p_gg(5000, "GgC", "GgD"));
        db.ingest_hands("mix_u2.txt", u2, vec![]).unwrap();

        let gga_pid = db.resolve_player_id(Room::GGPoker, "GgA").unwrap().unwrap();
        let bravo_pid = db.resolve_player_id(Room::PokerStars, "Bravo").unwrap().unwrap();
        let alpha_pid = db.resolve_player_id(Room::PokerStars, "Alpha").unwrap().unwrap();
        drop(db);

        let seg2_orig = segment_dirs_sorted(&db_path)[1].clone();
        let seg2_recs = SegmentReader::open(&seg2_orig)
            .unwrap()
            .read_all_player_hands_ephemeral()
            .unwrap();

        // 2a. Clean legacy L1 (_pad == 0, csr_integrity.bin deleted, hand_players.idx KEPT) MUST pass
        let db_l1_clean = base_dir.join("old_mix_clean_l1.pddb");
        copy_dir(&db_path, &db_l1_clean);
        let seg2_clean = segment_dirs_sorted(&db_l1_clean)[1].clone();
        std::fs::remove_file(seg2_clean.join("csr_integrity.bin")).unwrap();
        strip_csr_tags(&seg2_clean);
        assert!(seg2_clean.join("hand_players.idx").is_file());
        {
            let ro = Database::open_read_only(&db_l1_clean).unwrap();
            let s2 = &ro.segments()[1];
            assert!(!s2.all_csr_have_room_tags());
            let recs = ro
                .read_multi_player_hands_checked(s2, &[(alpha_pid, None, None)], 0, false, None, |_, _, _| true)
                .unwrap();
            assert_eq!(recs.len(), 2049);
        }

        // 2b. Peer seat duplicate under L1 (_pad == 0 + hand_players.idx kept) -> REJECTED!
        let db_l1_seat = base_dir.join("old_mix_seat_l1.pddb");
        copy_dir(&db_l1_clean, &db_l1_seat);
        let seg2_seat = segment_dirs_sorted(&db_l1_seat)[1].clone();
        let mut seat_recs = seg2_recs.clone();
        let bravo_h0 = seat_recs
            .iter_mut()
            .find(|r| r.player_id == bravo_pid && r.hand_local_idx == 0)
            .unwrap();
        bravo_h0.seat_no = 2;
        repack_seg_recs(&seg2_seat, 3, &seat_recs);
        {
            let ro = Database::open_read_only(&db_l1_seat).unwrap();
            let s2 = &ro.segments()[1];
            assert!(matches!(
                ro.read_multi_player_hands_checked(s2, &[(alpha_pid, None, None)], 0, false, None, |_, _, _| true),
                Err(StorageError::Corrupt { .. })
            ));
        }

        // 2c. Peer room mismatch with matching rec.player_id == csr.player_id & sorted CSR under L1 -> REJECTED!
        let db_l1_room = base_dir.join("old_mix_room_l1.pddb");
        copy_dir(&db_l1_clean, &db_l1_room);
        let seg2_room = segment_dirs_sorted(&db_l1_room)[1].clone();
        let mut room_recs = seg2_recs;
        for r in &mut room_recs {
            if r.player_id == bravo_pid {
                r.player_id = gga_pid;
            }
        }
        repack_seg_recs(&seg2_room, 3, &room_recs);
        let csr_path = seg2_room.join("player_csr.idx");
        let csr_raw = std::fs::read(&csr_path).unwrap();
        let mut csr_entries: Vec<PlayerCsrEntry> = bytemuck::cast_slice(&csr_raw).to_vec();
        let bravo_csr = csr_entries.iter_mut().find(|e| e.player_id == bravo_pid).unwrap();
        bravo_csr.player_id = gga_pid;
        std::fs::write(&csr_path, bytemuck::cast_slice(&csr_entries)).unwrap();
        // With binding intact (Option B: CSR check on CSR/read paths, not open), open succeeds and CSR/read fails immediately.
        {
            let ro_bound = Database::open_read_only(&db_l1_room).unwrap();
            let s2_bound = &ro_bound.segments()[1];
            assert!(matches!(
                s2_bound.ensure_csr_valid(),
                Err(StorageError::Corrupt { .. })
            ));
            assert!(matches!(
                ro_bound.read_multi_player_hands_checked(s2_bound, &[(alpha_pid, None, None)], 0, false, None, |_, _, _| true),
                Err(StorageError::Corrupt { .. })
            ));
        }
        // After stripping bindings to simulate an unbound legacy L1 segment, read checks STILL reject!
        let _ = std::fs::remove_file(seg2_room.join("segment_binding.bin"));
        let man_path = db_l1_room.join("manifest.json");
        let man_txt = std::fs::read_to_string(&man_path).unwrap();
        let mut man_val: serde_json::Value = serde_json::from_str(&man_txt).unwrap();
        if let Some(obj) = man_val.as_object_mut() {
            obj.remove("segment_bindings");
        }
        std::fs::write(&man_path, serde_json::to_vec_pretty(&man_val).unwrap()).unwrap();
        {
            let ro = Database::open_read_only(&db_l1_room).unwrap();
            let s2 = &ro.segments()[1];
            assert!(matches!(
                ro.read_multi_player_hands_checked(s2, &[(alpha_pid, None, None)], 0, false, None, |_, _, _| true),
                Err(StorageError::Corrupt { .. })
            ));
        }
    }

    let _ = std::fs::remove_dir_all(&base_dir);
}

#[test]
fn v5100_wave8_binding_e0_foreign_and_window_count() {
    let base_dir = std::env::temp_dir().join(format!("pd_wave8_b2_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base_dir);
    std::fs::create_dir_all(&base_dir).unwrap();

    let make_seat_hand = |uid: u64, ts: i64, p1: &str, p2: &str| -> CanonicalHand {
        let raw = RawParsedHand {
            room: Room::PokerStars,
            room_hand_id: format!("{}", 800_000 + uid),
            tournament_id: None,
            table_name: format!("W8_{uid}"),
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
            rake_units: 0,
            splash_fee_units: 0,
            splash_dropped_units: 0,
            jackpot_units: 0,
            cashout_fee_units: 0,
            total_pot_reported: Some(10_000),
            is_rit: false,
            is_two_boards: false,
            is_bomb_pot: false,
            buyin_currency: Currency::Chips,
            buyin_known: false,
            fixed_short_bb: false,
            seats: vec![
                RawSeat {
                    seat_no: 1,
                    player_name: p1.into(),
                    starting_stack: 500_000,
                    bounty: 0,
                    hole_cards: HoleCards::parse_tokens("As Kh"),
                    is_hero: true,
                    is_sitting_out: false,
                    showed_hand: false,
                    mucked_hand: false,
                },
                RawSeat {
                    seat_no: 2,
                    player_name: p2.into(),
                    starting_stack: 500_000,
                    bounty: 0,
                    hole_cards: HoleCards::EMPTY,
                    is_hero: false,
                    is_sitting_out: false,
                    showed_hand: false,
                    mucked_hand: false,
                },
            ],
            events: vec![
                RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, 5_000),
                RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, 10_000),
                RawEvent::simple(1, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(2, Street::Preflop, ActionKind::UncalledReturn, 5_000),
                RawEvent::simple(2, Street::Preflop, ActionKind::Collect, 10_000),
            ],
            boards: BoardSet::EMPTY,
            raw_text: format!(
                "PokerStars Hand #{}: Hold'em No Limit ($0.05/$0.10 USD)\nTable 'W8_{uid}' 6-max\nSeat 1: {p1} ($5 in chips)\nSeat 2: {p2} ($5 in chips)\n",
                800_000 + uid
            ),
        };
        canonicalize_and_verify(raw, uid, 1).unwrap()
    };

    let strip_manifest_bindings = |db_dir: &Path| {
        let p = db_dir.join("manifest.json");
        let txt = std::fs::read_to_string(&p).unwrap();
        let mut v: serde_json::Value = serde_json::from_str(&txt).unwrap();
        if let Some(obj) = v.as_object_mut() {
            obj.remove("segment_bindings");
        }
        std::fs::write(&p, serde_json::to_vec_pretty(&v).unwrap()).unwrap();
    };

    // --- 1. bitHeader & duplicate active_segments (R6-B2-E0) ---
    {
        let db_triple = base_dir.join("triple.pddb");
        let mut db = Database::open_or_create(&db_triple).unwrap();
        db.ingest_hands(
            "t1.txt",
            vec![make_seat_hand(1, 1_700_000_010, "Alpha", "Echo"), make_seat_hand(2, 1_700_000_020, "Alpha", "Echo")],
            vec![],
        )
        .unwrap();
        db.ingest_hands(
            "t2.txt",
            vec![make_seat_hand(3, 1_700_000_030, "Alpha", "Echo"), make_seat_hand(4, 1_700_000_040, "Alpha", "Echo")],
            vec![],
        )
        .unwrap();
        db.ingest_hands(
            "t3.txt",
            vec![make_seat_hand(5, 1_700_000_050, "Alpha", "Echo"), make_seat_hand(6, 1_700_000_060, "Alpha", "Echo")],
            vec![],
        )
        .unwrap();
        let alpha_pid = db.resolve_player_id(Room::PokerStars, "Alpha").unwrap().unwrap();
        assert_eq!(
            db.count_player_hands_in_time_window(alpha_pid, None, None).unwrap(),
            6
        );
        assert_eq!(
            db.count_player_hands_in_time_window(alpha_pid, Some(1_700_000_020), Some(1_700_000_050))
                .unwrap(),
            4
        );
        assert_eq!(
            db.count_player_hands_in_time_window(alpha_pid, Some(1_700_000_030), Some(1_700_000_030))
                .unwrap(),
            1
        );
        assert_eq!(
            db.count_player_hands_in_time_window(alpha_pid, Some(1_700_000_100), None).unwrap(),
            0
        );
        drop(db);

        let db_bh = base_dir.join("bit_header.pddb");
        copy_dir_recursive(&db_triple, &db_bh);
        let hdr3_path = segment_dirs_sorted(&db_bh)[2].join("header.bin");
        let mut hdr3 = std::fs::read(&hdr3_path).unwrap();
        assert_eq!(hdr3[12], 3);
        hdr3[12] = 1; // Flip segment_id 3 -> 1 at byte offset 12
        std::fs::write(&hdr3_path, &hdr3).unwrap();
        assert!(matches!(
            Database::read_lightweight_summary(&db_bh),
            Err(StorageError::Corrupt { .. })
        ));
        assert!(matches!(
            Database::open_read_only(&db_bh),
            Err(StorageError::Corrupt { .. })
        ));

        let db_dup_man = base_dir.join("dup_manifest.pddb");
        copy_dir_recursive(&db_triple, &db_dup_man);
        let mp = db_dup_man.join("manifest.json");
        let mut mv: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&mp).unwrap()).unwrap();
        mv["active_segments"] = serde_json::json!([1, 1, 3]);
        std::fs::write(&mp, serde_json::to_vec_pretty(&mv).unwrap()).unwrap();
        assert!(matches!(
            Database::open_read_only(&db_dup_man),
            Err(StorageError::Corrupt { .. })
        ));
    }

    // --- 2. otherSwap (R8-B2-FOREIGN) vs whole-DB copy vs restore verify ---
    {
        let paired_dir = base_dir.join("paired.pddb");
        let mut paired = Database::open_or_create(&paired_dir).unwrap();
        paired
            .ingest_hands(
                "p1.txt",
                vec![
                    make_seat_hand(1, 1_700_100_010, "Alpha", "Echo"),
                    make_seat_hand(2, 1_700_100_020, "Alpha", "Echo"),
                ],
                vec![],
            )
            .unwrap();
        paired
            .ingest_hands(
                "p2.txt",
                vec![
                    make_seat_hand(3, 1_700_100_030, "Alpha", "Echo"),
                    make_seat_hand(4, 1_700_100_040, "Alpha", "Echo"),
                ],
                vec![],
            )
            .unwrap();
        let paired_alpha = paired
            .resolve_player_id(Room::PokerStars, "Alpha")
            .unwrap()
            .unwrap();
        let paired_uuid = paired.db_uuid().to_string();
        assert!(paired.verify_restore_integrity().unwrap().ok);
        drop(paired);

        let other_dir = base_dir.join("other.pddb");
        let mut other = Database::open_or_create(&other_dir).unwrap();
        other
            .ingest_hands(
                "o1.txt",
                vec![
                    make_seat_hand(1, 1_700_100_010, "Foxtrot", "Hotel"),
                    make_seat_hand(2, 1_700_100_020, "Foxtrot", "Hotel"),
                ],
                vec![],
            )
            .unwrap();
        other
            .ingest_hands(
                "o2.txt",
                vec![
                    make_seat_hand(3, 1_700_100_030, "Hotel", "Foxtrot"),
                    make_seat_hand(4, 1_700_100_040, "Hotel", "Foxtrot"),
                ],
                vec![],
            )
            .unwrap();
        drop(other);

        // 2a. Legitimate whole-DB copy rotates UUID and passes verify + reads cleanly!
        let whole_copy = base_dir.join("whole_copy.pddb");
        copy_dir_recursive(&paired_dir, &whole_copy);
        {
            let ro_copy = Database::open_read_only(&whole_copy).unwrap();
            assert_ne!(ro_copy.db_uuid(), paired_uuid);
            let rep = ro_copy.verify_restore_integrity().unwrap();
            assert!(rep.ok, "whole-DB copy failed verify: {rep:?}");
            assert_eq!(rep.bound_segments, 2);
            assert_eq!(ro_copy.player_hand_count(paired_alpha), 4);
        }
        {
            let mut rw_copy = Database::open_or_create(&whole_copy).unwrap();
            assert_ne!(rw_copy.db_uuid(), paired_uuid);
            let comp = rw_copy.compact_segments().unwrap();
            assert_eq!(comp.hands_kept, 4);
            let rep = rw_copy.verify_restore_integrity().unwrap();
            assert!(rep.ok, "post-compaction verify failed: {rep:?}");
            assert_eq!(rep.bound_segments, 1);
        }

        // 2b. Foreign segment swap (valid donor hashes, even with identical header.bin) fails on open via hands_hash / payload hashes
        let swap_bound = base_dir.join("other_swap_bound.pddb");
        copy_dir_recursive(&paired_dir, &swap_bound);
        copy_dir_recursive(
            &segment_dirs_sorted(&other_dir)[1],
            &segment_dirs_sorted(&swap_bound)[1],
        );
        assert!(matches!(
            Database::open_read_only(&swap_bound),
            Err(StorageError::Corrupt { .. })
        ));

        // 2b-hdr. Foreign segment swap with different header bounds ALSO fails read_lightweight_summary via header_hash
        let other_hdr_dir = base_dir.join("other_hdr.pddb");
        let mut other_hdr = Database::open_or_create(&other_hdr_dir).unwrap();
        other_hdr
            .ingest_hands(
                "oh1.txt",
                vec![
                    make_seat_hand(1, 1_700_100_010, "Foxtrot", "Hotel"),
                    make_seat_hand(2, 1_700_100_020, "Foxtrot", "Hotel"),
                ],
                vec![],
            )
            .unwrap();
        other_hdr
            .ingest_hands(
                "oh2.txt",
                vec![
                    make_seat_hand(3, 1_700_200_030, "Hotel", "Foxtrot"),
                    make_seat_hand(4, 1_700_200_040, "Hotel", "Foxtrot"),
                ],
                vec![],
            )
            .unwrap();
        drop(other_hdr);
        let swap_hdr_bound = base_dir.join("other_swap_hdr_bound.pddb");
        copy_dir_recursive(&paired_dir, &swap_hdr_bound);
        copy_dir_recursive(
            &segment_dirs_sorted(&other_hdr_dir)[1],
            &segment_dirs_sorted(&swap_hdr_bound)[1],
        );
        assert!(matches!(
            Database::read_lightweight_summary(&swap_hdr_bound),
            Err(StorageError::Corrupt { .. })
        ));
        assert!(matches!(
            Database::open_read_only(&swap_hdr_bound),
            Err(StorageError::Corrupt { .. })
        ));

        // 2b-strip-sidecar: stripping sidecar segment_binding.bin on a bound manifest still fails open via manifest binding
        let swap_strip = base_dir.join("other_swap_strip_sidecar.pddb");
        copy_dir_recursive(&swap_bound, &swap_strip);
        let _ = std::fs::remove_file(segment_dirs_sorted(&swap_strip)[1].join("segment_binding.bin"));
        assert!(matches!(
            Database::open_read_only(&swap_strip),
            Err(StorageError::Corrupt { .. })
        ));

        // 2b-forge-sidecar-isomorphic: donor with identical header/CSR/HandRec skeleton + forged sidecar still fails verify_restore_integrity raw check
        let swap_forge = base_dir.join("other_swap_forge_sidecar.pddb");
        copy_dir_recursive(&swap_bound, &swap_forge);
        std::fs::copy(
            segment_dirs_sorted(&paired_dir)[1].join("segment_binding.bin"),
            segment_dirs_sorted(&swap_forge)[1].join("segment_binding.bin"),
        )
        .unwrap();
        {
            let ro_forge = Database::open_read_only(&swap_forge).unwrap();
            let rep = ro_forge.verify_restore_integrity().unwrap();
            assert!(
                !rep.ok && (!rep.errors.is_empty() || !rep.raw_name_mismatches.is_empty()),
                "forged isomorphic sidecar must fail verify_restore_integrity: {rep:?}"
            );
        }

        // 2b-forge-sidecar-distinct-hands: non-isomorphic HandRec payload under forged sidecar fails full segment validation + restore verify
        let swap_forge_distinct = base_dir.join("other_swap_forge_distinct.pddb");
        copy_dir_recursive(&swap_forge, &swap_forge_distinct);
        {
            let hp = segment_dirs_sorted(&swap_forge_distinct)[1].join("hands.bin");
            let mut hbytes = std::fs::read(&hp).unwrap();
            let hrecs: &mut [pd_model::HandRec] = bytemuck::cast_slice_mut(&mut hbytes);
            hrecs[0].bb_units = 20_000;
            std::fs::write(&hp, &hbytes).unwrap();
        }
        {
            let ro_fd = Database::open_read_only(&swap_forge_distinct).unwrap();
            let s2_fd = &ro_fd.segments()[1];
            assert!(matches!(
                ro_fd.validate_segment_all_player_rooms_and_recs(s2_fd),
                Err(StorageError::Corrupt { .. })
            ));
            assert!(!ro_fd.verify_restore_integrity().unwrap().ok);
        }

        // 2c. Even with manifest.segment_bindings stripped, sidecar segment_binding.bin STILL catches foreign dict across H1/L1/L0!
        for mode in ["h1", "l1", "l0"] {
            let swap_dir = base_dir.join(format!("other_swap_{mode}.pddb"));
            copy_dir_recursive(&swap_bound, &swap_dir);
            strip_manifest_bindings(&swap_dir);
            let s2_dir = segment_dirs_sorted(&swap_dir)[1].clone();
            if mode == "l1" || mode == "l0" {
                let _ = std::fs::remove_file(s2_dir.join("csr_integrity.bin"));
            }
            if mode == "l0" {
                let _ = std::fs::remove_file(s2_dir.join("hand_players.idx"));
            }
            let ro = Database::open_read_only(&swap_dir).unwrap();
            let s2 = &ro.segments()[1];
            assert!(
                matches!(ro.validate_segment_csr_rooms(s2), Err(StorageError::Corrupt { .. })),
                "mode={mode} should reject foreign dict_hash"
            );
            assert!(
                matches!(
                    ro.read_multi_player_hands_checked(s2, &[(paired_alpha, None, None)], 0, false, None, |_, _, _| true),
                    Err(StorageError::Corrupt { .. })
                ),
                "mode={mode} read should reject foreign dict_hash"
            );
            assert!(!ro.verify_restore_integrity().unwrap().ok);
        }

        // 2d. Completely legacy-unbound foreign swap still fails `verify_restore_integrity()` via raw text names!
        let swap_legacy = base_dir.join("other_swap_legacy_unbound.pddb");
        copy_dir_recursive(&swap_bound, &swap_legacy);
        strip_manifest_bindings(&swap_legacy);
        let _ = std::fs::remove_file(segment_dirs_sorted(&swap_legacy)[1].join("segment_binding.bin"));
        let ro_leg = Database::open_read_only(&swap_legacy).unwrap();
        let rep_leg = ro_leg.verify_restore_integrity().unwrap();
        assert!(!rep_leg.ok);
        assert!(
            !rep_leg.raw_name_mismatches.is_empty(),
            "expected raw name mismatches on unbound foreign swap: {rep_leg:?}"
        );
    }

    let _ = std::fs::remove_dir_all(&base_dir);
}

#[test]
fn v5100_wave9_pdbind02_foreign_swaps_and_zstd9_repack() {
    let base_dir = std::env::temp_dir().join(format!("pd_wave9_bind02_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base_dir);
    std::fs::create_dir_all(&base_dir).unwrap();

    let copy_dir_recursive = |src: &Path, dst: &Path| {
        fn walk(s: &Path, d: &Path) {
            std::fs::create_dir_all(d).unwrap();
            for entry in std::fs::read_dir(s).unwrap().flatten() {
                let p = entry.path();
                let name = entry.file_name();
                if name.to_string_lossy() == ".write.lock" {
                    continue;
                }
                let out = d.join(&name);
                if p.is_dir() {
                    walk(&p, &out);
                } else {
                    std::fs::copy(&p, &out).unwrap();
                }
            }
        }
        walk(src, dst);
    };

    let segment_dirs_sorted = |db_dir: &Path| -> Vec<std::path::PathBuf> {
        let mut dirs: Vec<std::path::PathBuf> = std::fs::read_dir(db_dir.join("segments"))
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            .collect();
        dirs.sort();
        dirs
    };

    let make_seat_hand = |uid: u64, ts: i64, room_hand_id: u64, p1: &str, p2: &str, vpip_p1: bool| -> CanonicalHand {
        let events = if vpip_p1 {
            vec![
                RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, 5_000),
                RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, 10_000),
                RawEvent::simple(1, Street::Preflop, ActionKind::Call, 5_000),
                RawEvent::simple(2, Street::Preflop, ActionKind::Check, 0),
                RawEvent::simple(2, Street::Preflop, ActionKind::Collect, 20_000),
            ]
        } else {
            vec![
                RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, 5_000),
                RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, 10_000),
                RawEvent::simple(1, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(2, Street::Preflop, ActionKind::UncalledReturn, 5_000),
                RawEvent::simple(2, Street::Preflop, ActionKind::Collect, 10_000),
            ]
        };
        let raw = RawParsedHand {
            room: Room::PokerStars,
            room_hand_id: format!("{room_hand_id}"),
            tournament_id: None,
            table_name: format!("W9_{uid}"),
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
            rake_units: 0,
            splash_fee_units: 0,
            splash_dropped_units: 0,
            jackpot_units: 0,
            cashout_fee_units: 0,
            total_pot_reported: Some(if vpip_p1 { 20_000 } else { 10_000 }),
            is_rit: false,
            is_two_boards: false,
            is_bomb_pot: false,
            buyin_currency: Currency::Chips,
            buyin_known: false,
            fixed_short_bb: false,
            seats: vec![
                RawSeat {
                    seat_no: 1,
                    player_name: p1.into(),
                    starting_stack: 500_000,
                    bounty: 0,
                    hole_cards: HoleCards::parse_tokens("As Kh"),
                    is_hero: true,
                    is_sitting_out: false,
                    showed_hand: false,
                    mucked_hand: false,
                },
                RawSeat {
                    seat_no: 2,
                    player_name: p2.into(),
                    starting_stack: 500_000,
                    bounty: 0,
                    hole_cards: HoleCards::EMPTY,
                    is_hero: false,
                    is_sitting_out: false,
                    showed_hand: false,
                    mucked_hand: false,
                },
            ],
            events,
            boards: BoardSet::EMPTY,
            raw_text: format!(
                "PokerStars Hand #{room_hand_id}: Hold'em No Limit ($0.05/$0.10 USD)\nTable 'W9_{uid}' 6-max\nSeat 1: {p1} ($5 in chips)\nSeat 2: {p2} ($5 in chips)\n*** HOLE CARDS ***\n"
            ),
        };
        canonicalize_and_verify(raw, uid, 1).unwrap()
    };

    // 1. paired <- twin: identical players, CSR, header, HandRec — only seats swapped in seg_000002
    {
        let paired_dir = base_dir.join("paired.pddb");
        let twin_dir = base_dir.join("twin.pddb");
        let alpha_pid = {
            let mut db = Database::open_or_create(&paired_dir).unwrap();
            db.ingest_hands(
                "s1.txt",
                vec![
                    make_seat_hand(1, 1_700_200_010, 910_001, "Alpha", "Echo", true),
                    make_seat_hand(2, 1_700_200_020, 910_002, "Alpha", "Echo", true),
                ],
                vec![],
            )
            .unwrap();
            db.ingest_hands(
                "s2.txt",
                vec![
                    make_seat_hand(3, 1_700_200_030, 910_003, "Alpha", "Echo", true),
                    make_seat_hand(4, 1_700_200_040, 910_004, "Alpha", "Echo", true),
                ],
                vec![],
            )
            .unwrap();
            db.resolve_player_id(Room::PokerStars, "Alpha").unwrap().unwrap()
        };
        {
            let mut db = Database::open_or_create(&twin_dir).unwrap();
            db.ingest_hands(
                "s1.txt",
                vec![
                    make_seat_hand(1, 1_700_200_010, 910_001, "Alpha", "Echo", true),
                    make_seat_hand(2, 1_700_200_020, 910_002, "Alpha", "Echo", true),
                ],
                vec![],
            )
            .unwrap();
            db.ingest_hands(
                "s2.txt",
                vec![
                    make_seat_hand(3, 1_700_200_030, 910_003, "Echo", "Alpha", true),
                    make_seat_hand(4, 1_700_200_040, 910_004, "Echo", "Alpha", true),
                ],
                vec![],
            )
            .unwrap();
        }

        // 1a. Donor sidecar intact on swap -> fails IMMEDIATELY on open
        let twin_swap = base_dir.join("twin_swap.pddb");
        copy_dir_recursive(&paired_dir, &twin_swap);
        copy_dir_recursive(&segment_dirs_sorted(&twin_dir)[1], &segment_dirs_sorted(&twin_swap)[1]);
        assert!(matches!(
            Database::open_read_only(&twin_swap),
            Err(StorageError::Corrupt { .. })
        ));

        // 1b. Forged recipient segment_binding.bin across H1, L1, L0 -> fails player_blocks_digest / player_hands_logical_hash
        for mode in ["h1", "l1", "l0"] {
            let forged = base_dir.join(format!("twin_forged_{mode}.pddb"));
            copy_dir_recursive(&twin_swap, &forged);
            let s2_forged = segment_dirs_sorted(&forged)[1].clone();
            std::fs::copy(
                segment_dirs_sorted(&paired_dir)[1].join("segment_binding.bin"),
                s2_forged.join("segment_binding.bin"),
            )
            .unwrap();
            if mode == "l1" || mode == "l0" {
                let _ = std::fs::remove_file(s2_forged.join("csr_integrity.bin"));
            }
            if mode == "l0" {
                let _ = std::fs::remove_file(s2_forged.join("hand_players.idx"));
            }
            let ro = Database::open_read_only(&forged).unwrap();
            let s2 = &ro.segments()[1];
            let mut cache = HashMap::new();
            assert!(
                matches!(ro.validate_segment_csr_rooms(s2), Err(StorageError::Corrupt { .. })),
                "paired<-twin forged {mode}: validate_segment_csr_rooms must fail"
            );
            assert!(
                matches!(
                    ro.validate_pid_hands_in_segment(s2, alpha_pid, &mut cache),
                    Err(StorageError::Corrupt { .. })
                ),
                "paired<-twin forged {mode}: validate_pid_hands_in_segment must fail"
            );
            assert!(
                matches!(
                    ro.read_multi_player_hands_checked(s2, &[(alpha_pid, None, None)], 0, false, None, |_, _, _| true),
                    Err(StorageError::Corrupt { .. })
                ),
                "paired<-twin forged {mode}: read_multi_player_hands_checked must fail"
            );
            assert!(!ro.verify_restore_integrity().unwrap().ok);
        }

        // 1c. Stripped legacy-unbound self-consistent twin explicitly reports legacy_unbound_segments + boundary warnings,
        // and mismatched raw vs PlayerHandRec seat order (same Alpha+Echo names, flipped Seat 1 <-> Seat 2) fails raw_name_mismatches!
        let legacy_twin = base_dir.join("twin_legacy_unbound.pddb");
        copy_dir_recursive(&twin_swap, &legacy_twin);
        let _ = std::fs::remove_file(segment_dirs_sorted(&legacy_twin)[1].join("segment_binding.bin"));
        let mp = legacy_twin.join("manifest.json");
        let mut mv: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&mp).unwrap()).unwrap();
        if let Some(obj) = mv.as_object_mut() {
            obj.remove("segment_bindings");
        }
        std::fs::write(&mp, serde_json::to_vec_pretty(&mv).unwrap()).unwrap();
        let ro_leg = Database::open_read_only(&legacy_twin).unwrap();
        let rep_leg = ro_leg.verify_restore_integrity().unwrap();
        assert_eq!(rep_leg.legacy_unbound_segments, 1);
        assert!(
            rep_leg.warnings.iter().any(|w| w.contains("PDBIND02")),
            "expected explicit legacy boundary warning: {rep_leg:?}"
        );
        drop(ro_leg);

        // If recipient raw_blocks.zst/raw_index.bin sits beside twin's swapped player_hands.zst (same Alpha & Echo names!),
        // legacy Seat N -> name verification STILL catches the seat flip!
        let s2_leg = segment_dirs_sorted(&legacy_twin)[1].clone();
        let s2_paired = segment_dirs_sorted(&paired_dir)[1].clone();
        std::fs::copy(s2_paired.join("raw_blocks.zst"), s2_leg.join("raw_blocks.zst")).unwrap();
        std::fs::copy(s2_paired.join("raw_index.bin"), s2_leg.join("raw_index.bin")).unwrap();
        let ro_seat_flip = Database::open_read_only(&legacy_twin).unwrap();
        let rep_flip = ro_seat_flip.verify_restore_integrity().unwrap();
        assert!(
            !rep_flip.ok && !rep_flip.raw_name_mismatches.is_empty(),
            "seat-number mismatch between Seat N raw text and PlayerHandRec must fail: {rep_flip:?}"
        );

        // 1d. Partial swaps under recipient's PDBIND02 sidecar:
        // - events-only swap (twin/seg_000002 events.zst + event_blocks.idx into paired/seg_000002) fails both runtime event read & verify
        let events_only_swap = base_dir.join("twin_events_only_swap.pddb");
        copy_dir_recursive(&paired_dir, &events_only_swap);
        let s2_ev = segment_dirs_sorted(&events_only_swap)[1].clone();
        let s2_twin = segment_dirs_sorted(&twin_dir)[1].clone();
        std::fs::copy(s2_twin.join("events.zst"), s2_ev.join("events.zst")).unwrap();
        std::fs::copy(s2_twin.join("event_blocks.idx"), s2_ev.join("event_blocks.idx")).unwrap();
        let ev_donor_diff = make_seat_hand(99, 1_700_200_050, 910_099, "Alpha", "Echo", false);
        let _ = ev_donor_diff;
        drop(ro_seat_flip);
        let paired_mod_ev_donor = base_dir.join("paired_ev_donor.pddb");
        {
            let mut db = Database::open_or_create(&paired_mod_ev_donor).unwrap();
            db.ingest_hands(
                "s1.txt",
                vec![
                    make_seat_hand(1, 1_700_200_010, 910_001, "Alpha", "Echo", true),
                    make_seat_hand(2, 1_700_200_020, 910_002, "Alpha", "Echo", true),
                ],
                vec![],
            )
            .unwrap();
            db.ingest_hands(
                "s2.txt",
                vec![
                    make_seat_hand(3, 1_700_200_030, 910_003, "Alpha", "Echo", false),
                    make_seat_hand(4, 1_700_200_040, 910_004, "Alpha", "Echo", true),
                ],
                vec![],
            )
            .unwrap();
        }
        let s2_ev_donor = segment_dirs_sorted(&paired_mod_ev_donor)[1].clone();
        std::fs::copy(s2_ev_donor.join("events.zst"), s2_ev.join("events.zst")).unwrap();
        std::fs::copy(s2_ev_donor.join("event_blocks.idx"), s2_ev.join("event_blocks.idx")).unwrap();
        {
            let ro_ev_only = Database::open_read_only(&events_only_swap).unwrap();
            let s2_r = &ro_ev_only.segments()[1];
            let hand_ref = &s2_r.hands()[0];
            let mut ev_buf = Vec::new();
            assert!(
                matches!(s2_r.read_hand_events(hand_ref), Err(StorageError::Corrupt { .. })),
                "events-only swap must fail read_hand_events at runtime"
            );
            assert!(
                matches!(s2_r.read_event_block_into(0, &mut ev_buf), Err(StorageError::Corrupt { .. })),
                "events-only swap must fail read_event_block_into at runtime"
            );
            assert!(!ro_ev_only.verify_restore_integrity().unwrap().ok);
        }

        // - raw-only swap (twin/seg_000002 raw_blocks.zst + raw_index.bin into paired/seg_000002) fails both runtime raw read & verify
        let raw_only_swap = base_dir.join("twin_raw_only_swap.pddb");
        copy_dir_recursive(&paired_dir, &raw_only_swap);
        let s2_raw = segment_dirs_sorted(&raw_only_swap)[1].clone();
        std::fs::copy(s2_twin.join("raw_blocks.zst"), s2_raw.join("raw_blocks.zst")).unwrap();
        std::fs::copy(s2_twin.join("raw_index.bin"), s2_raw.join("raw_index.bin")).unwrap();
        {
            let ro_raw_only = Database::open_read_only(&raw_only_swap).unwrap();
            let s2_r = &ro_raw_only.segments()[1];
            assert!(
                matches!(s2_r.read_raw_hand(0), Err(StorageError::Corrupt { .. })),
                "raw-only swap must fail read_raw_hand at runtime"
            );
            assert!(!ro_raw_only.verify_restore_integrity().unwrap().ok);
        }
    }

    // 2. independentTarget <- independentDonor: 9-hand segment, ONLY hand index 7 mutated (#8100007 -> #8111123)
    {
        let tgt_dir = base_dir.join("ind_target.pddb");
        let dnr_dir = base_dir.join("ind_donor.pddb");
        let mut t1 = Vec::new();
        let mut t2 = Vec::new();
        let mut d2 = Vec::new();
        for i in 0..2u64 {
            t1.push(make_seat_hand(1 + i, 1_700_300_000 + i as i64, 8_100_000 + i, "Alpha", "Echo", true));
        }
        for i in 0..9u64 {
            let uid = 10 + i;
            let h_t = make_seat_hand(uid, 1_700_300_100 + i as i64, 8_100_000 + i, "Alpha", "Echo", true);
            t2.push(h_t);
            let h_d = if i == 7 {
                make_seat_hand(uid, 1_700_300_100 + i as i64, 8_111_123, "Echo", "Alpha", false)
            } else {
                make_seat_hand(uid, 1_700_300_100 + i as i64, 8_100_000 + i, "Alpha", "Echo", true)
            };
            d2.push(h_d);
        }
        let alpha_pid = {
            let mut db = Database::open_or_create(&tgt_dir).unwrap();
            db.ingest_hands("s1.txt", t1.clone(), vec![]).unwrap();
            db.ingest_hands("s2.txt", t2, vec![]).unwrap();
            db.resolve_player_id(Room::PokerStars, "Alpha").unwrap().unwrap()
        };
        {
            let mut db = Database::open_or_create(&dnr_dir).unwrap();
            db.ingest_hands("s1.txt", t1, vec![]).unwrap();
            db.ingest_hands("s2.txt", d2, vec![]).unwrap();
        }
        let ind_swap = base_dir.join("ind_swap.pddb");
        copy_dir_recursive(&tgt_dir, &ind_swap);
        copy_dir_recursive(&segment_dirs_sorted(&dnr_dir)[1], &segment_dirs_sorted(&ind_swap)[1]);
        assert!(matches!(
            Database::open_read_only(&ind_swap),
            Err(StorageError::Corrupt { .. })
        ));

        // Even with recipient's segment_binding.bin forged onto donor's seg_000002, hands_hash catches index 7!
        let ind_forged = base_dir.join("ind_forged.pddb");
        copy_dir_recursive(&ind_swap, &ind_forged);
        std::fs::copy(
            segment_dirs_sorted(&tgt_dir)[1].join("segment_binding.bin"),
            segment_dirs_sorted(&ind_forged)[1].join("segment_binding.bin"),
        )
        .unwrap();
        let ro_f = Database::open_read_only(&ind_forged).unwrap();
        let s2 = &ro_f.segments()[1];
        let mut cache = HashMap::new();
        assert!(matches!(ro_f.validate_segment_csr_rooms(s2), Err(StorageError::Corrupt { .. })));
        assert!(matches!(
            ro_f.validate_pid_hands_in_segment(s2, alpha_pid, &mut cache),
            Err(StorageError::Corrupt { .. })
        ));
        assert!(matches!(
            ro_f.validate_segment_all_player_rooms_and_recs(s2),
            Err(StorageError::Corrupt { .. })
        ));
        assert!(!ro_f.verify_restore_integrity().unwrap().ok);

        // 2b. Events-only swap (identical hands/players/CSR, only events.zst differs under recipient's sidecar) caught by verify_restore_integrity!
        let ev_donor_dir = base_dir.join("ev_donor.pddb");
        let mut ev_s1 = Vec::new();
        let mut ev_s2 = Vec::new();
        for i in 0..2u64 {
            ev_s1.push(make_seat_hand(1 + i, 1_700_300_000 + i as i64, 8_100_000 + i, "Alpha", "Echo", true));
        }
        for i in 0..9u64 {
            let uid = 10 + i;
            let h = if i == 3 {
                make_seat_hand(uid, 1_700_300_100 + i as i64, 8_100_000 + i, "Alpha", "Echo", false)
            } else {
                make_seat_hand(uid, 1_700_300_100 + i as i64, 8_100_000 + i, "Alpha", "Echo", true)
            };
            ev_s2.push(h);
        }
        {
            let mut db = Database::open_or_create(&ev_donor_dir).unwrap();
            db.ingest_hands("s1.txt", ev_s1, vec![]).unwrap();
            db.ingest_hands("s2.txt", ev_s2, vec![]).unwrap();
        }
        let ev_tamper_dir = base_dir.join("ev_tamper.pddb");
        copy_dir_recursive(&tgt_dir, &ev_tamper_dir);
        let s2_src_ev = segment_dirs_sorted(&ev_donor_dir)[1].clone();
        let s2_dst_ev = segment_dirs_sorted(&ev_tamper_dir)[1].clone();
        std::fs::copy(s2_src_ev.join("events.zst"), s2_dst_ev.join("events.zst")).unwrap();
        std::fs::copy(s2_src_ev.join("event_blocks.idx"), s2_dst_ev.join("event_blocks.idx")).unwrap();
        let ro_ev = Database::open_read_only(&ev_tamper_dir).unwrap();
        let rep_ev = ro_ev.verify_restore_integrity().unwrap();
        assert!(
            !rep_ev.ok
                && rep_ev
                    .errors
                    .iter()
                    .any(|e| e.contains("events_logical_hash")),
            "events-only tamper must fail verify_restore_integrity via events_logical_hash: {rep_ev:?}"
        );
    }

    // 3. Positive control: zstd-9 repack + whole-DB copy + compaction preserve PDBIND02 and pass verify!
    {
        let pos_dir = base_dir.join("pos.pddb");
        let alpha_pid = {
            let mut db = Database::open_or_create(&pos_dir).unwrap();
            db.ingest_hands(
                "p1.txt",
                vec![
                    make_seat_hand(1, 1_700_400_010, 920_001, "Alpha", "Echo", true),
                    make_seat_hand(2, 1_700_400_020, 920_002, "Alpha", "Echo", true),
                ],
                vec![],
            )
            .unwrap();
            db.resolve_player_id(Room::PokerStars, "Alpha").unwrap().unwrap()
        };
        let seg1_dir = segment_dirs_sorted(&pos_dir)[0].clone();
        let recs = SegmentReader::open(&seg1_dir).unwrap().read_all_player_hands_ephemeral().unwrap();
        let mut zst_out = Vec::new();
        let mut blk_entries = Vec::new();
        let mut offset = 0u64;
        for (bi, chunk) in recs.chunks(pd_storage::PLAYER_BLOCK_RECS).enumerate() {
            let comp = compress_block(bytemuck::cast_slice(chunk), 9).unwrap();
            blk_entries.push(PlayerBlockEntry {
                first_rec_idx: (bi * pd_storage::PLAYER_BLOCK_RECS) as u64,
                rec_count: chunk.len() as u32,
                compressed_len: comp.len() as u32,
                block_offset: offset,
            });
            offset += comp.len() as u64;
            zst_out.extend_from_slice(&comp);
        }
        std::fs::write(seg1_dir.join("player_hands.zst"), &zst_out).unwrap();
        std::fs::write(seg1_dir.join("player_blocks.idx"), bytemuck::cast_slice(&blk_entries)).unwrap();

        let ro_repack = Database::open_read_only(&pos_dir).unwrap();
        ro_repack.validate_segment_csr_rooms(&ro_repack.segments()[0]).unwrap();
        assert!(ro_repack.verify_restore_integrity().unwrap().ok);
        drop(ro_repack);

        let pos_copy = base_dir.join("pos_copy.pddb");
        copy_dir_recursive(&pos_dir, &pos_copy);
        let mut rw = Database::open_or_create(&pos_copy).unwrap();
        assert!(rw.verify_restore_integrity().unwrap().ok);
        assert_eq!(rw.compact_segments().unwrap().hands_kept, 2);
        assert_eq!(rw.player_hand_count(alpha_pid), 2);
        assert!(rw.verify_restore_integrity().unwrap().ok);
    }

    let _ = std::fs::remove_dir_all(&base_dir);
}

#[test]
fn v5100_wave10_pdbind02_88b_events_zst_repack_and_v1_hybrid() {
    let base_dir = std::env::temp_dir().join(format!("pd_wave10_bind02_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base_dir);
    std::fs::create_dir_all(&base_dir).unwrap();

    let copy_dir_recursive = |src: &Path, dst: &Path| {
        fn walk(s: &Path, d: &Path) {
            std::fs::create_dir_all(d).unwrap();
            for entry in std::fs::read_dir(s).unwrap().flatten() {
                let p = entry.path();
                let name = entry.file_name();
                if name.to_string_lossy() == ".write.lock" {
                    continue;
                }
                let out = d.join(&name);
                if p.is_dir() {
                    walk(&p, &out);
                } else {
                    std::fs::copy(&p, &out).unwrap();
                }
            }
        }
        walk(src, dst);
    };

    let src_dir = base_dir.join("src_88b.pddb");
    {
        let mut db = Database::open_or_create(&src_dir).unwrap();
        db.ingest_hands(
            "w10.txt",
            vec![
                make_2p_canonical(1, "Alpha", "Bravo"),
                make_2p_canonical(2, "Alpha", "Bravo"),
            ],
            vec![],
        )
        .unwrap();
    }

    // 1. Freshly written PDBIND02 is 88 bytes with bit (1 << 2) HAS_EVENTS_ZST_HASH and 13 segment files.
    let s1 = segment_dirs_sorted(&src_dir).into_iter().next().unwrap();
    let s1_file_count = std::fs::read_dir(&s1)
        .unwrap()
        .flatten()
        .filter(|e| e.path().is_file())
        .count();
    assert_eq!(s1_file_count, 13, "expected 13 files in bound segment");
    let bind_bytes = std::fs::read(s1.join("segment_binding.bin")).unwrap();
    assert_eq!(bind_bytes.len(), 88);
    assert_eq!(&bind_bytes[0..8], b"PDBIND02");
    let bind_flags = u32::from_le_bytes(bind_bytes[12..16].try_into().unwrap());
    assert_ne!(bind_flags & (1 << 2), 0, "expected HAS_EVENTS_ZST_HASH bit set");
    let orig_hdr_hash = u64::from_le_bytes(bind_bytes[16..24].try_into().unwrap());
    let orig_ev_zst_hash = u64::from_le_bytes(bind_bytes[80..88].try_into().unwrap());
    let hdr_raw = std::fs::read(s1.join("header.bin")).unwrap();
    assert_eq!(xxhash_rust::xxh3::xxh3_64(&hdr_raw), orig_hdr_hash);

    let mv_src: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(src_dir.join("manifest.json")).unwrap())
            .unwrap();
    assert_eq!(
        mv_src["segment_bindings"]["1"]["events_zst_hash"].as_str(),
        Some(format!("{orig_ev_zst_hash:016x}").as_str())
    );

    // Collect uncompressed events & player_hands + repack blocks for later checks.
    let (all_events, all_players, block_dumps): (Vec<EventV2Rec>, Vec<PlayerHandRec>, Vec<(u64, Vec<EventV2Rec>)>) = {
        let seg = SegmentReader::open(&s1).unwrap();
        seg.ensure_events_binding_valid().unwrap();
        let mut evs = Vec::new();
        let mut blks = Vec::new();
        for b in 0..seg.event_block_count() {
            if let Some((_, _, first_off, blk_evs)) = seg.read_event_block_ephemeral(b).unwrap() {
                evs.extend_from_slice(&blk_evs);
                blks.push((first_off, blk_evs));
            }
        }
        let phs = seg.read_all_player_hands_ephemeral().unwrap();
        (evs, phs, blks)
    };
    assert!(!all_events.is_empty());

    // 2. zstd -9 repack of events.zst + event_blocks.idx falls back cleanly to events_logical_hash.
    let repack_dir = base_dir.join("repack_z9.pddb");
    copy_dir_recursive(&src_dir, &repack_dir);
    let s_rep = segment_dirs_sorted(&repack_dir).into_iter().next().unwrap();
    {
        let mut new_zst = Vec::new();
        let mut new_idx = Vec::with_capacity(block_dumps.len());
        let mut off = 0u64;
        for (first_off, blk_evs) in &block_dumps {
            let comp = compress_block(bytemuck::cast_slice(blk_evs), 9).unwrap();
            let comp_len = comp.len() as u32;
            new_zst.extend_from_slice(&comp);
            new_idx.push(EventBlockEntry {
                first_event_offset: *first_off,
                event_count: blk_evs.len() as u32,
                compressed_len: comp_len,
                block_offset: off,
            });
            off += comp_len as u64;
        }
        std::fs::write(s_rep.join("events.zst"), &new_zst).unwrap();
        std::fs::write(s_rep.join("event_blocks.idx"), bytemuck::cast_slice(&new_idx)).unwrap();
    }
    {
        let ro_rep = Database::open_read_only(&repack_dir).unwrap();
        ro_rep.segments()[0].ensure_events_binding_valid().unwrap();
        assert!(ro_rep.verify_restore_integrity().unwrap().ok);
    }

    // 3. Flipping 1 compressed byte in events.zst (keeping length) fails ensure_events_binding_valid.
    let flip_dir = base_dir.join("flip_zst.pddb");
    copy_dir_recursive(&src_dir, &flip_dir);
    let s_flip = segment_dirs_sorted(&flip_dir).into_iter().next().unwrap();
    {
        let ev_zst_path = s_flip.join("events.zst");
        let mut raw_zst = std::fs::read(&ev_zst_path).unwrap();
        let idx_byte = raw_zst.len() - 1;
        raw_zst[idx_byte] ^= 0xFF;
        std::fs::write(&ev_zst_path, &raw_zst).unwrap();
    }
    {
        let ro_flip = Database::open_read_only(&flip_dir).unwrap();
        assert!(matches!(
            ro_flip.segments()[0].ensure_events_binding_valid(),
            Err(StorageError::Corrupt { .. })
        ));
    }

    // 4. 80-byte backward-compat decode: passes iff bit (1 << 2) is cleared; Corrupt if bit (1 << 2) is set.
    let compat80_dir = base_dir.join("compat_80b.pddb");
    copy_dir_recursive(&src_dir, &compat80_dir);
    {
        let mp = compat80_dir.join("manifest.json");
        let mut mv: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&mp).unwrap()).unwrap();
        if let Some(sb_obj) = mv["segment_bindings"]["1"].as_object_mut() {
            sb_obj.remove("events_zst_hash");
        }
        std::fs::write(&mp, serde_json::to_vec_pretty(&mv).unwrap()).unwrap();

        let s80 = segment_dirs_sorted(&compat80_dir).into_iter().next().unwrap();
        let mut b80 = bind_bytes[..80].to_vec();
        // Check first with HAS_EVENTS_ZST_HASH flag STILL set on 80 bytes -> Corrupt!
        std::fs::write(s80.join("segment_binding.bin"), &b80).unwrap();
        assert!(matches!(
            Database::open_read_only(&compat80_dir),
            Err(StorageError::Corrupt { .. })
        ));

        // Now clear HAS_EVENTS_ZST_HASH bit (1 << 2) -> valid 80-byte decode & restore integrity!
        let cleared_flags = bind_flags & !(1 << 2);
        b80[12..16].copy_from_slice(&cleared_flags.to_le_bytes());
        std::fs::write(s80.join("segment_binding.bin"), &b80).unwrap();
        let ro_80 = Database::open_read_only(&compat80_dir).unwrap();
        ro_80.segments()[0].ensure_events_binding_valid().unwrap();
        assert!(ro_80.verify_restore_integrity().unwrap().ok);
    }

    // 5. v1 hybrid segment with PDBIND02 + hand_players.idx: clean passes, mutated events.bin fails!
    let v1_dir = base_dir.join("v1_hybrid.pddb");
    copy_dir_recursive(&src_dir, &v1_dir);
    {
        let sv1 = segment_dirs_sorted(&v1_dir).into_iter().next().unwrap();
        std::fs::write(sv1.join("events.bin"), bytemuck::cast_slice(&all_events)).unwrap();
        std::fs::write(sv1.join("player_hands.bin"), bytemuck::cast_slice(&all_players)).unwrap();
        for f_rm in [
            "events.zst",
            "event_blocks.idx",
            "player_hands.zst",
            "player_blocks.idx",
            "csr_integrity.bin",
        ] {
            let _ = std::fs::remove_file(sv1.join(f_rm));
        }
        let mut hdr_v1: SegmentHeader = *bytemuck::from_bytes(&hdr_raw);
        hdr_v1.version = 1;
        let hdr_v1_bytes = bytemuck::bytes_of(&hdr_v1);
        std::fs::write(sv1.join("header.bin"), hdr_v1_bytes).unwrap();
        let hdr_v1_hash = xxhash_rust::xxh3::xxh3_64(hdr_v1_bytes);

        let mut bind_v1 = bind_bytes.clone();
        let v1_flags = bind_flags & !(1 << 2);
        bind_v1[12..16].copy_from_slice(&v1_flags.to_le_bytes());
        bind_v1[16..24].copy_from_slice(&hdr_v1_hash.to_le_bytes());
        bind_v1[80..88].copy_from_slice(&0u64.to_le_bytes());
        std::fs::write(sv1.join("segment_binding.bin"), &bind_v1).unwrap();

        let mp = v1_dir.join("manifest.json");
        let mut mv: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&mp).unwrap()).unwrap();
        if let Some(sb_obj) = mv["segment_bindings"]["1"].as_object_mut() {
            sb_obj.insert("version".into(), serde_json::json!(1));
            sb_obj.insert(
                "header_hash".into(),
                serde_json::json!(format!("{hdr_v1_hash:016x}")),
            );
            sb_obj.remove("events_zst_hash");
        }
        std::fs::write(&mp, serde_json::to_vec_pretty(&mv).unwrap()).unwrap();

        let ro_v1 = Database::open_read_only(&v1_dir).unwrap();
        let seg_v1 = &ro_v1.segments()[0];
        assert_eq!(seg_v1.version(), 1);
        assert!(seg_v1.has_hand_players_idx());
        seg_v1.ensure_events_binding_valid().unwrap();
        assert!(!seg_v1.try_hand_events_v1(&seg_v1.hands()[0]).unwrap().is_empty());
    }

    let v1_bad_dir = base_dir.join("v1_hybrid_bad.pddb");
    copy_dir_recursive(&v1_dir, &v1_bad_dir);
    {
        let sv1_bad = segment_dirs_sorted(&v1_bad_dir).into_iter().next().unwrap();
        let ev_bin_path = sv1_bad.join("events.bin");
        let mut raw_ev = std::fs::read(&ev_bin_path).unwrap();
        raw_ev[0] ^= 0x01; // Flip first EventV2Rec byte while keeping exact file size
        std::fs::write(&ev_bin_path, &raw_ev).unwrap();

        let ro_v1_bad = Database::open_read_only(&v1_bad_dir).unwrap();
        let seg_bad = &ro_v1_bad.segments()[0];
        assert!(matches!(
            seg_bad.ensure_events_binding_valid(),
            Err(StorageError::Corrupt { .. })
        ));
        assert!(matches!(
            seg_bad.try_hand_events_v1(&seg_bad.hands()[0]),
            Err(StorageError::Corrupt { .. })
        ));
    }

    let _ = std::fs::remove_dir_all(&base_dir);
}
