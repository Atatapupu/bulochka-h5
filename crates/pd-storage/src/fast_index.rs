//! Zero-copy columnar segment sidecars (`seg_XXXXXX/*.bin`) and safe atomic sidecar I/O.
//!
//! All sidecars share a 48-byte [`SidecarHeader`] validating `(magic, version, segment_id,
//! n_hands, n_events, n_player_hands)` against the segment's immutable `header.bin`.
//! Writes always go through `<file>.tmp.<pid>.<tid>.<seq>`, `sync_all`, and atomic `rename`,
//! returning `Ok(false)` cleanly on read-only filesystems without erroring.

use crate::error::{Result, StorageError};
use crate::segment::SegmentReader;
use memmap2::Mmap;
use pd_model::{HandRec, PlayerHandRec, SeatFinRec, SeatPacked, SegmentHeader, SidecarHeader};
use std::collections::hash_map::DefaultHasher;
use std::fs::{self, File};
use std::hash::{Hash, Hasher};
use std::io::{BufWriter, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// Filename inside `seg_XXXXXX/` for the hand-ordered zero-copy seat sidecar.
pub const HAND_SEATS_HOT_FILENAME: &str = "hand_seats_hot.bin";

/// 8-byte magic header for `hand_seats_hot.bin`.
pub const HAND_SEATS_HOT_MAGIC: [u8; 8] = *b"PDDBHSH1";

/// Current format version of `hand_seats_hot.bin`.
pub const HAND_SEATS_HOT_VERSION: u32 = 1;

/// `SidecarHeader.flags` bit: optional `[i64; n_seats]` `rake_units` column is present.
pub const SEATS_FLAG_HAS_RAKE: u32 = 1 << 0;
/// `SidecarHeader.flags` bit: optional `[i64; n_seats]` `splash_units` column is present.
pub const SEATS_FLAG_HAS_SPLASH: u32 = 1 << 1;
/// `SidecarHeader.flags` bit: optional `[i64; n_seats]` `bounty_units` column is present.
pub const SEATS_FLAG_HAS_BOUNTY: u32 = 1 << 2;
/// `SidecarHeader.flags` bit: optional `[u32; n_seats]` `upload_id` column is present
/// (omitted whenever every seat's `upload_id` equals its `HandRec.upload_id`).
pub const SEATS_FLAG_HAS_UPLOAD_IDS: u32 = 1 << 3;

const SEATS_FLAG_KNOWN_MASK: u32 =
    SEATS_FLAG_HAS_RAKE | SEATS_FLAG_HAS_SPLASH | SEATS_FLAG_HAS_BOUNTY | SEATS_FLAG_HAS_UPLOAD_IDS;

const SIDECAR_HEADER_BYTES: usize = std::mem::size_of::<SidecarHeader>();
const _: () = assert!(SIDECAR_HEADER_BYTES == 48);

static SIDECAR_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

#[inline]
const fn align8(n: usize) -> Option<usize> {
    match n.checked_add(7) {
        Some(v) => Some(v & !7),
        None => None,
    }
}

fn thread_id_hash() -> u64 {
    let mut h = DefaultHasher::new();
    std::thread::current().id().hash(&mut h);
    h.finish()
}

pub(crate) fn is_readonly_io_error(e: &std::io::Error) -> bool {
    if matches!(
        e.kind(),
        std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::ReadOnlyFilesystem
    ) {
        return true;
    }
    #[cfg(unix)]
    if let Some(code) = e.raw_os_error() {
        // EPERM (1), EACCES (13), EROFS (30) across macOS & Linux
        if code == 1 || code == 13 || code == 30 {
            return true;
        }
    }
    false
}

/// Read and decode the 48-byte [`SidecarHeader`] from a mapped sidecar buffer.
#[inline]
pub fn read_sidecar_header(bytes: &[u8]) -> Option<SidecarHeader> {
    let hdr_bytes = bytes.get(..SIDECAR_HEADER_BYTES)?;
    bytemuck::try_from_bytes::<SidecarHeader>(hdr_bytes)
        .ok()
        .copied()
}

/// Build the full path `seg_dir/<filename>` for a segment sidecar.
#[inline]
pub(crate) fn sidecar_path_in_dir(seg_dir: &Path, filename: &str) -> PathBuf {
    seg_dir.join(filename)
}

/// Open and memory-map a segment sidecar file, validating its 48-byte [`SidecarHeader`]
/// against `seg_header`, `expected_magic`, and `expected_version`.
/// Returns `None` if missing, truncated, corrupted, stale, or on transient I/O error.
pub(crate) fn open_validated_sidecar_mmap(
    seg_dir: &Path,
    seg_header: &SegmentHeader,
    filename: &str,
    expected_magic: [u8; 8],
    expected_version: u32,
) -> Option<Mmap> {
    let path = seg_dir.join(filename);
    let file = File::open(&path).ok()?;
    let len = file.metadata().ok()?.len();
    if len < SIDECAR_HEADER_BYTES as u64 {
        return None;
    }
    // SAFETY: Sidecar files are written atomically via temp file + rename and never mutated in place.
    let mmap = unsafe { Mmap::map(&file).ok()? };
    let hdr = read_sidecar_header(&mmap)?;
    if !hdr.matches_segment(seg_header, expected_magic, expected_version) {
        return None;
    }
    Some(mmap)
}

/// Atomically write a segment sidecar file with a standard 48-byte [`SidecarHeader`]:
/// writes `<filename>.tmp.<pid>.<tid>.<seq>`, calls `payload_writer`, flushes + `sync_all`,
/// and atomically renames into place.
///
/// Returns:
/// - `Ok(true)` if the sidecar was written (or already installed by a concurrent writer).
/// - `Ok(false)` cleanly without erroring when the segment directory is on a read-only filesystem.
pub(crate) fn write_sidecar_atomic_in_dir<F>(
    seg_dir: &Path,
    seg_header: &SegmentHeader,
    filename: &str,
    magic: [u8; 8],
    version: u32,
    flags: u32,
    payload_writer: F,
) -> Result<bool>
where
    F: FnOnce(&mut BufWriter<File>) -> Result<()>,
{
    let final_path = seg_dir.join(filename);
    let seq = SIDECAR_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_name = format!(
        "{filename}.tmp.{}.{:x}.{seq}",
        std::process::id(),
        thread_id_hash()
    );
    let tmp_path = seg_dir.join(tmp_name);

    let file = match File::create(&tmp_path) {
        Ok(f) => f,
        Err(e) if is_readonly_io_error(&e) => return Ok(false),
        Err(e) => return Err(StorageError::Io(e)),
    };

    let hdr = SidecarHeader::from_segment_header(seg_header, magic, version, flags);
    let write_res: Result<u64> = (|| {
        let mut writer = BufWriter::with_capacity(1 << 20, file);
        writer.write_all(bytemuck::bytes_of(&hdr))?;
        payload_writer(&mut writer)?;
        let inner = writer.into_inner().map_err(|e| e.into_error())?;
        inner.sync_all()?;
        Ok(inner.metadata()?.len())
    })();

    let expected_len = match write_res {
        Ok(len) => len,
        Err(err) => {
            let _ = fs::remove_file(&tmp_path);
            if let StorageError::Io(ref io_err) = err {
                if is_readonly_io_error(io_err) {
                    return Ok(false);
                }
            }
            return Err(err);
        }
    };

    match fs::rename(&tmp_path, &final_path) {
        Ok(()) => Ok(true),
        Err(e) => {
            let _ = fs::remove_file(&tmp_path);
            // Concurrent builder race (especially on Windows where renaming over a mapped file fails):
            // verify header, flags, exact byte length, and (for hand_seats_hot) full payload validity
            // so a corrupt/truncated existing file is never falsely reported as healed.
            if let Some(mm) =
                open_validated_sidecar_mmap(seg_dir, seg_header, filename, magic, version)
            {
                let header_flags_ok = read_sidecar_header(&mm)
                    .is_some_and(|existing| existing.flags == flags);
                let len_ok = (mm.len() as u64) == expected_len;
                let payload_ok = if filename == HAND_SEATS_HOT_FILENAME {
                    HandSeatsHotView::parse(&mm, seg_header).is_some()
                } else {
                    true
                };
                if header_flags_ok && len_ok && payload_ok {
                    return Ok(true);
                }
            }
            if is_readonly_io_error(&e) {
                return Ok(false);
            }
            Err(StorageError::Io(e))
        }
    }
}

/// Summary returned by [`crate::Database::ensure_fast_indexes`] and its cancellable variant.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct FastIndexBuildReport {
    pub segments_total: usize,
    pub segments_already_indexed: usize,
    pub segments_built: usize,
    pub segments_skipped_read_only: usize,
    pub total_bytes_on_disk: u64,
}

/// Zero-copy columnar view over a memory-mapped `seg_XXXXXX/hand_seats_hot.bin` sidecar.
///
/// Seats are laid out in canonical hand order (`hand_local_idx = 0..n_hands`, sorted by `seat_idx`
/// within each hand), matching `hand_players.idx`:
/// - `hp_offsets: &[u32]` (`n_hands + 1` entries, padded to 8-byte boundary)
/// - **Section A (Hot identity/filter, 20 B/seat, split aligned SoA):**
///   - `player_ids: &[u64]`
///   - `preflop_flags: &[u64]`
///   - `packed: &[SeatPacked]` (`seat_idx`, `position`, `hole_len`, `seat_hot_flags`)
/// - **Section B (Financial/graph/stack, 24 B/seat):**
///   - `fin: &[SeatFinRec]` (`net_units`, `ev_net_units`, `starting_stack`)
/// - **Section C (Optional zero-cost-when-absent aligned columns):**
///   - `rake_units: Option<&[i64]>` (present iff any seat in the segment has `rake_units != 0`)
///   - `splash_units: Option<&[i64]>` (present iff any seat in the segment has `splash_units != 0`)
///   - `bounty_units: Option<&[i64]>` (present iff any seat in the segment has `bounty_units != 0`)
///   - `upload_ids: Option<&[u32]>` (present iff any seat's `upload_id != HandRec.upload_id`)
#[derive(Copy, Clone, Debug)]
pub struct HandSeatsHotView<'a> {
    flags: u32,
    hp_offsets: &'a [u32],
    player_ids: &'a [u64],
    preflop_flags: &'a [u64],
    packed: &'a [SeatPacked],
    fin: &'a [SeatFinRec],
    rake_units: Option<&'a [i64]>,
    splash_units: Option<&'a [i64]>,
    bounty_units: Option<&'a [i64]>,
    upload_ids: Option<&'a [u32]>,
}

impl<'a> HandSeatsHotView<'a> {
    /// Validate and slice a zero-copy [`HandSeatsHotView`] from a mapped `hand_seats_hot.bin` buffer.
    /// Returns `None` on any header, flag, alignment, size, or boundary mismatch.
    pub fn parse(bytes: &'a [u8], seg_header: &SegmentHeader) -> Option<Self> {
        let hdr = read_sidecar_header(bytes)?;
        if !hdr.matches_segment(seg_header, HAND_SEATS_HOT_MAGIC, HAND_SEATS_HOT_VERSION) {
            return None;
        }
        if (hdr.flags & !SEATS_FLAG_KNOWN_MASK) != 0 {
            return None;
        }

        let n_hands = usize::try_from(seg_header.n_hands).ok()?;
        let n_seats = usize::try_from(seg_header.n_player_hands).ok()?;
        if n_seats > u32::MAX as usize {
            return None;
        }

        let mut off = SIDECAR_HEADER_BYTES;

        // 1. hp_offsets: [u32; n_hands + 1], padded to 8-byte boundary
        let hp_len = n_hands.checked_add(1)?;
        let hp_bytes = hp_len.checked_mul(4)?;
        let hp_end = off.checked_add(hp_bytes)?;
        let hp_offsets: &'a [u32] = bytemuck::try_cast_slice(bytes.get(off..hp_end)?).ok()?;
        off = align8(hp_end)?;

        // 2. Section A: player_ids ([u64]), preflop_flags ([u64]), packed ([SeatPacked])
        let u64_col_bytes = n_seats.checked_mul(8)?;
        let pid_end = off.checked_add(u64_col_bytes)?;
        let player_ids: &'a [u64] = bytemuck::try_cast_slice(bytes.get(off..pid_end)?).ok()?;
        off = pid_end;

        let pf_end = off.checked_add(u64_col_bytes)?;
        let preflop_flags: &'a [u64] = bytemuck::try_cast_slice(bytes.get(off..pf_end)?).ok()?;
        off = pf_end;

        let packed_bytes = n_seats.checked_mul(4)?;
        let packed_end = off.checked_add(packed_bytes)?;
        let packed: &'a [SeatPacked] = bytemuck::try_cast_slice(bytes.get(off..packed_end)?).ok()?;
        off = align8(packed_end)?;

        // 3. Section B: fin ([SeatFinRec; n_seats], 24 B/seat)
        let fin_bytes = n_seats.checked_mul(std::mem::size_of::<SeatFinRec>())?;
        let fin_end = off.checked_add(fin_bytes)?;
        let fin: &'a [SeatFinRec] = bytemuck::try_cast_slice(bytes.get(off..fin_end)?).ok()?;
        off = fin_end;

        // 4. Section C: optional aligned columns
        let rake_units = if (hdr.flags & SEATS_FLAG_HAS_RAKE) != 0 {
            let end = off.checked_add(u64_col_bytes)?;
            let slice: &'a [i64] = bytemuck::try_cast_slice(bytes.get(off..end)?).ok()?;
            off = end;
            Some(slice)
        } else {
            None
        };

        let splash_units = if (hdr.flags & SEATS_FLAG_HAS_SPLASH) != 0 {
            let end = off.checked_add(u64_col_bytes)?;
            let slice: &'a [i64] = bytemuck::try_cast_slice(bytes.get(off..end)?).ok()?;
            off = end;
            Some(slice)
        } else {
            None
        };

        let bounty_units = if (hdr.flags & SEATS_FLAG_HAS_BOUNTY) != 0 {
            let end = off.checked_add(u64_col_bytes)?;
            let slice: &'a [i64] = bytemuck::try_cast_slice(bytes.get(off..end)?).ok()?;
            off = end;
            Some(slice)
        } else {
            None
        };

        let upload_ids = if (hdr.flags & SEATS_FLAG_HAS_UPLOAD_IDS) != 0 {
            let end = off.checked_add(packed_bytes)?;
            let slice: &'a [u32] = bytemuck::try_cast_slice(bytes.get(off..end)?).ok()?;
            off = align8(end)?;
            Some(slice)
        } else {
            None
        };

        // Strict exact-length check (rejects trailing garbage or truncated files).
        if off != bytes.len() {
            return None;
        }
        if *hp_offsets.first()? != 0 || *hp_offsets.last()? != n_seats as u32 {
            return None;
        }

        Some(Self {
            flags: hdr.flags,
            hp_offsets,
            player_ids,
            preflop_flags,
            packed,
            fin,
            rake_units,
            splash_units,
            bounty_units,
            upload_ids,
        })
    }

    #[inline]
    pub fn flags(&self) -> u32 {
        self.flags
    }

    #[inline]
    pub fn n_hands(&self) -> usize {
        self.hp_offsets.len().saturating_sub(1)
    }

    #[inline]
    pub fn n_seats(&self) -> usize {
        self.player_ids.len()
    }

    #[inline]
    pub fn hp_offsets(&self) -> &'a [u32] {
        self.hp_offsets
    }

    /// Seat slot range `start..end` for `hand_local_idx` (empty if out of bounds).
    #[inline]
    pub fn hand_seat_range(&self, hand_local_idx: usize) -> Range<usize> {
        if hand_local_idx + 1 >= self.hp_offsets.len() {
            return 0..0;
        }
        let start = self.hp_offsets[hand_local_idx] as usize;
        let end = self.hp_offsets[hand_local_idx + 1] as usize;
        let n = self.player_ids.len();
        if start <= end && end <= n {
            start..end
        } else {
            0..0
        }
    }

    #[inline]
    pub fn player_ids(&self) -> &'a [u64] {
        self.player_ids
    }

    #[inline]
    pub fn preflop_flags(&self) -> &'a [u64] {
        self.preflop_flags
    }

    #[inline]
    pub fn packed(&self) -> &'a [SeatPacked] {
        self.packed
    }

    #[inline]
    pub fn fin(&self) -> &'a [SeatFinRec] {
        self.fin
    }

    #[inline]
    pub fn rake_units_col(&self) -> Option<&'a [i64]> {
        self.rake_units
    }

    #[inline]
    pub fn splash_units_col(&self) -> Option<&'a [i64]> {
        self.splash_units
    }

    #[inline]
    pub fn bounty_units_col(&self) -> Option<&'a [i64]> {
        self.bounty_units
    }

    #[inline]
    pub fn upload_ids_col(&self) -> Option<&'a [u32]> {
        self.upload_ids
    }

    #[inline]
    pub fn rake_units(&self, seat_slot: usize) -> i64 {
        self.rake_units.map_or(0, |col| col[seat_slot])
    }

    #[inline]
    pub fn splash_units(&self, seat_slot: usize) -> i64 {
        self.splash_units.map_or(0, |col| col[seat_slot])
    }

    #[inline]
    pub fn bounty_units(&self, seat_slot: usize) -> i64 {
        self.bounty_units.map_or(0, |col| col[seat_slot])
    }

    #[inline]
    pub fn upload_id(&self, seat_slot: usize, hand: &HandRec) -> u32 {
        self.upload_ids
            .map_or(hand.upload_id, |col| col[seat_slot])
    }

    /// Reconstruct a [`PlayerHandRec`] for `(hand_local_idx, seat_slot)` with bit-exact identity,
    /// flags, upload_id, position, stack, and financial columns (Section A + B + C).
    ///
    /// Note: Cold card/class fields (`seat_no`, `hole_cards`, `flop/turn/river_hand_class`) are
    /// zeroed; callers that require hole cards, live card overlays, or postflop hand classes
    /// should read `player_hands.zst` instead.
    #[inline]
    pub fn reconstruct_player_hand_rec(
        &self,
        hand_local_idx: u32,
        seat_slot: usize,
        hand: &HandRec,
    ) -> PlayerHandRec {
        let pk = self.packed[seat_slot];
        let fin = self.fin[seat_slot];
        PlayerHandRec {
            player_id: self.player_ids[seat_slot],
            hand_uid: hand.hand_uid,
            hand_local_idx,
            upload_id: self.upload_id(seat_slot, hand),
            starting_stack: fin.starting_stack,
            bounty_units: self.bounty_units(seat_slot),
            net_units: fin.net_units,
            ev_net_units: fin.ev_net_units,
            rake_units: self.rake_units(seat_slot),
            splash_units: self.splash_units(seat_slot),
            preflop_flags: self.preflop_flags[seat_slot],
            seat_idx: pk.seat_idx(),
            seat_no: 0,
            position: pk.position(),
            hole_len: pk.hole_len(),
            hole_cards: [0u8; 6],
            flop_hand_class: 0,
            turn_hand_class: 0,
            river_hand_class: 0,
            _pad: [0u8; 3],
        }
    }
}

fn compute_section_c_flags(
    hands: &[HandRec],
    player_hands: &[PlayerHandRec],
    hp_positions: &[u32],
) -> u32 {
    let mut flags = 0u32;
    for &pos in hp_positions {
        let rec = &player_hands[pos as usize];
        if rec.rake_units != 0 {
            flags |= SEATS_FLAG_HAS_RAKE;
        }
        if rec.splash_units != 0 {
            flags |= SEATS_FLAG_HAS_SPLASH;
        }
        if rec.bounty_units != 0 {
            flags |= SEATS_FLAG_HAS_BOUNTY;
        }
        if hands
            .get(rec.hand_local_idx as usize)
            .is_some_and(|h| h.upload_id != rec.upload_id)
        {
            flags |= SEATS_FLAG_HAS_UPLOAD_IDS;
        }
        if flags == SEATS_FLAG_KNOWN_MASK {
            break;
        }
    }
    flags
}

fn write_hand_seats_hot_payload(
    writer: &mut BufWriter<File>,
    player_hands: &[PlayerHandRec],
    hp_offsets: &[u64],
    hp_positions: &[u32],
    flags: u32,
) -> Result<()> {
    const ZERO_PAD4: [u8; 4] = [0u8; 4];

    // 1. hp_offsets: [u32; n_hands + 1] + optional 4B pad
    for &o in hp_offsets {
        writer.write_all(&(o as u32).to_le_bytes())?;
    }
    if hp_offsets.len() % 2 == 1 {
        writer.write_all(&ZERO_PAD4)?;
    }

    // 2. Section A: player_ids ([u64]), preflop_flags ([u64]), packed ([SeatPacked]) + optional 4B pad
    for &pos in hp_positions {
        writer.write_all(&player_hands[pos as usize].player_id.to_le_bytes())?;
    }
    for &pos in hp_positions {
        writer.write_all(&player_hands[pos as usize].preflop_flags.to_le_bytes())?;
    }
    for &pos in hp_positions {
        let pk = SeatPacked::from_player_hand(&player_hands[pos as usize]);
        writer.write_all(&pk.0.to_le_bytes())?;
    }
    if hp_positions.len() % 2 == 1 {
        writer.write_all(&ZERO_PAD4)?;
    }

    // 3. Section B: fin ([SeatFinRec; n_seats])
    for &pos in hp_positions {
        let fin = SeatFinRec::from_player_hand(&player_hands[pos as usize]);
        writer.write_all(bytemuck::bytes_of(&fin))?;
    }

    // 4. Section C: optional columns
    if (flags & SEATS_FLAG_HAS_RAKE) != 0 {
        for &pos in hp_positions {
            writer.write_all(&player_hands[pos as usize].rake_units.to_le_bytes())?;
        }
    }
    if (flags & SEATS_FLAG_HAS_SPLASH) != 0 {
        for &pos in hp_positions {
            writer.write_all(&player_hands[pos as usize].splash_units.to_le_bytes())?;
        }
    }
    if (flags & SEATS_FLAG_HAS_BOUNTY) != 0 {
        for &pos in hp_positions {
            writer.write_all(&player_hands[pos as usize].bounty_units.to_le_bytes())?;
        }
    }
    if (flags & SEATS_FLAG_HAS_UPLOAD_IDS) != 0 {
        for &pos in hp_positions {
            writer.write_all(&player_hands[pos as usize].upload_id.to_le_bytes())?;
        }
        if hp_positions.len() % 2 == 1 {
            writer.write_all(&ZERO_PAD4)?;
        }
    }
    Ok(())
}

/// Write `hand_seats_hot.bin` directly during `SegmentWriter::finish` while `player_hands`,
/// `hp_offsets`, and `hp_positions` are already resident in RAM (streaming ~1 MiB BufWriter).
pub(crate) fn write_hand_seats_hot_during_finish(
    seg_dir: &Path,
    seg_header: &SegmentHeader,
    hands: &[HandRec],
    player_hands: &[PlayerHandRec],
    hp_offsets: &[u64],
    hp_positions: &[u32],
) -> Result<()> {
    if player_hands.len() > u32::MAX as usize
        || hp_offsets.len() != hands.len() + 1
        || hp_positions.len() != player_hands.len()
    {
        return Ok(());
    }
    let flags = compute_section_c_flags(hands, player_hands, hp_positions);
    let hdr = SidecarHeader::from_segment_header(
        seg_header,
        HAND_SEATS_HOT_MAGIC,
        HAND_SEATS_HOT_VERSION,
        flags,
    );
    let file = File::create(seg_dir.join(HAND_SEATS_HOT_FILENAME))?;
    let mut writer = BufWriter::with_capacity(1 << 20, file);
    writer.write_all(bytemuck::bytes_of(&hdr))?;
    write_hand_seats_hot_payload(&mut writer, player_hands, hp_offsets, hp_positions, flags)?;
    let inner = writer.into_inner().map_err(|e| e.into_error())?;
    inner.sync_all()?;
    Ok(())
}

/// Lazily build and atomically install `hand_seats_hot.bin` for an existing V1, V2, or V3 segment.
/// Returns `Ok(true)` if written (or already installed concurrently), `Ok(false)` on read-only FS
/// or if the segment exceeds `u32::MAX` seats.
pub(crate) fn build_hand_seats_hot_for_segment(
    seg: &SegmentReader,
    cancel: Option<&AtomicBool>,
) -> Result<bool> {
    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return Err(StorageError::Cancelled);
    }
    let header = seg.header();
    let n_hands = header.n_hands as usize;
    let n_ph = header.n_player_hands as usize;
    if n_ph > u32::MAX as usize {
        return Ok(false);
    }

    let mut owned_ph: Vec<PlayerHandRec> = Vec::new();
    let player_hands: &[PlayerHandRec] = if !seg.is_v2() {
        seg.player_hands()
    } else {
        let len = seg.read_all_player_hands_serial_into_cancellable(cancel, &mut owned_ph)?;
        &owned_ph[..len]
    };

    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return Err(StorageError::Cancelled);
    }

    if player_hands.len() != n_ph {
        return Ok(false);
    }

    let hands = seg.hands();
    if hands.len() != n_hands {
        return Ok(false);
    }

    // Reuse `hand_players.idx` when present and valid; otherwise build identical seat_idx-sorted
    // hand-ordered offsets & positions (covers legacy V1 or segments without `hand_players.idx`).
    let mut owned_offsets: Vec<u64> = Vec::new();
    let mut owned_positions: Vec<u32> = Vec::new();
    let (hp_offsets, hp_positions): (&[u64], &[u32]) =
        if let Some((offsets, positions)) = seg.hand_players_index() {
            let offsets_valid = offsets.len() == n_hands + 1
                && positions.len() == n_ph
                && offsets.first().copied() == Some(0)
                && offsets.last().copied() == Some(n_ph as u64)
                && offsets.windows(2).all(|w| w[0] <= w[1])
                && positions.iter().all(|&p| (p as usize) < n_ph);
            if offsets_valid {
                (offsets, positions)
            } else {
                build_hp_order(n_hands, player_hands, &mut owned_offsets, &mut owned_positions);
                (&owned_offsets, &owned_positions)
            }
        } else {
            build_hp_order(n_hands, player_hands, &mut owned_offsets, &mut owned_positions);
            (&owned_offsets, &owned_positions)
        };

    if hp_positions.len() != n_ph {
        return Ok(false);
    }

    let flags = compute_section_c_flags(hands, player_hands, hp_positions);
    seg.write_sidecar_atomic_with_flags(
        HAND_SEATS_HOT_FILENAME,
        HAND_SEATS_HOT_MAGIC,
        HAND_SEATS_HOT_VERSION,
        flags,
        |writer| write_hand_seats_hot_payload(writer, player_hands, hp_offsets, hp_positions, flags),
    )
}

fn build_hp_order(
    n_hands: usize,
    player_hands: &[PlayerHandRec],
    hp_offsets: &mut Vec<u64>,
    hp_positions: &mut Vec<u32>,
) {
    let mut counts = vec![0u32; n_hands];
    for rec in player_hands {
        let idx = rec.hand_local_idx as usize;
        if idx < n_hands {
            counts[idx] += 1;
        }
    }
    hp_offsets.clear();
    hp_offsets.reserve(n_hands + 1);
    let mut acc = 0u64;
    for &c in &counts {
        hp_offsets.push(acc);
        acc += c as u64;
    }
    hp_offsets.push(acc);

    let mut cursors: Vec<usize> = hp_offsets[..n_hands].iter().map(|&o| o as usize).collect();
    hp_positions.resize(acc as usize, 0);
    for (pos, rec) in player_hands.iter().enumerate() {
        let idx = rec.hand_local_idx as usize;
        if idx < n_hands {
            let slot = cursors[idx];
            hp_positions[slot] = pos as u32;
            cursors[idx] += 1;
        }
    }
    for h_idx in 0..n_hands {
        let start = hp_offsets[h_idx] as usize;
        let end = hp_offsets[h_idx + 1] as usize;
        if end - start > 1 {
            hp_positions[start..end]
                .sort_unstable_by_key(|&p| player_hands[p as usize].seat_idx);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::segment::{
        compress_block, EventBlockEntry, EventSuperchunkCursor, EventSuperchunkScratch,
        PlayerBlockEntry, SegmentReader, SegmentWriter, BLOCK_LRU_MAX_BYTES, BLOCK_LRU_SLOTS,
        EVENT_BLOCK_HANDS_V2, PLAYER_BLOCK_RECS, SEGMENT_VERSION_V1, SEGMENT_VERSION_V2,
        ZSTD_COLUMN_LEVEL,
    };
    use crate::Database;
    use bytemuck::Zeroable;
    use pd_model::{
        canonicalize_and_verify, pf_flags, seat_hot_flags, ActionKind, BoardSet, CanonicalHand,
        Card, Currency, EventV2Rec, GameFormat, GameType, HandRec, HoleCards, PlayerCsrEntry,
        PlayerHandRec, RawEvent, RawParsedHand, RawSeat, Room, SegmentHeader, Street,
        SEGMENT_MAGIC,
    };
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;

    static FAST_IDX_TEST_SEQ: AtomicU64 = AtomicU64::new(1);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> std::io::Result<Self> {
            let n = FAST_IDX_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir()
                .join(format!("pddb_fast_idx_test_{}_{}", std::process::id(), n));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir)?;
            Ok(Self(dir))
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn sample_canonical_hand(
        id: &str,
        ts: i64,
        p1: &str,
        p2: &str,
        p3: &str,
        fmt: GameFormat,
        rake: i64,
    ) -> CanonicalHand {
        let raw = RawParsedHand {
            room: Room::PokerStars,
            room_hand_id: id.into(),
            tournament_id: if fmt == GameFormat::Cash {
                None
            } else {
                Some("999001".into())
            },
            table_name: "Table1".into(),
            game_type: GameType::Nlh,
            format: fmt,
            currency: Currency::Usd,
            table_max: 6,
            button_seat: 1,
            timestamp_utc: ts,
            sb_units: 5_000,
            bb_units: 10_000,
            ante_units: 0,
            straddle_units: 0,
            buyin_cents: if fmt == GameFormat::Cash { 0 } else { 1100 },
            bounty_pool_cents: if fmt == GameFormat::Pko { 500 } else { 0 },
            tournament_level: 1,
            rake_units: rake,
            splash_fee_units: 0,
            splash_dropped_units: 0,
            jackpot_units: 0,
            cashout_fee_units: 0,
            total_pot_reported: Some(100_000),
            is_rit: false,
            is_two_boards: false,
            is_bomb_pot: false,
            buyin_currency: Currency::Usd,
            buyin_known: fmt != GameFormat::Cash,
            fixed_short_bb: false,
            seats: vec![
                RawSeat {
                    seat_no: 1,
                    player_name: p1.into(),
                    starting_stack: 1_000_000,
                    bounty: 0,
                    hole_cards: HoleCards::parse_tokens("Ah Kh"),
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
                RawSeat {
                    seat_no: 3,
                    player_name: p3.into(),
                    starting_stack: 800_000,
                    bounty: 0,
                    hole_cards: HoleCards::EMPTY,
                    is_hero: false,
                    is_sitting_out: false,
                    showed_hand: false,
                    mucked_hand: false,
                },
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
                RawEvent::simple(3, Street::Flop, ActionKind::Collect, 105_000 - rake),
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
            raw_text: format!("PokerStars Hand #{id}"),
        };
        canonicalize_and_verify(raw, 0, 0).expect("sample hand must verify")
    }

    fn build_synthetic_segment(
        dir: &Path,
        seg_id: u32,
        n_hands: usize,
        with_rake: bool,
        with_splash: bool,
        with_bounty: bool,
        with_tournaments: bool,
    ) -> SegmentHeader {
        let mut writer = SegmentWriter::with_options(dir, seg_id, 1, false);
        let mut next_uid = 10_000u64 * (seg_id as u64);
        for h_i in 0..n_hands {
            next_uid += 1;
            // Mix seat counts (2, 3, 5, 6, 9) so odd/even padding and multi-seat ordering are exercised
            let seat_count = match h_i % 5 {
                0 => 2,
                1 => 3,
                2 => 5,
                3 => 6,
                _ => 9,
            };
            let mut hand = HandRec::zeroed();
            hand.hand_uid = next_uid;
            hand.dedup_key = next_uid ^ 0xA5A5_5A5A;
            hand.timestamp_utc = 1_700_000_000 + (h_i as i64) * 10;
            hand.sb_units = 5_000;
            hand.bb_units = 10_000;
            hand.upload_id = 1;
            hand.n_players = seat_count as u8;
            hand.table_max = seat_count as u8;
            hand.room_id = Room::PokerStars as u8;

            let mut evs = Vec::with_capacity(4 + (h_i % 3));
            for e_i in 0..(4 + (h_i % 3)) {
                let mut ev = EventV2Rec::zeroed();
                ev.actor_seat = (e_i % seat_count) as u8;
                ev.street = (e_i % 4) as u8;
                ev.action = ActionKind::Call as u8;
                ev.amount = 10_000 * ((e_i + 1) as i64);
                ev.pot_before = 30_000 + (e_i as i64) * 5_000;
                evs.push(ev);
            }

            let mut players = Vec::with_capacity(seat_count);
            // Deliberately push in reverse seat order so SegmentWriter must sort hp_positions by seat_idx!
            for s in (0..seat_count).rev() {
                let mut rec = PlayerHandRec::zeroed();
                rec.player_id = 100 + ((h_i * 7 + s * 13) % 50) as u64;
                rec.starting_stack = 500_000 + (s as i64) * 100_000;
                rec.net_units = if s == 0 { 40_000 } else { -10_000 * (s as i64) };
                rec.ev_net_units = rec.net_units + 500;
                rec.rake_units = if with_rake && s == 0 { 2_500 } else { 0 };
                rec.splash_units = if with_splash && s == 1 { -1_000 } else { 0 };
                rec.bounty_units = if with_bounty && s == 0 { 12_500 } else { 0 };
                rec.seat_idx = s as u8;
                rec.seat_no = (s + 1) as u8;
                rec.position = (s as u8) | if s == 2 { 0x80 } else { 0 };
                rec.hole_len = if s == 0 { 2 } else { 0 };
                rec.preflop_flags = match s % 4 {
                    0 => pf_flags::VPIP | pf_flags::PFR | pf_flags::SAW_FLOP | pf_flags::WENT_TO_SD | pf_flags::WON_AT_SD | pf_flags::WON_ANY_POT | pf_flags::WWSF_WON | pf_flags::HAS_HOLE_CARDS,
                    1 => pf_flags::VPIP | pf_flags::SAW_FLOP | pf_flags::WENT_TO_SD | pf_flags::LOST_AT_SD,
                    2 => pf_flags::SAW_FLOP,
                    _ => pf_flags::BB_WALK,
                };
                players.push(rec);
            }
            let th = if with_tournaments {
                0xCAFE_0000u64 + (h_i as u64 % 5) + 1
            } else {
                0
            };
            writer.push_hand_with_tournament_hash(hand, &evs, &players, "", th);
        }
        writer.finish().unwrap()
    }

    fn write_synthetic_v1_segment(dir: &Path, seg_id: u32, n_hands: usize) -> SegmentHeader {
        fs::create_dir_all(dir).unwrap();
        let mut hands = Vec::with_capacity(n_hands);
        let mut events = Vec::new();
        let mut player_hands = Vec::new();

        for h_i in 0..n_hands {
            let seat_count = 3 + (h_i % 4);
            let mut hand = HandRec::zeroed();
            hand.hand_uid = 50_000 + h_i as u64;
            hand.timestamp_utc = 1_700_100_000 + (h_i as i64) * 5;
            hand.bb_units = 10_000;
            hand.upload_id = 7;
            hand.n_players = seat_count as u8;
            hand.event_offset = events.len() as u64;
            hand.event_count = 3;
            hand.raw_entry_idx = h_i as u32;
            for e_i in 0..3 {
                let mut ev = EventV2Rec::zeroed();
                ev.actor_seat = (e_i % seat_count) as u8;
                ev.street = (e_i % 3) as u8;
                ev.action = ActionKind::Bet as u8;
                ev.amount = 15_000 + (h_i as i64) * 100;
                events.push(ev);
            }
            for s in 0..seat_count {
                let mut rec = PlayerHandRec::zeroed();
                rec.player_id = 500 + ((h_i + s) % 20) as u64;
                rec.hand_uid = hand.hand_uid;
                rec.hand_local_idx = h_i as u32;
                rec.upload_id = hand.upload_id;
                rec.starting_stack = 200_000 + (s as i64) * 10_000;
                rec.net_units = if s == 0 { 20_000 } else { -10_000 };
                rec.ev_net_units = rec.net_units;
                rec.rake_units = if s == 0 { 1_000 } else { 0 };
                rec.seat_idx = s as u8;
                rec.seat_no = (s + 1) as u8;
                rec.position = s as u8;
                rec.hole_len = if s == 0 { 2 } else { 0 };
                rec.preflop_flags = pf_flags::VPIP | pf_flags::SAW_FLOP;
                player_hands.push(rec);
            }
            hands.push(hand);
        }
        player_hands.sort_unstable_by_key(|r| (r.player_id, r.hand_uid, r.seat_idx));

        let mut header = SegmentHeader::zeroed();
        header.magic = SEGMENT_MAGIC;
        header.version = SEGMENT_VERSION_V1;
        header.segment_id = seg_id;
        header.n_hands = hands.len() as u64;
        header.n_events = events.len() as u64;
        header.n_player_hands = player_hands.len() as u64;
        header.upload_id = 7;

        let mut csr = Vec::new();
        let mut i = 0;
        while i < player_hands.len() {
            let pid = player_hands[i].player_id;
            let s = i;
            while i < player_hands.len() && player_hands[i].player_id == pid {
                i += 1;
            }
            header.bloom_insert(pid);
            csr.push(PlayerCsrEntry {
                player_id: pid,
                offset: s as u64,
                count: (i - s) as u32,
                _pad: 0,
            });
        }
        header.n_unique_players = csr.len() as u64;

        fs::write(dir.join("hands.bin"), bytemuck::cast_slice(&hands)).unwrap();
        fs::write(dir.join("events.bin"), bytemuck::cast_slice(&events)).unwrap();
        fs::write(dir.join("player_hands.bin"), bytemuck::cast_slice(&player_hands)).unwrap();
        fs::write(dir.join("player_csr.idx"), bytemuck::cast_slice(&csr)).unwrap();
        fs::write(dir.join("header.bin"), bytemuck::bytes_of(&header)).unwrap();
        header
    }

    fn write_synthetic_v2_segment(dir: &Path, seg_id: u32, n_hands: usize) -> SegmentHeader {
        // Start from a V3 segment, rewrite events.zst with 256-hand V2 blocks, delete hand_seats_hot.bin
        let mut hdr = build_synthetic_segment(dir, seg_id, n_hands, false, false, true, false);
        let seg_v3 = SegmentReader::open(dir).unwrap();
        let hands = seg_v3.hands().to_vec();
        let all_events = seg_v3.events().to_vec();
        let all_ph = seg_v3.read_all_player_hands_ephemeral().unwrap();
        drop(seg_v3);

        let _ = fs::remove_file(dir.join(HAND_SEATS_HOT_FILENAME));

        // Re-pack event blocks at V2 256-hand stride
        let mut ev_idx = Vec::new();
        let mut ev_zst_bytes = Vec::new();
        let mut h_start = 0usize;
        while h_start < hands.len() {
            let h_end = (h_start + EVENT_BLOCK_HANDS_V2).min(hands.len());
            let es = hands[h_start].event_offset as usize;
            let last = &hands[h_end - 1];
            let ee = (last.event_offset as usize + last.event_count as usize).min(all_events.len());
            let comp = if ee > es {
                compress_block(bytemuck::cast_slice(&all_events[es..ee]), ZSTD_COLUMN_LEVEL).unwrap()
            } else {
                Vec::new()
            };
            ev_idx.push(EventBlockEntry {
                first_event_offset: es as u64,
                event_count: (ee - es) as u32,
                compressed_len: comp.len() as u32,
                block_offset: ev_zst_bytes.len() as u64,
            });
            ev_zst_bytes.extend_from_slice(&comp);
            h_start = h_end;
        }
        fs::write(dir.join("events.zst"), &ev_zst_bytes).unwrap();
        fs::write(dir.join("event_blocks.idx"), bytemuck::cast_slice(&ev_idx)).unwrap();

        // Keep player_blocks.idx valid and stamp V2 version in header.bin
        let _ = all_ph;
        hdr.version = SEGMENT_VERSION_V2;
        fs::write(dir.join("header.bin"), bytemuck::bytes_of(&hdr)).unwrap();
        let _ = PlayerBlockEntry::zeroed();
        hdr
    }

    fn assert_hand_seats_hot_parity(seg: &SegmentReader, view: HandSeatsHotView<'_>) {
        let hands = seg.hands();
        assert_eq!(view.n_hands(), hands.len());
        assert_eq!(view.n_seats(), seg.header().n_player_hands as usize);

        for (h_idx, hand) in hands.iter().enumerate() {
            let expected = seg.hand_players(h_idx as u32);
            let range = view.hand_seat_range(h_idx);
            assert_eq!(
                range.len(),
                expected.len(),
                "seat count mismatch on hand {h_idx}"
            );
            for (slot, exp) in range.zip(expected.iter()) {
                assert_eq!(view.player_ids()[slot], exp.player_id);
                assert_eq!(view.preflop_flags()[slot], exp.preflop_flags);
                let pk = view.packed()[slot];
                assert_eq!(pk.seat_idx(), exp.seat_idx);
                assert_eq!(pk.position(), exp.position);
                assert_eq!(pk.hole_len(), exp.hole_len);
                assert_eq!(pk.saw_flop(), (exp.preflop_flags & pf_flags::SAW_FLOP) != 0);
                assert_eq!(
                    pk.has_hole(),
                    exp.hole_len > 0 || (exp.preflop_flags & pf_flags::HAS_HOLE_CARDS) != 0
                );
                assert_eq!(
                    pk.went_to_sd(),
                    (exp.preflop_flags & pf_flags::WENT_TO_SD) != 0
                );
                assert_eq!(
                    pk.won_any_pot(),
                    (exp.preflop_flags & pf_flags::WON_ANY_POT) != 0
                );
                assert_eq!(
                    pk.won_at_sd(),
                    (exp.preflop_flags & pf_flags::WON_AT_SD) != 0
                );
                assert_eq!(pk.vpip(), (exp.preflop_flags & pf_flags::VPIP) != 0);
                assert_eq!(pk.pfr(), (exp.preflop_flags & pf_flags::PFR) != 0);
                assert_eq!(
                    pk.wwsf_won(),
                    (exp.preflop_flags & pf_flags::WWSF_WON) != 0
                );
                assert_eq!(
                    pk.flags() & seat_hot_flags::SAW_FLOP != 0,
                    pk.saw_flop()
                );

                let fin = view.fin()[slot];
                assert_eq!(fin.net_units, exp.net_units);
                assert_eq!(fin.ev_net_units, exp.ev_net_units);
                assert_eq!(fin.starting_stack, exp.starting_stack);
                assert_eq!(view.rake_units(slot), exp.rake_units);
                assert_eq!(view.splash_units(slot), exp.splash_units);
                assert_eq!(view.bounty_units(slot), exp.bounty_units);
                assert_eq!(view.upload_id(slot, hand), exp.upload_id);

                let recon = view.reconstruct_player_hand_rec(h_idx as u32, slot, hand);
                assert_eq!(recon.player_id, exp.player_id);
                assert_eq!(recon.hand_uid, exp.hand_uid);
                assert_eq!(recon.hand_local_idx, exp.hand_local_idx);
                assert_eq!(recon.upload_id, exp.upload_id);
                assert_eq!(recon.starting_stack, exp.starting_stack);
                assert_eq!(recon.bounty_units, exp.bounty_units);
                assert_eq!(recon.net_units, exp.net_units);
                assert_eq!(recon.ev_net_units, exp.ev_net_units);
                assert_eq!(recon.rake_units, exp.rake_units);
                assert_eq!(recon.splash_units, exp.splash_units);
                assert_eq!(recon.preflop_flags, exp.preflop_flags);
                assert_eq!(recon.seat_idx, exp.seat_idx);
                assert_eq!(recon.position, exp.position);
                assert_eq!(recon.hole_len, exp.hole_len);
            }
        }
    }

    #[test]
    fn hand_seats_hot_roundtrip_and_lazy_build_byte_identical_across_v1_v2_v3() {
        let tmp = TempDir::new().unwrap();

        // 1. V3 segment with rake + splash + bounty
        let v3_dir = tmp.path().join("seg_000001");
        build_synthetic_segment(&v3_dir, 1, 137, true, true, true, true);
        let finish_bytes = fs::read(v3_dir.join(HAND_SEATS_HOT_FILENAME)).unwrap();
        let seg_v3 = SegmentReader::open(&v3_dir).unwrap();
        let view_v3 = seg_v3.hand_seats_hot().expect("auto-built in finish");
        assert_eq!(
            view_v3.flags(),
            SEATS_FLAG_HAS_RAKE | SEATS_FLAG_HAS_SPLASH | SEATS_FLAG_HAS_BOUNTY
        );
        assert_hand_seats_hot_parity(&seg_v3, view_v3);
        drop(seg_v3);

        // Delete & lazily rebuild -> must be byte-for-byte identical to SegmentWriter::finish output!
        fs::remove_file(v3_dir.join(HAND_SEATS_HOT_FILENAME)).unwrap();
        let seg_v3_lazy = SegmentReader::open(&v3_dir).unwrap();
        assert!(seg_v3_lazy.hand_seats_hot().is_none());
        let rebuilt_view = seg_v3_lazy.ensure_hand_seats_hot().unwrap().unwrap();
        assert_hand_seats_hot_parity(&seg_v3_lazy, rebuilt_view);
        let lazy_bytes = fs::read(v3_dir.join(HAND_SEATS_HOT_FILENAME)).unwrap();
        assert_eq!(finish_bytes, lazy_bytes, "lazy rebuild must be byte-exact");

        // 2. Lean pure-MTT V3 segment (no rake/splash/bounty -> Section C omitted completely!)
        let lean_dir = tmp.path().join("seg_000002");
        build_synthetic_segment(&lean_dir, 2, 100, false, false, false, false);
        let seg_lean = SegmentReader::open(&lean_dir).unwrap();
        let view_lean = seg_lean.hand_seats_hot().unwrap();
        assert_eq!(view_lean.flags(), 0);
        assert!(view_lean.rake_units_col().is_none());
        assert!(view_lean.splash_units_col().is_none());
        assert!(view_lean.bounty_units_col().is_none());
        assert!(view_lean.upload_ids_col().is_none());
        assert_hand_seats_hot_parity(&seg_lean, view_lean);

        // 3. Legacy V2 segment (256-hand event blocks, no initial hand_seats_hot.bin)
        let v2_dir = tmp.path().join("seg_000003");
        write_synthetic_v2_segment(&v2_dir, 3, 300);
        let seg_v2 = SegmentReader::open(&v2_dir).unwrap();
        assert_eq!(seg_v2.version(), SEGMENT_VERSION_V2);
        assert!(seg_v2.hand_seats_hot().is_none());
        let view_v2 = seg_v2.ensure_hand_seats_hot().unwrap().unwrap();
        assert_eq!(view_v2.flags(), SEATS_FLAG_HAS_BOUNTY);
        assert_hand_seats_hot_parity(&seg_v2, view_v2);

        // 4. Legacy V1 segment (uncompressed bins, NO hand_players.idx!)
        let v1_dir = tmp.path().join("seg_000004");
        write_synthetic_v1_segment(&v1_dir, 4, 75);
        let seg_v1 = SegmentReader::open(&v1_dir).unwrap();
        assert_eq!(seg_v1.version(), SEGMENT_VERSION_V1);
        assert!(seg_v1.hand_players_index().is_none());
        assert!(seg_v1.hand_seats_hot().is_none());
        let view_v1 = seg_v1.ensure_hand_seats_hot().unwrap().unwrap();
        assert_eq!(view_v1.flags(), SEATS_FLAG_HAS_RAKE);
        assert_hand_seats_hot_parity(&seg_v1, view_v1);
    }

    #[test]
    fn sidecar_rejects_corrupted_stale_and_truncated_headers_and_heals() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path().join("seg_000001");
        build_synthetic_segment(&dir, 1, 40, true, false, false, false);
        let orig_bytes = fs::read(dir.join(HAND_SEATS_HOT_FILENAME)).unwrap();

        let corrupt_cases: Vec<(&str, Box<dyn Fn(&mut Vec<u8>)>)> = vec![
            ("wrong_magic", Box::new(|b| b[0] ^= 0xFF)),
            ("wrong_version", Box::new(|b| b[8..12].copy_from_slice(&99u32.to_le_bytes()))),
            ("wrong_segment_id", Box::new(|b| b[12..16].copy_from_slice(&777u32.to_le_bytes()))),
            ("wrong_n_hands", Box::new(|b| b[16..24].copy_from_slice(&999u64.to_le_bytes()))),
            ("wrong_n_events", Box::new(|b| b[24..32].copy_from_slice(&999u64.to_le_bytes()))),
            ("wrong_n_player_hands", Box::new(|b| b[32..40].copy_from_slice(&999u64.to_le_bytes()))),
            ("unknown_flag", Box::new(|b| b[40..44].copy_from_slice(&(1u32 << 31).to_le_bytes()))),
            ("truncated_1b", Box::new(|b| { b.pop(); })),
            ("trailing_garbage", Box::new(|b| b.extend_from_slice(&[0u8; 8]))),
            ("tiny_file", Box::new(|b| b.truncate(12))),
        ];

        for (label, mutate) in corrupt_cases {
            let mut bad = orig_bytes.clone();
            mutate(&mut bad);
            fs::write(dir.join(HAND_SEATS_HOT_FILENAME), &bad).unwrap();
            let seg = SegmentReader::open(&dir).unwrap();
            assert!(
                seg.hand_seats_hot().is_none(),
                "case `{label}` must be rejected by hand_seats_hot()"
            );
            // `ensure_hand_seats_hot` must atomically heal the corrupted sidecar!
            let healed = seg
                .ensure_hand_seats_hot()
                .unwrap()
                .expect("heal should succeed");
            assert_hand_seats_hot_parity(&seg, healed);
            assert_eq!(
                fs::read(dir.join(HAND_SEATS_HOT_FILENAME)).unwrap(),
                orig_bytes,
                "healed file after `{label}` must match original"
            );
        }
    }

    #[test]
    fn sidecar_read_only_directory_and_db_fallback() {
        let tmp = TempDir::new().unwrap();
        let db_dir = tmp.path().join("ro_test.pddb");
        {
            let mut db = Database::open_or_create(&db_dir).unwrap();
            let h1 = sample_canonical_hand("101", 1_700_000_001, "A1", "A2", "A3", GameFormat::Cash, 5_000);
            let h2 = sample_canonical_hand("102", 1_700_000_002, "A1", "A4", "A5", GameFormat::Mtt, 0);
            db.ingest_hands("u1", vec![h1, h2], vec![]).unwrap();
            assert_eq!(db.segments().len(), 1);
            assert!(db.segments()[0].has_hand_seats_hot());
        }

        // Remove sidecar to simulate legacy DB
        let seg_dir = db_dir.join("segments/seg_000001");
        fs::remove_file(seg_dir.join(HAND_SEATS_HOT_FILENAME)).unwrap();

        // 1. Read-only Database open: ensure_fast_indexes must NOT write and returns clean Ok
        {
            let ro = Database::open_read_only(&db_dir).unwrap();
            let rep = ro.ensure_fast_indexes().unwrap();
            assert_eq!(rep.segments_total, 1);
            assert_eq!(rep.segments_already_indexed, 0);
            assert_eq!(rep.segments_built, 0);
            assert_eq!(rep.segments_skipped_read_only, 1);
            assert!(!seg_dir.join(HAND_SEATS_HOT_FILENAME).exists());
        }

        // 2. Unix read-only segment directory chmod 0o555: write_sidecar_atomic returns Ok(false)
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let orig_perm = fs::metadata(&seg_dir).unwrap().permissions();
            let mut ro_perm = orig_perm.clone();
            ro_perm.set_mode(0o555);
            fs::set_permissions(&seg_dir, ro_perm).unwrap();

            // Skip chmod assertion only if running as root (uid 0 bypasses POSIX dir mode bits)
            let probe = File::create(seg_dir.join(".root_probe"));
            if probe.is_err() {
                let seg = SegmentReader::open(&seg_dir).unwrap();
                let wrote = seg
                    .write_sidecar_atomic("custom_ro.bin", *b"PDDBTEST", 1, |w| {
                        w.write_all(&[1, 2, 3, 4])?;
                        Ok(())
                    })
                    .unwrap();
                assert!(!wrote, "read-only dir must return Ok(false)");
                assert!(seg.ensure_hand_seats_hot().unwrap().is_none());
            } else {
                drop(probe);
                let _ = fs::remove_file(seg_dir.join(".root_probe"));
            }
            fs::set_permissions(&seg_dir, orig_perm).unwrap();
        }

        // 3. Writable Database open: ensure_fast_indexes builds sidecar, 2nd call is instant no-op
        {
            let db = Database::open_or_create(&db_dir).unwrap();
            let rep1 = db.ensure_fast_indexes().unwrap();
            assert_eq!(rep1.segments_total, 1);
            assert_eq!(rep1.segments_built, 1);
            assert_eq!(rep1.segments_already_indexed, 0);
            assert_eq!(rep1.segments_skipped_read_only, 0);
            assert!(rep1.total_bytes_on_disk > 48);

            let rep2 = db.ensure_fast_indexes().unwrap();
            assert_eq!(rep2.segments_already_indexed, 1);
            assert_eq!(rep2.segments_built, 0);
            assert_eq!(rep2.total_bytes_on_disk, rep1.total_bytes_on_disk);
        }
    }

    #[test]
    fn event_superchunk_cursor_parity_v1_v2_v3_and_cancel() {
        let tmp = TempDir::new().unwrap();
        let v3_dir = tmp.path().join("seg_000001");
        let v2_dir = tmp.path().join("seg_000002");
        let v1_dir = tmp.path().join("seg_000003");
        // > 256 hands -> multiple V3 blocks (64 hands/blk) AND multiple V2 blocks (256 hands/blk)
        build_synthetic_segment(&v3_dir, 1, 320, false, false, false, false);
        write_synthetic_v2_segment(&v2_dir, 2, 320);
        write_synthetic_v1_segment(&v1_dir, 3, 90);

        let segs = [
            SegmentReader::open(&v3_dir).unwrap(),
            SegmentReader::open(&v2_dir).unwrap(),
            SegmentReader::open(&v1_dir).unwrap(),
        ];

        let mut scratch = EventSuperchunkScratch::new();
        for seg in &segs {
            let mut cur = EventSuperchunkCursor::from_scratch_with_max_blocks(seg, scratch, 3);
            assert_eq!(cur.block_count(), seg.event_block_count());

            // 1. Sequential hand_events() parity
            for (h_idx, hand) in seg.hands().iter().enumerate() {
                let got = cur.hand_events(h_idx as u32).unwrap();
                let exp = seg.read_hand_events(hand).unwrap();
                assert_eq!(
                    bytemuck::cast_slice::<_, u8>(got),
                    bytemuck::cast_slice::<_, u8>(&exp),
                    "hand_events mismatch seg={} h={h_idx}",
                    seg.segment_id()
                );
            }

            // 2. for_each_block_cancellable parity
            let mut visited_hands = 0usize;
            cur.for_each_block_cancellable(None, |_b, h_start, h_end, first_off, evs| {
                for h_idx in h_start..h_end {
                    let hand = &seg.hands()[h_idx];
                    let rs = (hand.event_offset - first_off) as usize;
                    let re = rs + hand.event_count as usize;
                    let exp = seg.read_hand_events(hand)?;
                    assert_eq!(
                        bytemuck::cast_slice::<_, u8>(&evs[rs..re]),
                        bytemuck::cast_slice::<_, u8>(&exp)
                    );
                    visited_hands += 1;
                }
                Ok(())
            })
            .unwrap();
            assert_eq!(visited_hands, seg.hands().len());

            // 3. Cancellation check
            let cancel = AtomicBool::new(true);
            let mut cancel_cur = EventSuperchunkCursor::new(seg);
            assert!(matches!(
                cancel_cur.for_each_block_cancellable(Some(&cancel), |_, _, _, _, _| Ok(())),
                Err(StorageError::Cancelled)
            ));

            scratch = cur.into_scratch();
            scratch.trim_if_large();
        }
    }

    #[test]
    fn pr12_primitives_positions_unified_serial_read_tournaments_max_pid_and_tombstones() {
        let tmp = TempDir::new().unwrap();

        // 1. Multi-block V3 segment (> 4,096 player_hands so player_block_count() >= 2)
        let v3_dir = tmp.path().join("seg_000010");
        build_synthetic_segment(&v3_dir, 10, 950, false, false, false, true);
        let seg_v3 = SegmentReader::open(&v3_dir).unwrap();
        assert!(seg_v3.header().n_player_hands as usize > PLAYER_BLOCK_RECS);
        assert_eq!(
            seg_v3.player_block_count(),
            (seg_v3.header().n_player_hands as usize).div_ceil(PLAYER_BLOCK_RECS)
        );

        // tournament_hashes_slice parity
        let th_slice = seg_v3.tournament_hashes_slice().expect("has tournament hashes");
        assert_eq!(th_slice.len(), seg_v3.hands().len());
        for (i, &h) in th_slice.iter().enumerate() {
            assert_eq!(h, seg_v3.tournament_hash(i as u32));
            assert_ne!(h, 0);
        }

        // read_all_player_hands_serial_into_cancellable parity vs parallel reader + cancellation
        let mut par_buf = Vec::new();
        let par_len = seg_v3
            .read_all_player_hands_into_cancellable(None, &mut par_buf)
            .unwrap();
        let mut ser_buf = Vec::new();
        let ser_len = seg_v3
            .read_all_player_hands_serial_into_cancellable(None, &mut ser_buf)
            .unwrap();
        assert_eq!(ser_len, par_len);
        assert_eq!(
            bytemuck::cast_slice::<_, u8>(&ser_buf[..ser_len]),
            bytemuck::cast_slice::<_, u8>(&par_buf[..par_len])
        );
        let cancel = AtomicBool::new(true);
        assert!(matches!(
            seg_v3.read_all_player_hands_serial_into_cancellable(Some(&cancel), &mut ser_buf),
            Err(StorageError::Cancelled)
        ));

        // read_player_positions_ephemeral unified sort+dedup across uncached V3, cached V3, and V1
        let n_ph = seg_v3.header().n_player_hands as u32;
        let query_pos = [n_ph - 1, 5, 4_097, 5, 0, u32::MAX, 4_097, 10];
        let uncached = seg_v3.read_player_positions_ephemeral(&query_pos).unwrap();
        assert_eq!(uncached.len(), 5, "dedup + skip OOB");
        // Populate all_player_hands_slot via player_hands() and verify identical output!
        let _all = seg_v3.player_hands();
        let cached = seg_v3.read_player_positions_ephemeral(&query_pos).unwrap();
        assert_eq!(
            bytemuck::cast_slice::<_, u8>(&uncached),
            bytemuck::cast_slice::<_, u8>(&cached)
        );
        // Strictly ascending input takes zero-copy path and returns identical result
        let sorted_pos = [0, 5, 10, 4_097, n_ph - 1];
        let from_sorted = seg_v3.read_player_positions_ephemeral(&sorted_pos).unwrap();
        assert_eq!(
            bytemuck::cast_slice::<_, u8>(&uncached),
            bytemuck::cast_slice::<_, u8>(&from_sorted)
        );

        // V1 unified sort+dedup + player_block_count
        let v1_dir = tmp.path().join("seg_000011");
        write_synthetic_v1_segment(&v1_dir, 11, 20);
        let seg_v1 = SegmentReader::open(&v1_dir).unwrap();
        assert_eq!(seg_v1.player_block_count(), 1);
        assert!(seg_v1.tournament_hashes_slice().is_none());
        let v1_pos = [12, 3, 12, 0, 999_999];
        let v1_got = seg_v1.read_player_positions_ephemeral(&v1_pos).unwrap();
        let v1_sorted = seg_v1.read_player_positions_ephemeral(&[0, 3, 12]).unwrap();
        assert_eq!(
            bytemuck::cast_slice::<_, u8>(&v1_got),
            bytemuck::cast_slice::<_, u8>(&v1_sorted)
        );

        // 2. Database max_player_id + cached tombstoned_uploads_arc + compaction sidecar parity
        let db_dir = tmp.path().join("meta_tomb.pddb");
        let mut db = Database::open_or_create(&db_dir).unwrap();
        assert_eq!(db.max_player_id().unwrap(), 0);
        assert!(!db.has_tombstoned_uploads());
        let snap0 = db.tombstoned_uploads_arc();
        let snap0b = db.tombstoned_uploads_arc();
        assert!(Arc::ptr_eq(&snap0, &snap0b), "O(1) Arc clone without HashSet copy");

        let h1 = sample_canonical_hand("201", 1_700_000_100, "P1", "P2", "P3", GameFormat::Cash, 5_000);
        let r1 = db.ingest_hands("u1", vec![h1], vec![]).unwrap();
        let h2 = sample_canonical_hand("202", 1_700_000_200, "P4", "P5", "P6", GameFormat::Mtt, 0);
        let r2 = db.ingest_hands("u2", vec![h2], vec![]).unwrap();
        let max_pid = db.max_player_id().unwrap();
        assert_eq!(max_pid, 6);

        // Rollback upload 1 -> tombstoned cache updates atomically while snap0 stays unchanged
        assert!(db.rollback_upload(r1.upload_id).unwrap());
        assert!(db.has_tombstoned_uploads());
        assert!(db.is_upload_tombstoned(r1.upload_id));
        assert!(!db.is_upload_tombstoned(r2.upload_id));
        let snap1 = db.tombstoned_uploads_arc();
        assert!(snap0.is_empty());
        assert!(snap1.contains(&r1.upload_id));

        // Compact -> compacted segment auto-builds hand_seats_hot.bin with tombstoned upload purged!
        db.compact_segments().unwrap();
        assert_eq!(db.segments().len(), 1);
        let cseg = &db.segments()[0];
        assert_eq!(cseg.hands().len(), 1);
        let cview = cseg.hand_seats_hot().expect("compacted segment has sidecar");
        assert_hand_seats_hot_parity(cseg, cview);

        // Sanity check LRU constants
        assert_eq!(BLOCK_LRU_SLOTS, 16);
        assert_eq!(BLOCK_LRU_MAX_BYTES, 4 * 1024 * 1024);
    }
}
