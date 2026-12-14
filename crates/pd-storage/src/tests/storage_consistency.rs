//! Failure and retry scenarios on disposable databases. Never touch the user's DB.
use super::*;

fn hand(id: u32, cards: &str) -> CanonicalHand {
    make_sample_hand(
        Room::PokerStars,
        &id.to_string(),
        1_700_000_000 + i64::from(id),
        "Hero",
        "Ah Kh",
        "Bob",
        "",
        "Cara",
        cards,
        format!("PokerStars Hand #{id}"),
    )
}

fn fixture() -> (TempDbDir, Database) {
    let dir = TempDbDir::new("consistency");
    let mut db = Database::open_or_create(dir.path()).unwrap();
    db.ingest_hands("first", vec![hand(1, "")], vec![]).unwrap();
    (dir, db)
}

fn sql(dir: &TempDbDir, statement: &str) {
    rusqlite::Connection::open(dir.path().join("meta.sqlite"))
        .unwrap()
        .execute_batch(statement)
        .unwrap();
}

fn fail_summary_writes(dir: &TempDbDir) {
    sql(
        dir,
        "CREATE TRIGGER fail_update BEFORE UPDATE ON player_summary
              BEGIN SELECT RAISE(ABORT, 'synthetic write failure'); END;",
    );
}

fn two_chunks(db: &mut Database) -> u32 {
    let id = db
        .begin_streaming_upload("second", IngestOptions::default())
        .unwrap();
    for n in [2, 3] {
        db.append_upload_chunk(id, vec![hand(n, "")], vec![])
            .unwrap();
    }
    assert!(db.is_summary_dirty());
    id
}

#[test]
fn rollback_failure_keeps_upload_and_counts_live_until_retry() {
    let (dir, mut db) = fixture();
    let hero = db
        .resolve_player_id(Room::PokerStars, "Hero")
        .unwrap()
        .unwrap();
    assert_eq!(db.fast_live_hand_count(), 1);
    fail_summary_writes(&dir);
    assert!(db.rollback_upload(1).is_err());
    assert!(!db.get_upload(1).unwrap().unwrap().tombstoned);
    assert!(db.hand_uid_is_live(1));
    assert_eq!(db.fast_live_hand_count(), 1);
    assert_eq!(db.get_player_summary(hero).unwrap().unwrap().hands, 1);
    sql(&dir, "DROP TRIGGER fail_update");
    assert!(db.rollback_upload(1).unwrap());
    assert_eq!(db.fast_live_hand_count(), 0);
    assert_eq!(db.count_player_summaries().unwrap(), 0);
    assert!(!db.rollback_upload(1).unwrap());
}

#[test]
fn failed_final_flush_can_retry_without_losing_pending_hands() {
    let (dir, mut db) = fixture();
    let hero = db
        .resolve_player_id(Room::PokerStars, "Hero")
        .unwrap()
        .unwrap();
    let id = two_chunks(&mut db);
    fail_summary_writes(&dir);
    assert!(db.finish_streaming_upload(id).is_err());
    assert_eq!(db.get_player_summary(hero).unwrap().unwrap().hands, 3);
    sql(&dir, "DROP TRIGGER fail_update");
    assert_eq!(db.finish_streaming_upload(id).unwrap().hands_inserted, 2);
    assert!(!db.is_summary_dirty());
    drop(db);
    let db = Database::open_read_only(dir.path()).unwrap();
    assert_eq!(db.get_player_summary(hero).unwrap().unwrap().hands, 3);
}

#[test]
fn audit_new_import_recovers_failed_finish_once() {
    let (dir, mut db) = fixture();
    let id = two_chunks(&mut db);
    fail_summary_writes(&dir);
    assert!(db.finish_streaming_upload(id).is_err());
    sql(&dir, "DROP TRIGGER fail_update");

    // A server job ends on error. Retrying the file starts a different upload.
    let retry = db
        .ingest_hands("retry", vec![hand(2, ""), hand(3, ""), hand(4, "")], vec![])
        .unwrap();
    assert_eq!((retry.hands_deduped, retry.hands_inserted), (2, 1));
    assert!(!db.is_summary_dirty());
    assert!(db.rollback_upload(retry.upload_id).unwrap());
    drop(db);
    let db = Database::open_read_only(dir.path()).unwrap();
    let hero = db.resolve_player_id(Room::PokerStars, "Hero").unwrap().unwrap();
    assert_eq!(db.fast_live_hand_count(), 3);
    assert_eq!(db.get_player_summary(hero).unwrap().unwrap().hands, 3);
}

#[test]
fn audit_rollback_recovers_failed_finish_before_subtracting_summary() {
    let (dir, mut db) = fixture();
    let hero = db.resolve_player_id(Room::PokerStars, "Hero").unwrap().unwrap();
    let id = two_chunks(&mut db);
    fail_summary_writes(&dir);
    assert!(db.finish_streaming_upload(id).is_err());
    assert!(matches!(db.rollback_upload(id), Err(StorageError::Sqlite(_))));
    assert!(db.hand_uid_is_live(3));
    assert_eq!(db.get_player_summaries_batch(&[hero]).unwrap()[&hero].hands, 3);
    assert!(db.list_player_ids_by_min_hands(3).unwrap().contains(&hero));

    sql(&dir, "DROP TRIGGER fail_update");
    assert!(db.rollback_upload(id).unwrap());
    assert!(!db.rollback_upload(id).unwrap());
    assert!(!db.is_summary_dirty());
    assert_eq!(db.fast_live_hand_count(), 1);
    assert_eq!(db.get_player_summary(hero).unwrap().unwrap().hands, 1);
}

#[test]
fn audit_compaction_waits_for_live_import_and_recovers_failed_finish() {
    let (dir, mut db) = fixture();
    let id = two_chunks(&mut db);
    let live = db.begin_streaming_upload("live", IngestOptions::default()).unwrap();
    fail_summary_writes(&dir);
    assert!(db.finish_streaming_upload(id).is_err());
    assert!(matches!(db.rollback_upload(id), Err(StorageError::Busy(_))));
    assert!(matches!(db.compact_segments(), Err(StorageError::Busy(_))));
    db.cancel_streaming_upload(live, false).unwrap();
    assert!(matches!(db.compact_segments(), Err(StorageError::Sqlite(_))));
    assert!(db.is_summary_dirty());
    assert!(db.hand_uid_is_live(3));

    sql(&dir, "DROP TRIGGER fail_update");
    assert_eq!(db.compact_segments().unwrap().hands_kept, 3);
    drop(db);
    let db = Database::open_read_only(dir.path()).unwrap();
    let hero = db.resolve_player_id(Room::PokerStars, "Hero").unwrap().unwrap();
    assert!(!db.is_summary_dirty());
    assert_eq!(db.get_player_summary(hero).unwrap().unwrap().hands, 3);
    assert!(db.hand_uid_is_live(3));
}

#[test]
fn summary_rebuild_does_not_double_count_pending_chunks() {
    let (_dir, mut db) = fixture();
    let hero = db
        .resolve_player_id(Room::PokerStars, "Hero")
        .unwrap()
        .unwrap();
    let id = two_chunks(&mut db);
    let expected = db.get_player_summary(hero).unwrap().unwrap();
    db.rebuild_player_summary().unwrap();
    assert_eq!(
        db.get_player_summaries_batch(&[hero]).unwrap()[&hero],
        expected
    );
    db.finish_streaming_upload(id).unwrap();
    assert_eq!(db.get_player_summary(hero).unwrap().unwrap(), expected);
}

#[test]
fn failed_name_decode_does_not_poison_point_or_batch_lookup() {
    let (dir, db) = fixture();
    let hero = db
        .resolve_player_id(Room::PokerStars, "Hero")
        .unwrap()
        .unwrap();
    let bob = db
        .resolve_player_id(Room::PokerStars, "Bob")
        .unwrap()
        .unwrap();
    drop(db);
    sql(&dir, "UPDATE players SET name = X'FF' WHERE name = 'Hero'");
    let db = Database::open_or_create(dir.path()).unwrap();
    let names = db.player_names_batch(&[hero, bob]);
    assert_eq!(names[&bob].1, "Bob");
    assert!(!names.contains_key(&hero));
    sql(&dir, "UPDATE players SET name = 'Hero' WHERE name = X'FF'");
    assert_eq!(
        db.player_name_owned(hero),
        Some((Room::PokerStars, "Hero".to_string()))
    );
}

#[test]
fn discarded_chunk_does_not_hide_uncommitted_cards() {
    let (_dir, mut db) = fixture();
    let id = db
        .begin_streaming_upload("overlay", IngestOptions::default())
        .unwrap();
    let overlay = hand(1, "Qh Qd");
    let key = overlay.hand_rec.dedup_key;
    let fast = db.prepare_dedup_prefilter().unwrap();
    drop(
        db.prepare_upload_chunk(id, vec![overlay.clone()], vec![])
            .unwrap(),
    );
    assert!(!fast.can_fast_skip_duplicate(key, seat_exposed_bit(3)));
    assert_eq!(
        db.append_upload_chunk(id, vec![overlay], vec![])
            .unwrap()
            .cards_merged,
        1
    );
    assert!(fast.can_fast_skip_duplicate(key, seat_exposed_bit(3)));
    assert_eq!(
        db.get_hand_by_uid(1).unwrap().unwrap().players[2].hole_len,
        2
    );
}

#[test]
fn discarded_chunk_does_not_hide_quarantine_entries_on_retry() {
    let (_dir, mut db) = fixture();
    let id = db
        .begin_streaming_upload("broken", IngestOptions::default())
        .unwrap();
    let q = || {
        (
            "PokerStars".into(),
            "PokerStars Hand #775".into(),
            QuarantineReason::InvalidBigBlind,
        )
    };
    drop(db.prepare_upload_chunk(id, vec![], vec![q()]).unwrap());
    let first = db.append_upload_chunk(id, vec![], vec![q(), q()]).unwrap();
    let second = db.append_upload_chunk(id, vec![], vec![q()]).unwrap();
    assert_eq!((first.hands_quarantined, second.hands_quarantined), (1, 0));
    assert_eq!(db.count_quarantine().unwrap(), 1);
}

#[test]
fn late_chunk_after_cancel_cannot_append_an_overlay() {
    let (dir, mut db) = fixture();
    let id = db
        .begin_streaming_upload("cancelled", IngestOptions::default())
        .unwrap();
    let late = db
        .prepare_upload_chunk(id, vec![hand(1, "Qh Qd")], vec![])
        .unwrap()
        .build_segment()
        .unwrap();
    db.cancel_streaming_upload(id, true).unwrap();
    assert!(db.commit_prepared_chunk(late).is_err());
    drop(db);
    let db = Database::open_read_only(dir.path()).unwrap();
    assert_eq!(
        db.get_hand_by_uid(1).unwrap().unwrap().players[2].hole_len,
        0
    );
    assert_eq!(db.stats_summary().unwrap().card_overlays_live, 0);
}

#[test]
fn prepared_work_exclusively_reserves_the_output_segment() {
    let (dir, mut db) = fixture();
    let id = db
        .begin_streaming_upload("parallel", IngestOptions::default())
        .unwrap();
    let pending = db
        .prepare_upload_chunk(id, vec![hand(2, "")], vec![])
        .unwrap();
    assert!(matches!(
        db.prepare_upload_chunk(id, vec![hand(3, "")], vec![]),
        Err(StorageError::Busy(_))
    ));
    let built = pending.build_segment().unwrap();
    assert!(matches!(
        db.prepare_upload_chunk(id, vec![hand(3, "")], vec![]),
        Err(StorageError::Busy(_))
    ));
    drop(db);
    assert!(matches!(
        Database::open_or_create(dir.path()),
        Err(StorageError::Busy(_))
    ));
    drop(built);
    let db = Database::open_or_create(dir.path()).unwrap();
    assert_eq!(db.fast_live_hand_count(), 1);
}

#[test]
fn cannot_commit_chunk_from_another_database_with_same_upload_id() {
    let (_source_dir, mut source) = fixture();
    let (_dest_dir, mut dest) = fixture();
    let id = source
        .begin_streaming_upload("source", IngestOptions::default())
        .unwrap();
    assert_eq!(
        dest.begin_streaming_upload("dest", IngestOptions::default())
            .unwrap(),
        id
    );
    let built = source
        .prepare_upload_chunk(id, vec![hand(2, "")], vec![])
        .unwrap()
        .build_segment()
        .unwrap();
    assert!(dest.commit_prepared_chunk(built).is_err());
    assert_eq!(dest.fast_live_hand_count(), 1);
    assert_eq!(dest.get_upload(id).unwrap().unwrap().hands_inserted, 0);
}

fn corrupt_index(path: &Path) {
    let size = fs::metadata(path).unwrap().len() as usize;
    assert!(size > 0);
    fs::write(path, vec![0u8; size]).unwrap();
}

#[test]
fn corrupt_event_index_cannot_replace_a_good_summary() {
    let (dir, db) = fixture();
    let hero = db
        .resolve_player_id(Room::PokerStars, "Hero")
        .unwrap()
        .unwrap();
    let previous = db.get_player_summary(hero).unwrap();
    drop(db);
    corrupt_index(&dir.path().join("segments/seg_000001/event_blocks.idx"));
    let mut db = Database::open_or_create(dir.path()).unwrap();
    assert!(db.rebuild_player_summary().is_err());
    assert_eq!(db.get_player_summary(hero).unwrap(), previous);
    assert!(db.rollback_upload(1).is_err());
    assert!(db.hand_uid_is_live(1));
}

#[test]
fn missing_player_block_cannot_erase_a_good_summary() {
    let (dir, db) = fixture();
    drop(db);
    corrupt_index(&dir.path().join("segments/seg_000001/player_blocks.idx"));
    let mut db = Database::open_or_create(dir.path()).unwrap();
    assert!(db.rebuild_player_summary().is_err());
    assert_eq!(db.count_player_summaries().unwrap(), 3);
}

#[test]
fn compaction_rejects_repeated_player_positions() {
    let (dir, db) = fixture();
    drop(db);
    let path = dir.path().join("segments/seg_000001/hand_players.idx");
    let mut data = fs::read(&path).unwrap();
    let len = data.len();
    data.copy_within(len - 8..len - 4, len - 4);
    fs::write(path, data).unwrap();
    let mut db = Database::open_or_create(dir.path()).unwrap();
    assert!(db.compact_segments().is_err());
    assert_eq!(db.manifest().active_segments, vec![1]);
}

#[test]
fn compaction_without_position_index_must_not_swallow_decode_errors() {
    let (dir, db) = fixture();
    drop(db);
    let seg = dir.path().join("segments/seg_000001");
    fs::remove_file(seg.join("hand_players.idx")).unwrap();
    fs::write(seg.join("player_hands.zst"), b"bad block").unwrap();
    let mut db = Database::open_or_create(dir.path()).unwrap();
    assert!(db.compact_segments().is_err());
    assert_eq!(db.manifest().active_segments, vec![1]);
}

#[test]
fn compaction_without_position_index_preserves_all_seats() {
    let (dir, db) = fixture();
    let expected = db.get_hand_by_uid(1).unwrap().unwrap().players;
    drop(db);
    fs::remove_file(dir.path().join("segments/seg_000001/hand_players.idx")).unwrap();
    let mut db = Database::open_or_create(dir.path()).unwrap();
    db.compact_segments().unwrap();
    let got = db.get_hand_by_uid(1).unwrap().unwrap().players;
    assert_eq!(
        bytemuck::cast_slice::<_, u8>(&got),
        bytemuck::cast_slice::<_, u8>(&expected)
    );
}

#[test]
fn compaction_must_not_commit_before_the_last_writer_finishes() {
    let (_dir, mut db) = fixture();
    let mut plan = db.begin_compaction_plan().unwrap();
    let mut batch = CompactionBatch::new(&plan);
    let step = db
        .compact_plan_segment(
            &mut plan,
            &mut batch,
            1,
            &mut 0,
            &AtomicBool::new(false),
            &mut |_| {},
        )
        .unwrap();
    assert!(matches!(step, CompactSegmentStep::SegmentDone));
    assert!(db.commit_compaction(&plan, batch).is_err());
    assert_eq!(db.manifest().active_segments, vec![1]);
    assert!(db.hand_uid_is_live(1));
}

fn fail_upload_writes(dir: &TempDbDir) {
    sql(
        dir,
        "CREATE TRIGGER fail_update BEFORE UPDATE ON uploads
              BEGIN SELECT RAISE(ABORT, 'synthetic upload failure'); END;",
    );
}

#[test]
fn retry_failed_chunk_keeps_only_committed_records() {
    let (dir, mut db) = fixture();
    let id = db
        .begin_streaming_upload("retry", IngestOptions::default())
        .unwrap();
    let fast = db.prepare_dedup_prefilter().unwrap();
    let chunk = |db: &mut Database| {
        db.append_upload_chunk(
            id,
            vec![hand(2, ""), hand(1, "Qh Qd")],
            vec![(
                "PokerStars".into(),
                "Hand #invalid".into(),
                QuarantineReason::InvalidBigBlind,
            )],
        )
    };
    fail_upload_writes(&dir);
    assert!(chunk(&mut db).is_err());
    assert_eq!(db.streaming_upload_handle(id).unwrap().chunks_written, 0);
    assert_eq!(
        db.get_hand_by_uid(1).unwrap().unwrap().players[2].hole_len,
        0
    );
    assert!(!fast.can_fast_skip_duplicate(hand(2, "").hand_rec.dedup_key, 0));
    assert_eq!(db.dedup.on_disk_entry_count(), 1);
    assert_eq!(db.count_quarantine().unwrap(), 0);
    sql(&dir, "DROP TRIGGER fail_update");
    let receipt = chunk(&mut db).unwrap();
    assert_eq!(receipt.chunk_index, 1);
    let done = db.finish_streaming_upload(id).unwrap();
    assert_eq!(
        (done.hands_parsed, done.hands_inserted, done.cards_merged),
        (2, 1, 1)
    );
    drop(db);
    let db = Database::open_read_only(dir.path()).unwrap();
    assert_eq!(db.count_quarantine().unwrap(), 1);
    assert_eq!(db.dedup.on_disk_entry_count(), 2);
    assert_eq!(db.stats_summary().unwrap().card_overlays_live, 1);
    let q = fs::read_to_string(dir.path().join("quarantine/upload_000002.jsonl")).unwrap();
    assert_eq!(q.lines().count(), 1);
}

#[test]
fn retry_failed_deferred_chunk_preserves_prior_pending_deltas() {
    let (dir, mut db) = fixture();
    let id = two_chunks(&mut db);
    let hero = db
        .resolve_player_id(Room::PokerStars, "Hero")
        .unwrap()
        .unwrap();
    fail_upload_writes(&dir);
    assert!(
        db.append_upload_chunk(id, vec![hand(4, "")], vec![])
            .is_err()
    );
    assert_eq!(db.get_player_summary(hero).unwrap().unwrap().hands, 3);
    sql(&dir, "DROP TRIGGER fail_update");
    db.append_upload_chunk(id, vec![hand(4, "")], vec![])
        .unwrap();
    let done = db.finish_streaming_upload(id).unwrap();
    assert_eq!(done.hands_inserted, 3);
    assert_eq!(db.get_player_summary(hero).unwrap().unwrap().hands, 4);
}

#[test]
fn retry_fast_duplicate_count_is_recorded_once() {
    let (dir, mut db) = fixture();
    let id = db
        .begin_streaming_upload("retry", IngestOptions::default())
        .unwrap();
    fail_upload_writes(&dir);
    assert!(
        db.record_fast_deduped(id, 7, &["PokerStars".into()])
            .is_err()
    );
    sql(&dir, "DROP TRIGGER fail_update");
    db.record_fast_deduped(id, 7, &["PokerStars".into()])
        .unwrap();
    assert_eq!(db.finish_streaming_upload(id).unwrap().hands_deduped, 7);
    assert_eq!(db.get_upload(id).unwrap().unwrap().hands_parsed, 7);
}

#[test]
fn retry_quarantine_io_error_does_not_publish_cards_or_dedup_keys() {
    let (dir, mut db) = fixture();
    let id = db
        .begin_streaming_upload("retry", IngestOptions::default())
        .unwrap();
    let path = dir.path().join("quarantine/upload_000002.jsonl");
    fs::create_dir(&path).unwrap();
    let result = db.append_upload_chunk(
        id,
        vec![hand(2, ""), hand(1, "Qh Qd")],
        vec![(
            "PokerStars".into(),
            "Hand #invalid".into(),
            QuarantineReason::InvalidBigBlind,
        )],
    );
    assert!(result.is_err());
    assert_eq!(db.dedup.on_disk_entry_count(), 1);
    assert_eq!(db.stats_summary().unwrap().card_overlays_live, 0);
}

#[test]
fn retry_stale_compaction_cannot_reserve_a_committed_segment() {
    let (_dir, mut db) = fixture();
    let mut plan = db.begin_compaction_plan().unwrap();
    let mut batch = CompactionBatch::new(&plan);
    db.ingest_hands("new", vec![hand(2, "")], vec![]).unwrap();
    let result = db.compact_plan_segment(
        &mut plan,
        &mut batch,
        1,
        &mut 0,
        &AtomicBool::new(false),
        &mut |_| {},
    );
    batch.cleanup_staged();
    assert!(matches!(result, Err(StorageError::Busy(_))));
    assert!(db.hand_uid_is_live(2));
}

#[test]
fn compaction_keeps_cards_merged_after_planning_without_a_new_segment() {
    let (dir, mut db) = fixture();
    db.ingest_hands("first cards", vec![hand(1, "Qh Qd"), hand(2, "")], vec![])
        .unwrap();
    let mut plan = db.begin_compaction_plan().unwrap();
    let mut batch = CompactionBatch::new(&plan);
    let receipt = db
        .ingest_hands("more cards", vec![hand(2, "Qh Qd")], vec![])
        .unwrap();
    assert_eq!((receipt.hands_inserted, receipt.cards_merged), (0, 1));
    let cancel = AtomicBool::new(false);
    for id in plan.old_seg_ids.clone() {
        let step = db
            .compact_plan_segment(&mut plan, &mut batch, id, &mut 0, &cancel, &mut |_| {})
            .unwrap();
        assert!(matches!(step, CompactSegmentStep::SegmentDone));
    }
    let writer = batch.take_final_writer().unwrap();
    batch.finish_ready_writer(writer).unwrap();
    let (report, _) = db.commit_compaction(&plan, batch).unwrap();
    assert_eq!((report.overlays_kept, report.overlays_purged), (2, 0));
    drop(db);
    let db = Database::open_read_only(dir.path()).unwrap();
    assert_eq!(
        db.get_hand_by_uid(2).unwrap().unwrap().players[2].hole_len,
        2
    );
}

#[test]
fn retry_compaction_reserves_the_next_segment_until_cleanup() {
    let (_dir, mut db) = fixture();
    let mut plan = db.begin_compaction_plan().unwrap();
    let mut batch = CompactionBatch::new(&plan);
    db.compact_plan_segment(
        &mut plan,
        &mut batch,
        1,
        &mut 0,
        &AtomicBool::new(false),
        &mut |_| {},
    )
    .unwrap();
    let writer = batch.take_final_writer().unwrap();
    batch.finish_ready_writer(writer).unwrap();
    let result = db.ingest_hands("new", vec![hand(2, "")], vec![]);
    batch.cleanup_staged();
    assert!(matches!(result, Err(StorageError::Busy(_))));
    assert_eq!(db.list_uploads().unwrap().len(), 1);
    db.ingest_hands("new", vec![hand(2, "")], vec![]).unwrap();
    assert!(db.hand_uid_is_live(2));
}

#[test]
fn corrupt_hand_players_idx_fails_closed() {
    let (dir, db) = fixture();
    drop(db);
    let path = dir.path().join("segments/seg_000001/hand_players.idx");
    let orig = fs::read(&path).unwrap();

    // Case 1: corrupt offsets[0] (4 > 3)
    let mut rev = orig.clone();
    rev[24..32].copy_from_slice(&4u64.to_le_bytes());
    fs::write(&path, &rev).unwrap();
    let db = Database::open_read_only(dir.path()).unwrap();
    assert!(matches!(db.get_hand_by_uid(1), Err(StorageError::Corrupt { .. })));
    assert!(matches!(
        db.segments()[0].checked_hand_players_index(),
        Err(StorageError::Corrupt { .. })
    ));
    assert!(matches!(
        db.segments()[0].try_hand_players(0),
        Err(StorageError::Corrupt { .. })
    ));
    assert!(matches!(
        db.segments()[0].try_hand_players_ephemeral(0),
        Err(StorageError::Corrupt { .. })
    ));

    // Case 2: shrink last offset below n_player_hands (2 < 3)
    let mut shrunk = orig.clone();
    shrunk[32..40].copy_from_slice(&2u64.to_le_bytes());
    fs::write(&path, &shrunk).unwrap();
    let db2 = Database::open_read_only(dir.path()).unwrap();
    assert!(matches!(db2.get_hand_by_uid(1), Err(StorageError::Corrupt { .. })));

    // Case 3: duplicate seat index position in tail (overwrite positions[1] with positions[0])
    let mut dup_pos = orig;
    let tail_off = 24 + 2 * 8;
    let first_pos = dup_pos[tail_off..tail_off + 4].to_vec();
    dup_pos[tail_off + 4..tail_off + 8].copy_from_slice(&first_pos);
    fs::write(&path, &dup_pos).unwrap();
    let db3 = Database::open_read_only(dir.path()).unwrap();
    assert!(matches!(db3.get_hand_by_uid(1), Err(StorageError::Corrupt { .. })));
    assert!(matches!(
        db3.segments()[0].try_hand_players_ephemeral(0),
        Err(StorageError::Corrupt { .. })
    ));
}

#[test]
fn missing_hand_players_idx_uses_checked_fallback() {
    let (dir, db) = fixture();
    drop(db);
    let path = dir.path().join("segments/seg_000001/hand_players.idx");
    fs::remove_file(&path).unwrap();
    let db = Database::open_read_only(dir.path()).unwrap();
    assert!(matches!(db.segments()[0].checked_hand_players_index(), Ok(None)));
    assert_eq!(db.get_hand_by_uid(1).unwrap().unwrap().players.len(), 3);
    assert_eq!(db.segments()[0].try_hand_players(0).unwrap().len(), 3);
    assert_eq!(
        db.segments()[0].try_hand_players_ephemeral(0).unwrap().len(),
        3
    );
}

#[test]
fn retry_mixed_compaction_preserves_raw_availability() {
    let (dir, mut db) = fixture();
    db.ingest_hands_with_options(
        "no-raw",
        vec![hand(2, "")],
        vec![],
        IngestOptions {
            store_raw_text: false,
        },
    )
    .unwrap();
    db.ingest_hands("raw", vec![hand(3, "")], vec![]).unwrap();
    db.compact_segments().unwrap();
    drop(db);
    let db = Database::open_read_only(dir.path()).unwrap();
    assert!(db.hand_has_raw_text(1));
    assert!(!db.hand_has_raw_text(2));
    assert!(db.hand_has_raw_text(3));
    assert_eq!(db.get_raw_hand_by_uid(2).unwrap(), None);
    assert_eq!(db.get_raw_hand_by_uid_uncached(2).unwrap(), None);
}

#[test]
fn sparse_event_cursor_ids_are_reader_local_and_clearable() {
    use crate::segment::{EventCursor, PlayerEventCache};
    let (_dir, db) = fixture();
    let (_dir2, db2) = fixture();
    let seg = &db.segments()[0];
    let other = &db2.segments()[0];
    assert_eq!(seg.segment_id(), other.segment_id());
    let cache = PlayerEventCache::default();
    let mut buf = Vec::new();
    let expected = seg.read_hand_events(&seg.hands()[0]).unwrap();
    assert!(!expected.is_empty());
    let mut check = |source: &SegmentReader, player, expect_hit: bool| {
        let mut cursor = EventCursor::new(source, &mut buf, Some((&cache, player)));
        // The callback runs only when a fresh block must be read.
        let mut read = false;
        let events = cursor
            .read(0, || {
                read = true;
                false
            })
            .unwrap();
        assert_eq!(read, !expect_hit);
        assert_eq!(
            bytemuck::cast_slice::<_, u8>(events),
            bytemuck::cast_slice::<_, u8>(&expected)
        );
    };
    check(seg, 1, false);
    check(seg, 1, true);
    check(other, 1, false);
    check(other, 1, true);
    check(other, 2, false);
    cache.clear();
    check(other, 2, false);
    let mut cursor = EventCursor::new(seg, &mut buf, None);
    assert!(matches!(
        cursor.read(0, || true),
        Err(StorageError::Cancelled)
    ));
    assert!(cursor.read(u32::MAX, || false).is_err());
}

#[test]
fn p0_01_manifest_write_failure_keeps_summary_exact_on_retry_and_reopen() {
    let dir = TempDbDir::new("p0_01_manifest_fail");
    let mut db = Database::open_or_create(dir.path()).unwrap();
    db.ingest_hands("first", vec![hand(1, "")], vec![]).unwrap();
    let uid = db.begin_streaming_upload("second", IngestOptions::default()).unwrap();
    let batch: Vec<CanonicalHand> = (2..=46).map(|i| hand(i, "")).collect();

    // Simulate OS failure when writing `manifest.json.tmp` during upload #2
    let tmp_blocker = dir.path().join("manifest.json.tmp");
    fs::create_dir_all(&tmp_blocker).unwrap();
    let err = db.append_upload_chunk(uid, batch, vec![]);
    let _ = fs::remove_dir_all(&tmp_blocker);
    assert!(err.is_err(), "blocked manifest.json.tmp must fail chunk commit");

    let _ = db.cancel_streaming_upload(uid, true).unwrap();
    assert_eq!(db.fast_live_hand_count(), 1);
    assert!(!db.is_summary_dirty());
    assert!(db.get_hand_by_uid(2).unwrap().is_none());
    for pid in 1..=3u64 {
        let s = db.get_player_summary(pid).unwrap().unwrap();
        assert_eq!(s.hands, 1, "player {pid} summary must stay 1 before reopen");
    }
    drop(db);

    let db2 = Database::open_or_create(dir.path()).unwrap();
    assert_eq!(db2.fast_live_hand_count(), 1);
    assert!(db2.get_hand_by_uid(2).unwrap().is_none());
    for pid in 1..=3u64 {
        let s = db2.get_player_summary(pid).unwrap().unwrap();
        assert_eq!(s.hands, 1, "player {pid} summary must stay 1 after reopen");
    }
}

#[test]
fn p0_02_corrupt_player_block_returns_err_not_partial_hand() {
    let dir = TempDbDir::new("p0_02_corrupt_ph_blk");
    {
        let mut db = Database::open_or_create(dir.path()).unwrap();
        db.ingest_hands("seed", vec![hand(1, "")], vec![]).unwrap();
    }
    let ph_zst = dir.path().join("segments/seg_000001/player_hands.zst");
    let mut bytes = fs::read(&ph_zst).unwrap();
    assert!(bytes.len() > 20);
    let mid = bytes.len() / 2;
    bytes[mid] ^= 0xFF;
    fs::write(&ph_zst, &bytes).unwrap();

    let db = Database::open_read_only(dir.path()).unwrap();
    assert!(
        db.get_hand_by_uid(1).is_err(),
        "corrupt player_hands.zst must return Err, never partial empty seats"
    );
    assert!(db.get_hand_summary_by_uid(1).is_err());
    assert!(db.segments()[0].try_hand_players(0).is_err());
    assert!(db.segments()[0].try_hand_players_ephemeral(0).is_err());
}

#[test]
fn p0_04_distinct_db_uuids_and_sigs_within_same_second() {
    let dir_a = TempDbDir::new("p0_04_db_a");
    let dir_b = TempDbDir::new("p0_04_db_b");
    let mut db_a = Database::open_or_create(dir_a.path()).unwrap();
    let mut db_b = Database::open_or_create(dir_b.path()).unwrap();
    db_a.ingest_hands("a", vec![hand(1, "Qs Qh")], vec![]).unwrap();
    db_b.ingest_hands("b", vec![hand(1, "Jd Jh")], vec![]).unwrap();

    assert_ne!(db_a.db_uuid(), db_b.db_uuid());
    assert_ne!(db_a.db_snapshot_sig(), db_b.db_snapshot_sig());
    drop(db_a);
    drop(db_b);
    let lw_a = Database::read_lightweight_summary(dir_a.path()).unwrap();
    let lw_b = Database::read_lightweight_summary(dir_b.path()).unwrap();
    assert_ne!(lw_a.db_uuid, lw_b.db_uuid);
    assert_ne!(lw_a.db_snapshot_sig, lw_b.db_snapshot_sig);
}

#[test]
fn wave2_instance_id_and_write_revision_distinct_across_opens() {
    let dir_a = TempDbDir::new("w2_inst_a");
    let dir_b = TempDbDir::new("w2_inst_b");
    let mut db_a = Database::open_or_create(dir_a.path()).unwrap();
    let inst_a1 = db_a.instance_id();
    db_a.ingest_hands("a", vec![hand(1, "As Ks")], vec![]).unwrap();
    drop(db_a);

    let db_a2 = Database::open_read_only(dir_a.path()).unwrap();
    let db_b = Database::open_or_create(dir_b.path()).unwrap();
    assert_ne!(inst_a1, db_a2.instance_id());
    assert_ne!(db_a2.instance_id(), db_b.instance_id());
}
