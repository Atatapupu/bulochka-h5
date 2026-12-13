use crate::error::{Result, StorageError};
use crate::fast_index::{
    self, HandSeatsHotView, HAND_SEATS_HOT_FILENAME, HAND_SEATS_HOT_MAGIC, HAND_SEATS_HOT_VERSION,
};
use crate::meta::PlayerSummaryDelta;
use bytemuck::{Pod, Zeroable};
use memmap2::Mmap;
use pd_model::{
    ev_flags, pf_flags, ActionKind, EventV2Rec, HandRec, PlayerCsrEntry, PlayerHandRec,
    RawIndexEntry, SegmentHeader, SidecarHeader, Street, SEGMENT_MAGIC,
};
use rayon::prelude::*;
use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::HashMap;
use std::fs::{self, File};
use std::hash::{BuildHasherDefault, Hasher};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::SystemTime;

mod cursor;
pub use cursor::{
    EventCursor, EventSuperchunkCursor, EventSuperchunkScratch, PlayerEventCache,
    DEFAULT_EVENT_SUPERCHUNK_BLOCKS,
};

#[derive(Copy, Clone, Default)]
pub(crate) struct HandSummaryMasks {
    pub(crate) acted_mask: u16,
    pub(crate) vpip_mask: u16,
    pub(crate) pfr_mask: u16,
    pub(crate) pf_allin_mask: u16,
    pub(crate) pf_folded_mask: u16,
    pub(crate) has_postflop_decision: bool,
}

#[inline]
pub(crate) fn scan_hand_summary_masks(events: &[EventV2Rec]) -> HandSummaryMasks {
    let mut acted_mask: u16 = 0;
    let mut vpip_mask: u16 = 0;
    let mut pfr_mask: u16 = 0;
    let mut pf_allin_mask: u16 = 0;
    let mut pf_folded_mask: u16 = 0;
    let mut has_postflop_decision = false;
    for ev in events {
        if ev.street == Street::Preflop as u8 {
            let seat = ev.actor_seat as usize;
            if seat >= 16 {
                continue;
            }
            let act = ActionKind::from_u8(ev.action);
            let bit = 1u16 << seat;
            if (ev.flags & ev_flags::STRICT_ALLIN) != 0 || act == ActionKind::AllIn {
                pf_allin_mask |= bit;
            }
            if act.is_decision() {
                acted_mask |= bit;
                match act {
                    ActionKind::Fold => pf_folded_mask |= bit,
                    ActionKind::Call => vpip_mask |= bit,
                    ActionKind::Bet | ActionKind::Raise | ActionKind::AllIn => {
                        vpip_mask |= bit;
                        pfr_mask |= bit;
                    }
                    _ => {}
                }
            }
        } else if ev.street <= Street::River as u8 {
            if ActionKind::from_u8(ev.action).is_decision() {
                has_postflop_decision = true;
                break;
            }
        } else {
            break;
        }
    }
    HandSummaryMasks {
        acted_mask,
        vpip_mask,
        pfr_mask,
        pf_allin_mask,
        pf_folded_mask,
        has_postflop_decision,
    }
}

#[inline]
pub(crate) fn is_seat_allin_preflop_summary(
    hand: &HandRec,
    pf: u64,
    seat_bit: u16,
    masks: &HandSummaryMasks,
) -> bool {
    if (pf & pf_flags::SAW_FLOP) == 0 {
        return false;
    }
    let hero_strict_allin_pf = (masks.pf_allin_mask & seat_bit) != 0;
    let nonfolded_pf = hand
        .n_players
        .saturating_sub(masks.pf_folded_mask.count_ones() as u8);
    let pf_allin_nonfolded = (masks.pf_allin_mask & !masks.pf_folded_mask).count_ones() as u8;
    let active_at_flop = nonfolded_pf.saturating_sub(pf_allin_nonfolded);
    (pf_allin_nonfolded > 0
        || hero_strict_allin_pf
        || (!masks.has_postflop_decision && hand.board_lens[0] >= 5))
        && (hero_strict_allin_pf || active_at_flop <= 1)
}

#[derive(Default)]
struct SegFxU64Hasher(u64);

impl Hasher for SegFxU64Hasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = (self.0.rotate_left(5) ^ (b as u64)).wrapping_mul(0x517cc1b727220a95);
        }
    }
    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.0 = (self.0.rotate_left(5) ^ i).wrapping_mul(0x517cc1b727220a95);
    }
}

type FastSummaryMap = HashMap<u64, PlayerSummaryDelta, BuildHasherDefault<SegFxU64Hasher>>;

/// Legacy v1 segment version (uncompressed `events.bin` & `player_hands.bin`).
pub const SEGMENT_VERSION_V1: u32 = 1;

/// Compressed v2 segment version (zstd-compressed 256-hand event blocks & 4,096-record player_hands blocks,
/// plus optional raw text storage).
pub const SEGMENT_VERSION_V2: u32 = 2;

/// Current v3 segment version (zstd-compressed 64-hand event blocks & 4,096-record player_hands blocks,
/// 4x finer event random-access blocks for faster drilldown and replay).
pub const SEGMENT_VERSION_V3: u32 = 3;

/// Default segment format version written by [`SegmentWriter`].
pub const SEGMENT_VERSION: u32 = SEGMENT_VERSION_V3;

/// Event block hand count in legacy v1/v2 segments.
pub const EVENT_BLOCK_HANDS_V2: usize = 256;

/// Event block hand count in current v3 segments.
pub const EVENT_BLOCK_HANDS_V3: usize = 64;

/// Default number of hands grouped into each zstd-compressed `events.zst` block for new segments.
pub const EVENT_BLOCK_HANDS: usize = EVENT_BLOCK_HANDS_V3;

#[inline]
pub(crate) fn event_block_hands_for_version(version: u32) -> usize {
    if version >= SEGMENT_VERSION_V3 {
        EVENT_BLOCK_HANDS_V3
    } else {
        EVENT_BLOCK_HANDS_V2
    }
}

/// Number of `PlayerHandRec` records grouped into each v2 zstd-compressed `player_hands.zst` block.
pub const PLAYER_BLOCK_RECS: usize = 4_096;

/// Maximum byte window read in a single `events.zst` super-chunk I/O call (caps per-thread buffer growth).
pub const EVENT_SUPERCHUNK_MAX_BYTES: usize = 32 * 1024 * 1024;

const PLAYER_SUPERCHUNK_BLOCKS: usize = 64;
const PLAYER_SUPERCHUNK_MAX_BYTES: usize = 32 * 1024 * 1024;
const SUPERCHUNK_MAX_GAP_BYTES: u64 = 1024 * 1024;

/// Number of raw hand texts grouped into each zstd compression block.
pub const RAW_BLOCK_HANDS: usize = 1_024;

/// Zstd compression level for fast columnar event/player blocks (~2 GB/s decompression).
pub const ZSTD_COLUMN_LEVEL: i32 = 1;

/// Zstd compression level for raw hand text blocks (high ratio + fast decompression).
pub const ZSTD_COMPRESSION_LEVEL: i32 = 3;

/// Number of decompressed blocks cached in each v2/v3 segment's LRU block cache.
/// 16 slots holds an entire 6-to-9-max table's player blocks hot without thrashing on consecutive
/// `hand_players()` lookups, bounded by [`BLOCK_LRU_MAX_BYTES`] per LRU and
/// [`BLOCK_LRU_GLOBAL_MAX_BYTES`] process-wide so 500M-hand DBs stay strictly RSS-capped.
pub const BLOCK_LRU_SLOTS: usize = 16;

/// Hard byte ceiling per segment LRU (`event_lru` / `player_lru`) so RSS stays tightly bounded.
pub const BLOCK_LRU_MAX_BYTES: usize = 4 * 1024 * 1024;

/// Process-wide hard byte ceiling across all segment block LRUs combined (prevents multi-thousand-segment
/// DBs from accumulating unbounded LRU memory across segments).
pub const BLOCK_LRU_GLOBAL_MAX_BYTES: usize = 128 * 1024 * 1024;

static BLOCK_LRU_GLOBAL_BYTES: AtomicUsize = AtomicUsize::new(0);

const HAND_PLAYERS_MAGIC: [u8; 8] = *b"PDDBHPI1";
const RAW_BLOCK_CACHE_SLOTS: usize = 4;

/// Index entry in `event_blocks.idx` describing one 256-hand zstd block inside `events.zst`.
#[repr(C)]
#[derive(Copy, Clone, Debug, Pod, Zeroable, Eq, PartialEq)]
pub struct EventBlockEntry {
    pub first_event_offset: u64,
    pub event_count: u32,
    pub compressed_len: u32,
    pub block_offset: u64,
}

const _: () = assert!(std::mem::size_of::<EventBlockEntry>() == 24);

/// Index entry in `player_blocks.idx` describing one 4,096-record zstd block inside `player_hands.zst`.
#[repr(C)]
#[derive(Copy, Clone, Debug, Pod, Zeroable, Eq, PartialEq)]
pub struct PlayerBlockEntry {
    pub first_rec_idx: u64,
    pub rec_count: u32,
    pub compressed_len: u32,
    pub block_offset: u64,
}

const _: () = assert!(std::mem::size_of::<PlayerBlockEntry>() == 24);

/// Bounded 4–8 thread pool for parallel zstd block compression (balances with 12-thread import).
fn compression_pool() -> &'static rayon::ThreadPool {
    static POOL: OnceLock<rayon::ThreadPool> = OnceLock::new();
    POOL.get_or_init(|| {
        let threads = std::thread::available_parallelism()
            .map(|n| (n.get() / 4).clamp(4, 8))
            .unwrap_or(4);
        rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .stack_size(4 * 1024 * 1024)
            .thread_name(|i| format!("pddb-zstd-{i}"))
            .build()
            .expect("failed to build pd-storage compression thread pool")
    })
}

thread_local! {
    static ZSTD_DECOMPRESSOR: RefCell<Option<zstd::bulk::Decompressor<'static>>> = const { RefCell::new(None) };
    static ZSTD_COMPRESSOR: RefCell<Option<(i32, zstd::bulk::Compressor<'static>)>> = const { RefCell::new(None) };
    static COMPRESSED_BUF: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
    static PLAYER_BLK_BUF: RefCell<Vec<PlayerHandRec>> = const { RefCell::new(Vec::new()) };
    static EVENT_BLK_BUF: RefCell<Vec<EventV2Rec>> = const { RefCell::new(Vec::new()) };
}

fn with_player_blk_buf<R, F: FnOnce(&mut Vec<PlayerHandRec>) -> R>(f: F) -> R {
    PLAYER_BLK_BUF.with(|cell| match cell.try_borrow_mut() {
        Ok(mut guard) => {
            let res = f(&mut guard);
            if guard.capacity() > PLAYER_BLOCK_RECS * 2 {
                *guard = Vec::new();
            }
            res
        }
        Err(_) => {
            let mut local = Vec::new();
            f(&mut local)
        }
    })
}

pub(crate) fn with_event_blk_buf<R, F: FnOnce(&mut Vec<EventV2Rec>) -> R>(f: F) -> R {
    EVENT_BLK_BUF.with(|cell| match cell.try_borrow_mut() {
        Ok(mut guard) => {
            let res = f(&mut guard);
            if guard.capacity() > 65_536 {
                *guard = Vec::new();
            }
            res
        }
        Err(_) => {
            let mut local = Vec::new();
            f(&mut local)
        }
    })
}

#[cfg(windows)]
fn read_file_exact_at(
    file: &File,
    mut offset: u64,
    mut dst: &mut [u8],
    dir: &Path,
    file_name: &str,
) -> Result<()> {
    use std::os::windows::fs::FileExt;
    while !dst.is_empty() {
        let n = file.seek_read(dst, offset)?;
        if n == 0 {
            return Err(StorageError::Corrupt {
                path: dir.join(file_name),
                detail: format!(
                    "unexpected EOF at offset {offset} ({} bytes remaining)",
                    dst.len()
                ),
            });
        }
        offset += n as u64;
        dst = &mut dst[n..];
    }
    Ok(())
}

#[cfg(unix)]
fn read_file_exact_at(
    file: &File,
    mut offset: u64,
    mut dst: &mut [u8],
    dir: &Path,
    file_name: &str,
) -> Result<()> {
    use std::os::unix::fs::FileExt;
    while !dst.is_empty() {
        let n = file.read_at(dst, offset)?;
        if n == 0 {
            return Err(StorageError::Corrupt {
                path: dir.join(file_name),
                detail: format!(
                    "unexpected EOF at offset {offset} ({} bytes remaining)",
                    dst.len()
                ),
            });
        }
        offset += n as u64;
        dst = &mut dst[n..];
    }
    Ok(())
}

fn with_compressed_block<R, F>(
    file: &File,
    file_len: u64,
    offset: u64,
    comp_len: u32,
    dir: &Path,
    file_name: &str,
    f: F,
) -> Result<R>
where
    F: FnOnce(&[u8]) -> Result<R>,
{
    let n = comp_len as usize;
    let end = offset.checked_add(n as u64).ok_or_else(|| StorageError::Corrupt {
        path: dir.join(file_name),
        detail: format!("block offset overflow: {offset} + {n}"),
    })?;
    if end > file_len {
        return Err(StorageError::Corrupt {
            path: dir.join(file_name),
            detail: format!("block slice {offset}..{end} exceeds file len {file_len}"),
        });
    }
    if n == 0 {
        return f(&[]);
    }
    COMPRESSED_BUF.with(|cell| {
        let mut buf = cell.borrow_mut();
        if buf.len() < n {
            buf.resize(n, 0);
        }
        read_file_exact_at(file, offset, &mut buf[..n], dir, file_name)?;
        let res = f(&buf[..n]);
        if buf.capacity() > 8 * 1024 * 1024 {
            *buf = Vec::new();
        }
        res
    })
}

pub(crate) fn compress_block(data: &[u8], level: i32) -> Result<Vec<u8>> {
    if data.is_empty() {
        return Ok(Vec::new());
    }
    ZSTD_COMPRESSOR.with(|cell| {
        let mut guard = cell.borrow_mut();
        let needs_new = match guard.as_ref() {
            Some((cached_level, _)) => *cached_level != level,
            None => true,
        };
        if needs_new {
            let fresh = zstd::bulk::Compressor::new(level).map_err(StorageError::Io)?;
            *guard = Some((level, fresh));
        }
        let (_, comp) = guard.as_mut().unwrap();
        comp.compress(data).map_err(StorageError::Io)
    })
}

pub(crate) fn decompress_block(compressed: &[u8], uncompressed_len: usize) -> Result<Vec<u8>> {
    if uncompressed_len == 0 {
        return Ok(Vec::new());
    }
    ZSTD_DECOMPRESSOR.with(|cell| {
        let mut guard = cell.borrow_mut();
        let dc = match guard.as_mut() {
            Some(dc) => dc,
            None => {
                let fresh = zstd::bulk::Decompressor::new().map_err(StorageError::Io)?;
                guard.insert(fresh)
            }
        };
        dc.decompress(compressed, uncompressed_len)
            .map_err(StorageError::Io)
    })
}

fn decompress_pod_into_slice<T: Pod>(
    compressed: &[u8],
    dst: &mut [T],
    dir: &Path,
    file_name: &str,
) -> Result<()> {
    if dst.is_empty() {
        return Ok(());
    }
    let expected_bytes = dst.len().saturating_mul(std::mem::size_of::<T>());
    let written = ZSTD_DECOMPRESSOR.with(|cell| {
        let mut guard = cell.borrow_mut();
        let dc = match guard.as_mut() {
            Some(dc) => dc,
            None => {
                let fresh = zstd::bulk::Decompressor::new().map_err(StorageError::Io)?;
                guard.insert(fresh)
            }
        };
        dc.decompress_to_buffer(compressed, bytemuck::cast_slice_mut(dst))
            .map_err(StorageError::Io)
    })?;
    if written != expected_bytes {
        return Err(StorageError::Corrupt {
            path: dir.join(file_name),
            detail: format!(
                "decompressed block size mismatch: expected {expected_bytes} bytes, got {written}"
            ),
        });
    }
    Ok(())
}

fn decompress_pod_block_into<T: Pod>(
    compressed: &[u8],
    expected_count: usize,
    dir: &Path,
    file_name: &str,
    buf: &mut Vec<T>,
) -> Result<usize> {
    if expected_count == 0 {
        return Ok(0);
    }
    if buf.len() < expected_count {
        buf.resize(expected_count, T::zeroed());
    }
    decompress_pod_into_slice(compressed, &mut buf[..expected_count], dir, file_name)?;
    Ok(expected_count)
}

fn decompress_block_from_file(
    file: &File,
    file_len: u64,
    offset: u64,
    comp_len: u32,
    uncompressed_len: usize,
    dir: &Path,
    file_name: &str,
) -> Result<Vec<u8>> {
    if uncompressed_len == 0 {
        return Ok(Vec::new());
    }
    with_compressed_block(file, file_len, offset, comp_len, dir, file_name, |comp| {
        decompress_block(comp, uncompressed_len)
    })
}

fn decompress_pod_from_file_into_slice<T: Pod>(
    file: &File,
    file_len: u64,
    offset: u64,
    comp_len: u32,
    dst: &mut [T],
    dir: &Path,
    file_name: &str,
) -> Result<()> {
    if dst.is_empty() {
        return Ok(());
    }
    with_compressed_block(file, file_len, offset, comp_len, dir, file_name, |comp| {
        decompress_pod_into_slice(comp, dst, dir, file_name)
    })
}

fn decompress_pod_from_file_into<T: Pod>(
    file: &File,
    file_len: u64,
    offset: u64,
    comp_len: u32,
    expected_count: usize,
    dir: &Path,
    file_name: &str,
    buf: &mut Vec<T>,
) -> Result<usize> {
    if expected_count == 0 {
        return Ok(0);
    }
    with_compressed_block(file, file_len, offset, comp_len, dir, file_name, |comp| {
        decompress_pod_block_into(comp, expected_count, dir, file_name, buf)
    })
}

/// Format segment directory name `seg_XXXXXX`.
pub fn segment_dir_name(segment_id: u32) -> String {
    format!("seg_{segment_id:06}")
}

/// Uncompressed draft block accumulating up to `RAW_BLOCK_HANDS` raw hand texts.
struct RawBlockDraft {
    bytes: Vec<u8>,
    /// `(in_block_offset, raw_len)` for each hand in this block.
    entries: Vec<(u32, u32)>,
}

impl RawBlockDraft {
    fn new() -> Self {
        Self {
            bytes: Vec::with_capacity(RAW_BLOCK_HANDS * 1024),
            entries: Vec::with_capacity(RAW_BLOCK_HANDS),
        }
    }

    fn push(&mut self, raw_text: &str) {
        let off = self.bytes.len() as u32;
        let len = raw_text.len() as u32;
        self.bytes.extend_from_slice(raw_text.as_bytes());
        self.entries.push((off, len));
    }
}

/// Builder for writing an immutable `.pddb` v2 compressed segment directory (`segments/seg_XXXXXX/`).
pub struct SegmentWriter {
    /// Keep the next segment reserved while a compaction writer is outside its batch.
    pub(super) writer_lock: Option<Arc<File>>,
    segment_dir: PathBuf,
    segment_id: u32,
    upload_id: u32,
    store_raw_text: bool,
    hands: Vec<HandRec>,
    events: Vec<EventV2Rec>,
    player_hands: Vec<PlayerHandRec>,
    /// Start index into `player_hands` for each pushed hand (length `hands.len() + 1` once finalized).
    hand_player_offsets: Vec<u32>,
    raw_blocks: Vec<RawBlockDraft>,
    tournament_hashes: Vec<u64>,
    has_any_tournament_hash: bool,
    room_hand_ids: Vec<u64>,
    has_any_room_hand_id: bool,
}

impl SegmentWriter {
    /// Create a new v2 writer targeting `segment_dir` with `store_raw_text = true`.
    /// Pass `upload_id = 0` for compacted segments containing hands from multiple uploads.
    pub fn new(segment_dir: impl Into<PathBuf>, segment_id: u32, upload_id: u32) -> Self {
        Self::with_options(segment_dir, segment_id, upload_id, true)
    }

    /// Create a new v2 writer targeting `segment_dir` with explicit `store_raw_text` option.
    /// When `store_raw_text` is `false`, no raw text buffers or `raw_blocks.zst`/`raw_index.bin`
    /// files are written, saving ~200 B/hand on disk.
    pub fn with_options(
        segment_dir: impl Into<PathBuf>,
        segment_id: u32,
        upload_id: u32,
        store_raw_text: bool,
    ) -> Self {
        Self::with_capacity(segment_dir, segment_id, upload_id, store_raw_text, 0, 0, 0)
    }

    /// Create a pre-sized v2 writer to avoid ~18 large chunk-time reallocations during streaming ingest.
    pub fn with_capacity(
        segment_dir: impl Into<PathBuf>,
        segment_id: u32,
        upload_id: u32,
        store_raw_text: bool,
        est_hands: usize,
        est_events: usize,
        est_players: usize,
    ) -> Self {
        let mut hand_player_offsets = Vec::with_capacity(est_hands + 1);
        hand_player_offsets.push(0);
        let raw_cap = if store_raw_text {
            est_hands.div_ceil(RAW_BLOCK_HANDS)
        } else {
            0
        };
        Self {
            writer_lock: None,
            segment_dir: segment_dir.into(),
            segment_id,
            upload_id,
            store_raw_text,
            hands: Vec::with_capacity(est_hands),
            events: Vec::with_capacity(est_events),
            player_hands: Vec::with_capacity(est_players),
            hand_player_offsets,
            raw_blocks: Vec::with_capacity(raw_cap),
            tournament_hashes: Vec::with_capacity(est_hands),
            has_any_tournament_hash: false,
            room_hand_ids: Vec::with_capacity(est_hands),
            has_any_room_hand_id: false,
        }
    }

    pub fn set_store_raw_text(&mut self, store_raw_text: bool) {
        self.store_raw_text = store_raw_text;
    }

    pub fn stores_raw_text(&self) -> bool {
        self.store_raw_text
    }

    /// Number of hands buffered so far.
    pub fn len(&self) -> usize {
        self.hands.len()
    }

    pub fn is_empty(&self) -> bool {
        self.hands.is_empty()
    }

    /// Append one canonical hand, its events, player records, and verbatim raw text (ignored if `store_raw_text == false`).
    /// Writes `0` as its tournament hash and numeric room hand ID.
    /// Returns the assigned `local_idx` within this segment.
    pub fn push_hand(
        &mut self,
        hand: HandRec,
        events: &[EventV2Rec],
        players: &[PlayerHandRec],
        raw_text: &str,
    ) -> u32 {
        self.push_hand_with_meta(hand, events, players, raw_text, 0, 0)
    }

    /// Append one canonical hand along with its precomputed `tournament_hash` (`0` for cash/absent).
    /// Returns the assigned `local_idx` within this segment.
    pub fn push_hand_with_tournament_hash(
        &mut self,
        hand: HandRec,
        events: &[EventV2Rec],
        players: &[PlayerHandRec],
        raw_text: &str,
        tournament_hash: u64,
    ) -> u32 {
        self.push_hand_with_meta(hand, events, players, raw_text, tournament_hash, 0)
    }

    /// Append one canonical hand along with optional `tournament_hash` and numeric `room_hand_id_u64` (`#Game No`).
    /// Both sidecars persist even when `store_raw_text == false` (`--no-raw`), keeping `HandRec` at 136 bytes.
    pub fn push_hand_with_meta(
        &mut self,
        mut hand: HandRec,
        events: &[EventV2Rec],
        players: &[PlayerHandRec],
        raw_text: &str,
        tournament_hash: u64,
        room_hand_id_u64: u64,
    ) -> u32 {
        let local_idx = self.hands.len() as u32;
        let ev_count = events.len().min(u16::MAX as usize);
        hand.event_offset = self.events.len() as u64;
        hand.event_count = ev_count as u16;
        hand.raw_entry_idx = local_idx;

        self.events.extend_from_slice(&events[..ev_count]);
        self.hands.push(hand);
        self.tournament_hashes.push(tournament_hash);
        if tournament_hash != 0 {
            self.has_any_tournament_hash = true;
        }
        self.room_hand_ids.push(room_hand_id_u64);
        if room_hand_id_u64 != 0 {
            self.has_any_room_hand_id = true;
        }

        for p in players {
            let mut rec = *p;
            rec.hand_local_idx = local_idx;
            rec.hand_uid = hand.hand_uid;
            rec.upload_id = hand.upload_id;
            self.player_hands.push(rec);
        }
        self.hand_player_offsets.push(self.player_hands.len() as u32);

        if self.store_raw_text {
            if self
                .raw_blocks
                .last()
                .is_none_or(|b| b.entries.len() >= RAW_BLOCK_HANDS)
            {
                self.raw_blocks.push(RawBlockDraft::new());
            }
            self.raw_blocks.last_mut().unwrap().push(raw_text);
        }

        local_idx
    }

    /// Parallel lock-free computation of per-player summary deltas across all buffered hands
    /// BEFORE `finish()` sorts `player_hands`. Runs completely OFF `db_arc.write()` using
    /// thread-local fast `u64` hash maps across `compression_pool()`.
    pub fn compute_player_summaries(&self) -> Vec<(u64, PlayerSummaryDelta)> {
        let n_hands = self.hands.len();
        if n_hands == 0 || self.player_hands.is_empty() {
            return Vec::new();
        }
        let accum_range = |start: usize, end: usize| -> FastSummaryMap {
            let mut map: FastSummaryMap =
                HashMap::with_capacity_and_hasher(((end - start) * 2).min(65_536), Default::default());
            for h_idx in start..end {
                let hand = &self.hands[h_idx];
                let ev_start = hand.event_offset as usize;
                let ev_end = (ev_start + hand.event_count as usize).min(self.events.len());
                let events = &self.events[ev_start..ev_end];
                let p_start = self.hand_player_offsets[h_idx] as usize;
                let p_end = self.hand_player_offsets[h_idx + 1] as usize;
                let players = &self.player_hands[p_start..p_end];

                let masks = scan_hand_summary_masks(events);

                let inv_bb = 1.0 / (hand.bb_units.max(1) as f64);
                for rec in players {
                    let seat = rec.seat_idx as usize;
                    let bit = if seat < 16 { 1u16 << seat } else { 0 };
                    let acted = (masks.acted_mask & bit) != 0;
                    let pf = rec.preflop_flags;

                    let d = map.entry(rec.player_id).or_default();
                    d.hands += 1;
                    if acted {
                        d.vpip_opps += 1;
                        if (masks.vpip_mask & bit) != 0 {
                            d.vpip_count += 1;
                        }
                        if (masks.pfr_mask & bit) != 0 {
                            d.pfr_count += 1;
                        }
                    }
                    if (pf & pf_flags::THREE_BET_OPP) != 0 {
                        d.three_bet_opps += 1;
                    }
                    if (pf & pf_flags::THREE_BET) != 0 {
                        d.three_bet_count += 1;
                    }
                    if (pf & pf_flags::SAW_FLOP) != 0
                        && !is_seat_allin_preflop_summary(hand, pf, bit, &masks)
                    {
                        d.saw_flop_count += 1;
                        if (pf & pf_flags::WENT_TO_SD) != 0 {
                            d.wtsd_count += 1;
                            if (pf & pf_flags::WON_AT_SD) != 0 {
                                d.won_sd_count += 1;
                            }
                        }
                        if (pf & pf_flags::WWSF_WON) != 0 {
                            d.wwsf_count += 1;
                        }
                    }
                    d.net_bb_sum += (rec.net_units as f64) * inv_bb;
                    d.ev_bb_sum += (rec.ev_net_units as f64) * inv_bb;
                }
            }
            map
        };

        const PAR_BLOCK: usize = 4_096;
        if n_hands < PAR_BLOCK * 2 {
            return accum_range(0, n_hands).into_iter().collect();
        }
        let n_blocks = n_hands.div_ceil(PAR_BLOCK);
        let locals: Vec<FastSummaryMap> = compression_pool().install(|| {
            (0..n_blocks)
                .into_par_iter()
                .map(|b| {
                    let s = b * PAR_BLOCK;
                    let e = (s + PAR_BLOCK).min(n_hands);
                    accum_range(s, e)
                })
                .collect()
        });
        let mut iter = locals.into_iter();
        let mut merged = iter.next().unwrap_or_default();
        for local in iter {
            for (pid, d) in local {
                merged.entry(pid).or_default().merge(d);
            }
        }
        merged.into_iter().collect()
    }

    /// Finalize, sort projections, build CSR & Bloom filter, compress event/player/raw blocks,
    /// and flush all v2 segment files.
    pub fn finish(mut self) -> Result<SegmentHeader> {
        // Drop a stale dir left by a crash before the manifest save, so old sidecars are not reused.
        match fs::remove_dir_all(&self.segment_dir) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        fs::create_dir_all(&self.segment_dir)?;

        // 1. Sort PlayerHandRec by (player_id, hand_uid, seat_idx) in parallel for large chunks
        if self.player_hands.len() >= 16_384 {
            compression_pool().install(|| {
                self.player_hands
                    .par_sort_unstable_by_key(|r| (r.player_id, r.hand_uid, r.seat_idx));
            });
        } else {
            self.player_hands
                .sort_unstable_by_key(|r| (r.player_id, r.hand_uid, r.seat_idx));
        }

        // 2. Build header metadata + player CSR + 2048-bit Bloom filter
        let mut header = SegmentHeader::zeroed();
        header.magic = SEGMENT_MAGIC;
        header.version = SEGMENT_VERSION_V3;
        header.segment_id = self.segment_id;
        header.n_hands = self.hands.len() as u64;
        header.n_events = self.events.len() as u64;
        header.n_player_hands = self.player_hands.len() as u64;
        header.upload_id = self.upload_id;

        if !self.hands.is_empty() {
            let mut min_ts = i64::MAX;
            let mut max_ts = i64::MIN;
            let mut min_bb = i64::MAX;
            let mut max_bb = i64::MIN;
            let mut room_mask = 0u32;
            let mut game_mask = 0u32;
            let mut format_mask = 0u32;
            for h in &self.hands {
                if h.timestamp_utc < min_ts {
                    min_ts = h.timestamp_utc;
                }
                if h.timestamp_utc > max_ts {
                    max_ts = h.timestamp_utc;
                }
                if h.bb_units < min_bb {
                    min_bb = h.bb_units;
                }
                if h.bb_units > max_bb {
                    max_bb = h.bb_units;
                }
                if h.room_id < 32 {
                    room_mask |= 1u32 << (h.room_id as u32);
                }
                if h.game_type < 32 {
                    game_mask |= 1u32 << (h.game_type as u32);
                }
                if h.format < 32 {
                    format_mask |= 1u32 << (h.format as u32);
                }
            }
            header.min_timestamp_utc = min_ts;
            header.max_timestamp_utc = max_ts;
            header.min_bb_units = min_bb;
            header.max_bb_units = max_bb;
            header.room_mask = room_mask;
            header.game_mask = game_mask;
            header.format_mask = format_mask;
        }

        let mut player_csr: Vec<PlayerCsrEntry> = Vec::new();
        let mut i = 0usize;
        while i < self.player_hands.len() {
            let pid = self.player_hands[i].player_id;
            let start = i;
            i += 1;
            while i < self.player_hands.len() && self.player_hands[i].player_id == pid {
                i += 1;
            }
            header.bloom_insert(pid);
            player_csr.push(PlayerCsrEntry {
                player_id: pid,
                offset: start as u64,
                count: (i - start) as u32,
                _pad: 0,
            });
        }
        header.n_unique_players = player_csr.len() as u64;

        // 3. Build O(1) hand_local_idx -> player_hands positions accelerator (`hand_players.idx`)
        let n_hands = self.hands.len();
        let mut hp_counts = vec![0u32; n_hands];
        for rec in &self.player_hands {
            let idx = rec.hand_local_idx as usize;
            if idx < n_hands {
                hp_counts[idx] += 1;
            }
        }
        let mut hp_offsets = Vec::with_capacity(n_hands + 1);
        let mut acc = 0u64;
        for &c in &hp_counts {
            hp_offsets.push(acc);
            acc += c as u64;
        }
        hp_offsets.push(acc);

        let mut hp_cursors: Vec<usize> = hp_offsets[..n_hands].iter().map(|&o| o as usize).collect();
        let mut hp_positions = vec![0u32; acc as usize];
        for (pos, rec) in self.player_hands.iter().enumerate() {
            let idx = rec.hand_local_idx as usize;
            if idx < n_hands {
                let slot = hp_cursors[idx];
                hp_positions[slot] = pos as u32;
                hp_cursors[idx] += 1;
            }
        }
        for h_idx in 0..n_hands {
            let start = hp_offsets[h_idx] as usize;
            let end = hp_offsets[h_idx + 1] as usize;
            if end - start > 1 {
                hp_positions[start..end]
                    .sort_unstable_by_key(|&p| self.player_hands[p as usize].seat_idx);
            }
        }

        // 4. Compress EventV2Rec blocks (64 hands per zstd level-1 block on v3) -> `events.zst` + `event_blocks.idx`
        // Explicitly move & drop `events`, `player_hands`, and `raw_blocks` right after writing each
        // file so peak RAM during multi-million-hand imports stays ~50% lower!
        let events = std::mem::take(&mut self.events);
        let mut event_block_ranges: Vec<(usize, usize)> =
            Vec::with_capacity(n_hands.div_ceil(EVENT_BLOCK_HANDS_V3));
        let mut h_start = 0usize;
        while h_start < n_hands {
            let h_end = (h_start + EVENT_BLOCK_HANDS_V3).min(n_hands);
            let ev_start = self.hands[h_start].event_offset as usize;
            let last_h = &self.hands[h_end - 1];
            let ev_end = (last_h.event_offset as usize).saturating_add(last_h.event_count as usize);
            event_block_ranges.push((ev_start, ev_end.min(events.len())));
            h_start = h_end;
        }

        let compressed_event_blocks: Vec<Result<Vec<u8>>> = if event_block_ranges.len() >= 2 {
            compression_pool().install(|| {
                event_block_ranges
                    .par_iter()
                    .map(|&(ev_start, ev_end)| {
                        if ev_end <= ev_start {
                            Ok(Vec::new())
                        } else {
                            let raw: &[u8] = bytemuck::cast_slice(&events[ev_start..ev_end]);
                            compress_block(raw, ZSTD_COLUMN_LEVEL)
                        }
                    })
                    .collect()
            })
        } else {
            event_block_ranges
                .iter()
                .map(|&(ev_start, ev_end)| {
                    if ev_end <= ev_start {
                        Ok(Vec::new())
                    } else {
                        let raw: &[u8] = bytemuck::cast_slice(&events[ev_start..ev_end]);
                        compress_block(raw, ZSTD_COLUMN_LEVEL)
                    }
                })
                .collect()
        };
        drop(events);

        let mut event_blocks_idx: Vec<EventBlockEntry> =
            Vec::with_capacity(event_block_ranges.len());
        {
            let ev_file = File::create(self.segment_dir.join("events.zst"))?;
            let mut ev_writer = BufWriter::with_capacity(1 << 20, ev_file);
            let mut block_offset = 0u64;
            for (&(ev_start, ev_end), comp_res) in event_block_ranges
                .iter()
                .zip(compressed_event_blocks.into_iter())
            {
                let comp = comp_res?;
                let comp_len = comp.len() as u32;
                if !comp.is_empty() {
                    ev_writer.write_all(&comp)?;
                }
                event_blocks_idx.push(EventBlockEntry {
                    first_event_offset: ev_start as u64,
                    event_count: (ev_end.saturating_sub(ev_start)) as u32,
                    compressed_len: comp_len,
                    block_offset,
                });
                block_offset += comp_len as u64;
            }
            let ev_inner = ev_writer.into_inner().map_err(|e| e.into_error())?;
            ev_inner.sync_all()?;
        }

        // 5. Compress PlayerHandRec blocks (4,096 records per zstd level-1 block) -> `player_hands.zst` + `player_blocks.idx`
        let player_hands = std::mem::take(&mut self.player_hands);
        let n_ph = player_hands.len();
        let n_player_blocks = n_ph.div_ceil(PLAYER_BLOCK_RECS);
        let compressed_player_blocks: Vec<Result<Vec<u8>>> = if n_player_blocks >= 2 {
            compression_pool().install(|| {
                (0..n_player_blocks)
                    .into_par_iter()
                    .map(|b| {
                        let start = b * PLAYER_BLOCK_RECS;
                        let end = (start + PLAYER_BLOCK_RECS).min(n_ph);
                        let raw: &[u8] = bytemuck::cast_slice(&player_hands[start..end]);
                        compress_block(raw, ZSTD_COLUMN_LEVEL)
                    })
                    .collect()
            })
        } else {
            (0..n_player_blocks)
                .map(|b| {
                    let start = b * PLAYER_BLOCK_RECS;
                    let end = (start + PLAYER_BLOCK_RECS).min(n_ph);
                    let raw: &[u8] = bytemuck::cast_slice(&player_hands[start..end]);
                    compress_block(raw, ZSTD_COLUMN_LEVEL)
                })
                .collect()
        };
        // 5b. Write zero-copy hand-ordered columnar seat sidecar (`hand_seats_hot.bin`) while
        // `player_hands`, `hp_offsets`, and `hp_positions` are still resident in RAM (~1 MiB buffer).
        fast_index::write_hand_seats_hot_during_finish(
            &self.segment_dir,
            &header,
            &self.hands,
            &player_hands,
            &hp_offsets,
            &hp_positions,
        )?;
        drop(player_hands);

        let mut player_blocks_idx: Vec<PlayerBlockEntry> = Vec::with_capacity(n_player_blocks);
        {
            let ph_file = File::create(self.segment_dir.join("player_hands.zst"))?;
            let mut ph_writer = BufWriter::with_capacity(1 << 20, ph_file);
            let mut block_offset = 0u64;
            for (b, comp_res) in compressed_player_blocks.into_iter().enumerate() {
                let start = b * PLAYER_BLOCK_RECS;
                let end = (start + PLAYER_BLOCK_RECS).min(n_ph);
                let comp = comp_res?;
                let comp_len = comp.len() as u32;
                if !comp.is_empty() {
                    ph_writer.write_all(&comp)?;
                }
                player_blocks_idx.push(PlayerBlockEntry {
                    first_rec_idx: start as u64,
                    rec_count: (end - start) as u32,
                    compressed_len: comp_len,
                    block_offset,
                });
                block_offset += comp_len as u64;
            }
            let ph_inner = ph_writer.into_inner().map_err(|e| e.into_error())?;
            ph_inner.sync_all()?;
        }

        // 6. Optional raw text blocks (1,024 hands per zstd level-3 block)
        if self.store_raw_text {
            let raw_blocks = std::mem::take(&mut self.raw_blocks);
            let compressed_raw: Vec<Result<Vec<u8>>> = if raw_blocks.len() >= 2 {
                compression_pool().install(|| {
                    raw_blocks
                        .par_iter()
                        .map(|draft| compress_block(&draft.bytes, ZSTD_COMPRESSION_LEVEL))
                        .collect()
                })
            } else {
                raw_blocks
                    .iter()
                    .map(|draft| compress_block(&draft.bytes, ZSTD_COMPRESSION_LEVEL))
                    .collect()
            };

            let mut raw_index: Vec<RawIndexEntry> = Vec::with_capacity(self.hands.len());
            {
                let raw_blocks_file = File::create(self.segment_dir.join("raw_blocks.zst"))?;
                let mut raw_writer = BufWriter::with_capacity(1 << 20, raw_blocks_file);
                let mut block_offset = 0u64;

                for (draft, comp_res) in raw_blocks.into_iter().zip(compressed_raw.into_iter()) {
                    let comp = comp_res?;
                    let comp_len = comp.len() as u32;
                    let uncomp_len = draft.bytes.len() as u32;
                    if !comp.is_empty() {
                        raw_writer.write_all(&comp)?;
                    }
                    for &(in_block_offset, raw_len) in &draft.entries {
                        raw_index.push(RawIndexEntry {
                            block_offset,
                            block_compressed_len: comp_len,
                            block_uncompressed_len: uncomp_len,
                            in_block_offset,
                            raw_len,
                        });
                    }
                    block_offset += comp_len as u64;
                }
                let raw_inner = raw_writer.into_inner().map_err(|e| e.into_error())?;
                raw_inner.sync_all()?;
            }
            write_pod_slice(&self.segment_dir.join("raw_index.bin"), &raw_index)?;
        }

        // 7. Write fixed-width uncompressed columns & indices
        write_pod_slice(&self.segment_dir.join("hands.bin"), &self.hands)?;
        write_pod_slice(&self.segment_dir.join("event_blocks.idx"), &event_blocks_idx)?;
        write_pod_slice(
            &self.segment_dir.join("player_blocks.idx"),
            &player_blocks_idx,
        )?;
        write_pod_slice(&self.segment_dir.join("player_csr.idx"), &player_csr)?;
        write_hand_players_index(
            &self.segment_dir.join("hand_players.idx"),
            n_hands as u64,
            &hp_offsets,
            &hp_positions,
        )?;
        if self.has_any_tournament_hash {
            write_pod_slice(
                &self.segment_dir.join("tournament_hashes.bin"),
                &self.tournament_hashes,
            )?;
        }
        if self.has_any_room_hand_id {
            write_pod_slice(
                &self.segment_dir.join("room_hand_ids.bin"),
                &self.room_hand_ids,
            )?;
        }

        // Write header.bin last as segment commit marker
        write_pod_slice(
            &self.segment_dir.join("header.bin"),
            std::slice::from_ref(&header),
        )?;

        Ok(header)
    }
}

fn write_pod_slice<T: Pod>(path: &Path, slice: &[T]) -> Result<()> {
    let mut f = File::create(path)?;
    if !slice.is_empty() {
        f.write_all(bytemuck::cast_slice(slice))?;
    }
    f.sync_all()?;
    Ok(())
}

fn write_hand_players_index(
    path: &Path,
    n_hands: u64,
    offsets: &[u64],
    positions: &[u32],
) -> Result<()> {
    let mut f = File::create(path)?;
    let mut hdr = [0u8; 24];
    hdr[0..8].copy_from_slice(&HAND_PLAYERS_MAGIC);
    hdr[8..16].copy_from_slice(&n_hands.to_le_bytes());
    hdr[16..24].copy_from_slice(&(positions.len() as u64).to_le_bytes());
    f.write_all(&hdr)?;
    if !offsets.is_empty() {
        f.write_all(bytemuck::cast_slice(offsets))?;
    }
    if !positions.is_empty() {
        f.write_all(bytemuck::cast_slice(positions))?;
    }
    f.sync_all()?;
    Ok(())
}

/// Safe wrapper over `memmap2::Mmap` that handles 0-byte files cleanly on Windows.
enum MmapFile {
    Empty,
    Mapped(Mmap),
}

impl MmapFile {
    fn open(path: &Path) -> Result<Self> {
        let file = File::open(path)?;
        let len = file.metadata()?.len();
        if len == 0 {
            return Ok(Self::Empty);
        }
        // SAFETY: Segment files are immutable once written and never truncated/mutated while mapped.
        let mmap = unsafe { Mmap::map(&file)? };
        Ok(Self::Mapped(mmap))
    }

    #[inline]
    fn as_bytes(&self) -> &[u8] {
        match self {
            Self::Empty => &[],
            Self::Mapped(m) => m.as_ref(),
        }
    }
}

struct RawBlockCache {
    slots: Vec<(u64, Arc<Vec<u8>>)>,
    next_evict: usize,
}

impl RawBlockCache {
    fn new() -> Self {
        Self {
            slots: Vec::with_capacity(RAW_BLOCK_CACHE_SLOTS),
            next_evict: 0,
        }
    }

    fn get(&self, block_offset: u64) -> Option<Arc<Vec<u8>>> {
        self.slots
            .iter()
            .find(|(off, _)| *off == block_offset)
            .map(|(_, data)| Arc::clone(data))
    }

    fn insert(&mut self, block_offset: u64, data: Arc<Vec<u8>>) {
        if let Some(slot) = self.slots.iter_mut().find(|(off, _)| *off == block_offset) {
            slot.1 = data;
            return;
        }
        if self.slots.len() < RAW_BLOCK_CACHE_SLOTS {
            self.slots.push((block_offset, data));
        } else {
            self.slots[self.next_evict] = (block_offset, data);
            self.next_evict = (self.next_evict + 1) % RAW_BLOCK_CACHE_SLOTS;
        }
    }

    fn clear(&mut self) {
        self.slots.clear();
        self.next_evict = 0;
    }
}

/// Bounded 16-slot (and <= [`BLOCK_LRU_MAX_BYTES`]) true LRU cache for decompressed v2/v3 columnar blocks.
struct TypedBlockLru<T> {
    slots: Vec<(usize, Arc<[T]>)>,
    bytes: usize,
}

impl<T> TypedBlockLru<T> {
    fn new() -> Self {
        Self {
            slots: Vec::with_capacity(BLOCK_LRU_SLOTS),
            bytes: 0,
        }
    }

    fn get(&mut self, block_idx: usize) -> Option<Arc<[T]>> {
        let pos = self.slots.iter().position(|(idx, _)| *idx == block_idx)?;
        let entry = self.slots.remove(pos);
        let cloned = Arc::clone(&entry.1);
        self.slots.push(entry);
        Some(cloned)
    }

    fn insert(&mut self, block_idx: usize, data: Arc<[T]>) {
        let new_bytes = std::mem::size_of_val(&*data);
        if let Some(pos) = self.slots.iter().position(|(idx, _)| *idx == block_idx) {
            let old = self.slots.remove(pos);
            let old_bytes = std::mem::size_of_val(&*old.1);
            self.bytes = self.bytes.saturating_sub(old_bytes);
            sub_global_lru_bytes(old_bytes);
        }
        if new_bytes > BLOCK_LRU_MAX_BYTES {
            return;
        }
        while self.slots.len() >= BLOCK_LRU_SLOTS
            || (!self.slots.is_empty() && self.bytes.saturating_add(new_bytes) > BLOCK_LRU_MAX_BYTES)
        {
            let evicted = self.slots.remove(0);
            let ev_bytes = std::mem::size_of_val(&*evicted.1);
            self.bytes = self.bytes.saturating_sub(ev_bytes);
            sub_global_lru_bytes(ev_bytes);
        }
        // Enforce process-wide global LRU RSS ceiling across all segments (500M-hand DB safety).
        let cur_global = BLOCK_LRU_GLOBAL_BYTES.load(Ordering::Relaxed);
        if cur_global.saturating_add(new_bytes) > BLOCK_LRU_GLOBAL_MAX_BYTES {
            if !self.slots.is_empty() {
                let evicted = self.slots.remove(0);
                let ev_bytes = std::mem::size_of_val(&*evicted.1);
                self.bytes = self.bytes.saturating_sub(ev_bytes);
                sub_global_lru_bytes(ev_bytes);
            }
            if BLOCK_LRU_GLOBAL_BYTES
                .load(Ordering::Relaxed)
                .saturating_add(new_bytes)
                > BLOCK_LRU_GLOBAL_MAX_BYTES
            {
                return;
            }
        }
        self.bytes = self.bytes.saturating_add(new_bytes);
        BLOCK_LRU_GLOBAL_BYTES.fetch_add(new_bytes, Ordering::Relaxed);
        self.slots.push((block_idx, data));
    }

    fn clear(&mut self) {
        if self.bytes > 0 {
            sub_global_lru_bytes(self.bytes);
            self.bytes = 0;
        }
        self.slots.clear();
    }
}

impl<T> Drop for TypedBlockLru<T> {
    fn drop(&mut self) {
        self.clear();
    }
}

#[inline]
fn sub_global_lru_bytes(n: usize) {
    let _ = BLOCK_LRU_GLOBAL_BYTES.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |cur| {
        Some(cur.saturating_sub(n))
    });
}

enum SegmentPayload {
    V1 {
        events_mmap: MmapFile,
        player_hands_mmap: MmapFile,
    },
    V2 {
        events_zst_file: File,
        events_zst_len: u64,
        event_blocks_mmap: MmapFile,
        player_hands_zst_file: File,
        player_hands_zst_len: u64,
        player_blocks_mmap: MmapFile,
        /// Bounded 16-slot LRU cache for streaming/block event reads (used by `for_each_player_hand`,
        /// `for_each_hand`, `get_hand_by_uid`, `compact_segments`, `read_hand_events`).
        event_lru: Mutex<TypedBlockLru<EventV2Rec>>,
        /// Bounded 16-slot LRU cache for streaming/block player_hands reads (used by `hand_players`,
        /// `for_each_player_hand`, `read_player_hands`).
        player_lru: Mutex<TypedBlockLru<PlayerHandRec>>,
        /// Lock-free lazy per-block slots backing `&self -> &[EventV2Rec]` (`hand_events`).
        /// Empty on open & ingest; only touched blocks are decompressed.
        event_slice_slots: Vec<OnceLock<Arc<[EventV2Rec]>>>,
        /// Lock-free lazy per-block slots backing `&self -> &[PlayerHandRec]` (`player_hands_slice`).
        player_slice_slots: Vec<OnceLock<Arc<[PlayerHandRec]>>>,
        /// Lock-free lazy slots for players spanning >= 2 player blocks (at most 1 per block boundary).
        player_span_slots: Vec<OnceLock<Box<[PlayerHandRec]>>>,
        /// Fallback lazy full-segment slice ONLY if someone explicitly calls `seg.events()` on v2/v3.
        all_events_slot: OnceLock<Box<[EventV2Rec]>>,
        /// Fallback lazy full-segment slice ONLY if someone explicitly calls `seg.player_hands()` on v2/v3.
        all_player_hands_slot: OnceLock<Box<[PlayerHandRec]>>,
    },
}

/// Read-only reader over an immutable v1, v2, or v3 segment directory (`segments/seg_XXXXXX/`).
/// Metadata indices stay memory-mapped while compressed `.zst` payloads use positional file I/O
/// so large 500M+ hand databases keep minimal kernel WorkingSet and page-table overhead.
#[derive(Clone, Copy, PartialEq, Eq)]
struct CachedSidecarStamp {
    len: u64,
    modified: Option<SystemTime>,
    ino: u64,
}

impl CachedSidecarStamp {
    #[inline]
    fn from_meta(meta: &fs::Metadata) -> Self {
        #[cfg(unix)]
        let ino = {
            use std::os::unix::fs::MetadataExt;
            meta.ino()
        };
        #[cfg(not(unix))]
        let ino = 0u64;
        Self {
            len: meta.len(),
            modified: meta.modified().ok(),
            ino,
        }
    }
}

struct CachedSidecarMmap {
    mmap: Arc<Mmap>,
    stamp: CachedSidecarStamp,
}

pub struct SegmentReader {
    // A segment number or file name can be reused after closing and replacing a DB.
    // Only the lifetime of this reader identifies one immutable set of event blocks.
    reader_id: u64,
    dir: PathBuf,
    header: SegmentHeader,
    first_hand_uid: u64,
    last_hand_uid: u64,
    event_block_hands: usize,
    hands_mmap: MmapFile,
    player_csr_mmap: MmapFile,
    payload: SegmentPayload,
    has_raw_text: bool,
    raw_blocks_file: OnceLock<(File, u64)>,
    raw_index_mmap: OnceLock<MmapFile>,
    hand_players_mmap: OnceLock<Option<MmapFile>>,
    tournament_hashes_mmap: OnceLock<Option<MmapFile>>,
    has_tournament_hashes_cache: OnceLock<bool>,
    room_hand_ids_mmap: OnceLock<Option<MmapFile>>,
    has_room_hand_ids_cache: OnceLock<bool>,
    hand_seats_hot_mmap: OnceLock<Mmap>,
    hand_seats_hot_missing: AtomicBool,
    cached_sidecar_mmaps: RwLock<HashMap<String, CachedSidecarMmap>>,
    raw_cache: Mutex<RawBlockCache>,
}

const _: () = {
    fn _assert_send_sync<T: Send + Sync>() {}
    let _ = _assert_send_sync::<SegmentReader>;
};

/// Read and validate ONLY the 128-byte `header.bin` of an existing v1/v2/v3 segment directory
/// without opening or mapping any payload files (`hands.bin`, `events.zst`, `player_hands.zst`, `raw_blocks.zst`).
pub fn read_segment_header(segment_dir: &Path) -> Result<SegmentHeader> {
    let header_path = segment_dir.join("header.bin");
    let header_bytes = fs::read(&header_path)?;
    if header_bytes.len() != std::mem::size_of::<SegmentHeader>() {
        return Err(StorageError::Corrupt {
            path: header_path,
            detail: format!(
                "expected {} header bytes, got {}",
                std::mem::size_of::<SegmentHeader>(),
                header_bytes.len()
            ),
        });
    }
    let header: SegmentHeader =
        *bytemuck::try_from_bytes(&header_bytes).map_err(|e| StorageError::Corrupt {
            path: header_path.clone(),
            detail: format!("header alignment/decode error: {e}"),
        })?;
    if header.magic != SEGMENT_MAGIC {
        return Err(StorageError::Corrupt {
            path: header_path,
            detail: "invalid segment magic".into(),
        });
    }
    if !matches!(
        header.version,
        SEGMENT_VERSION_V1 | SEGMENT_VERSION_V2 | SEGMENT_VERSION_V3
    ) {
        return Err(StorageError::UnsupportedVersion {
            path: header_path,
            found: header.version,
            expected: SEGMENT_VERSION_V3,
        });
    }
    Ok(header)
}

impl SegmentReader {
    /// Open and validate an existing immutable v1, v2, or v3 segment directory.
    /// Decompresses zero bytes and avoids `mmap`-ing compressed `.zst` payloads on open.
    pub fn open(segment_dir: impl Into<PathBuf>) -> Result<Self> {
        let dir = segment_dir.into();
        let header = read_segment_header(&dir)?;
        let event_block_hands = event_block_hands_for_version(header.version);

        let hands_path = dir.join("hands.bin");
        let player_csr_path = dir.join("player_csr.idx");
        let hands_mmap = MmapFile::open(&hands_path)?;
        let player_csr_mmap = MmapFile::open(&player_csr_path)?;

        validate_pod_mmap::<HandRec>(&hands_path, &hands_mmap, header.n_hands as usize)?;
        validate_pod_mmap::<PlayerCsrEntry>(
            &player_csr_path,
            &player_csr_mmap,
            header.n_unique_players as usize,
        )?;

        let (payload, has_raw_text) = if header.version == SEGMENT_VERSION_V1 {
            let events_path = dir.join("events.bin");
            let player_hands_path = dir.join("player_hands.bin");
            let raw_index_path = dir.join("raw_index.bin");

            let events_mmap = MmapFile::open(&events_path)?;
            let player_hands_mmap = MmapFile::open(&player_hands_path)?;

            validate_pod_mmap::<EventV2Rec>(
                &events_path,
                &events_mmap,
                header.n_events as usize,
            )?;
            validate_pod_mmap::<PlayerHandRec>(
                &player_hands_path,
                &player_hands_mmap,
                header.n_player_hands as usize,
            )?;

            (
                SegmentPayload::V1 {
                    events_mmap,
                    player_hands_mmap,
                },
                raw_index_path.is_file(),
            )
        } else {
            // v2/v3 compressed segment — open positional File handles for `.zst` payloads and
            // validate metadata sizes on index files without faulting cold pages off disk.
            let events_zst_path = dir.join("events.zst");
            let event_blocks_path = dir.join("event_blocks.idx");
            let player_hands_zst_path = dir.join("player_hands.zst");
            let player_blocks_path = dir.join("player_blocks.idx");

            let events_zst_file = File::open(&events_zst_path)?;
            let events_zst_len = events_zst_file.metadata()?.len();
            let event_blocks_mmap = MmapFile::open(&event_blocks_path)?;
            let player_hands_zst_file = File::open(&player_hands_zst_path)?;
            let player_hands_zst_len = player_hands_zst_file.metadata()?.len();
            let player_blocks_mmap = MmapFile::open(&player_blocks_path)?;

            let n_event_blocks = (header.n_hands as usize).div_ceil(event_block_hands);
            let n_player_blocks = (header.n_player_hands as usize).div_ceil(PLAYER_BLOCK_RECS);

            validate_pod_mmap::<EventBlockEntry>(
                &event_blocks_path,
                &event_blocks_mmap,
                n_event_blocks,
            )?;
            validate_pod_mmap::<PlayerBlockEntry>(
                &player_blocks_path,
                &player_blocks_mmap,
                n_player_blocks,
            )?;

            let has_raw_text = dir.join("raw_index.bin").is_file();

            let mut event_slice_slots = Vec::with_capacity(n_event_blocks);
            event_slice_slots.resize_with(n_event_blocks, OnceLock::new);
            let mut player_slice_slots = Vec::with_capacity(n_player_blocks);
            player_slice_slots.resize_with(n_player_blocks, OnceLock::new);
            let mut player_span_slots = Vec::with_capacity(n_player_blocks);
            player_span_slots.resize_with(n_player_blocks, OnceLock::new);

            (
                SegmentPayload::V2 {
                    events_zst_file,
                    events_zst_len,
                    event_blocks_mmap,
                    player_hands_zst_file,
                    player_hands_zst_len,
                    player_blocks_mmap,
                    event_lru: Mutex::new(TypedBlockLru::new()),
                    player_lru: Mutex::new(TypedBlockLru::new()),
                    event_slice_slots,
                    player_slice_slots,
                    player_span_slots,
                    all_events_slot: OnceLock::new(),
                    all_player_hands_slot: OnceLock::new(),
                },
                has_raw_text,
            )
        };

        let hands_slice: &[HandRec] = bytemuck::cast_slice(hands_mmap.as_bytes());
        let (first_hand_uid, last_hand_uid) = match (hands_slice.first(), hands_slice.last()) {
            (Some(f), Some(l)) => (f.hand_uid, l.hand_uid),
            _ => (0, 0),
        };

        static NEXT_READER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        Ok(Self {
            reader_id: NEXT_READER.fetch_add(1, Ordering::Relaxed),
            dir,
            header,
            first_hand_uid,
            last_hand_uid,
            event_block_hands,
            hands_mmap,
            player_csr_mmap,
            payload,
            has_raw_text,
            raw_blocks_file: OnceLock::new(),
            raw_index_mmap: OnceLock::new(),
            hand_players_mmap: OnceLock::new(),
            tournament_hashes_mmap: OnceLock::new(),
            has_tournament_hashes_cache: OnceLock::new(),
            room_hand_ids_mmap: OnceLock::new(),
            has_room_hand_ids_cache: OnceLock::new(),
            hand_seats_hot_mmap: OnceLock::new(),
            hand_seats_hot_missing: AtomicBool::new(false),
            cached_sidecar_mmaps: RwLock::new(HashMap::new()),
            raw_cache: Mutex::new(RawBlockCache::new()),
        })
    }

    #[inline]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    #[inline]
    pub fn hand_uid_range(&self) -> Option<(u64, u64)> {
        if self.header.n_hands == 0 {
            None
        } else {
            Some((self.first_hand_uid, self.last_hand_uid))
        }
    }

    #[inline]
    pub fn segment_id(&self) -> u32 {
        self.header.segment_id
    }

    #[inline]
    pub fn is_v2(&self) -> bool {
        matches!(self.payload, SegmentPayload::V2 { .. })
    }

    #[inline]
    pub fn event_block_count(&self) -> usize {
        match &self.payload {
            SegmentPayload::V1 { .. } => {
                (self.header.n_hands as usize).div_ceil(self.event_block_hands.max(1))
            }
            SegmentPayload::V2 {
                event_blocks_mmap, ..
            } => bytemuck::cast_slice::<u8, EventBlockEntry>(event_blocks_mmap.as_bytes()).len(),
        }
    }

    /// Direct zero-copy view of `hand_players.idx` `(offsets, positions)` when present (lazily mapped on first use).
    /// Transient I/O / mmap errors are NOT permanently cached in `OnceLock`.
    #[inline]
    pub fn hand_players_index(&self) -> Option<(&[u64], &[u32])> {
        let hp_mm = if let Some(cached) = self.hand_players_mmap.get() {
            cached.as_ref()?
        } else {
            let hp_path = self.dir.join("hand_players.idx");
            match MmapFile::open(&hp_path) {
                Ok(mm) => {
                    let val = if validate_hand_players_mmap(
                        &mm,
                        self.header.n_hands as usize,
                        self.header.n_player_hands as usize,
                    ) {
                        Some(mm)
                    } else {
                        None
                    };
                    let _ = self.hand_players_mmap.set(val);
                    self.hand_players_mmap.get()?.as_ref()?
                }
                Err(StorageError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => {
                    let _ = self.hand_players_mmap.set(None);
                    return None;
                }
                Err(_) => {
                    // Transient I/O / VA pressure error: retry next time instead of caching None forever.
                    return None;
                }
            }
        };
        let bytes = hp_mm.as_bytes();
        let n_hands = self.header.n_hands as usize;
        let offsets_end = 24 + (n_hands + 1) * 8;
        if offsets_end > bytes.len() {
            return None;
        }
        let offsets: &[u64] = bytemuck::cast_slice(&bytes[24..offsets_end]);
        let positions: &[u32] = bytemuck::cast_slice(&bytes[offsets_end..]);
        Some((offsets, positions))
    }

    /// Returns `true` if `tournament_hashes.bin` exists for this segment (lazily checked on first call).
    #[inline]
    pub fn has_tournament_hashes(&self) -> bool {
        if let Some(opt) = self.tournament_hashes_mmap.get() {
            return opt.is_some();
        }
        *self
            .has_tournament_hashes_cache
            .get_or_init(|| self.dir.join("tournament_hashes.bin").is_file())
    }

    /// Returns the memory-mapped slice of precomputed 64-bit `tournament_hash` values (`n_hands` entries).
    /// Lazily maps `tournament_hashes.bin` on first access; transient I/O errors are never cached forever.
    #[inline]
    pub fn tournament_hashes_slice(&self) -> Option<&[u64]> {
        let mm_opt = if let Some(cached) = self.tournament_hashes_mmap.get() {
            cached.as_ref()
        } else {
            let path = self.dir.join("tournament_hashes.bin");
            match MmapFile::open(&path) {
                Ok(mm) => {
                    let expected =
                        (self.header.n_hands as usize).saturating_mul(std::mem::size_of::<u64>());
                    let valid = mm.as_bytes().len() == expected
                        && bytemuck::try_cast_slice::<u8, u64>(mm.as_bytes()).is_ok();
                    let val = if valid { Some(mm) } else { None };
                    let _ = self.has_tournament_hashes_cache.set(val.is_some());
                    let _ = self.tournament_hashes_mmap.set(val);
                    self.tournament_hashes_mmap.get().and_then(|o| o.as_ref())
                }
                Err(StorageError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => {
                    let _ = self.has_tournament_hashes_cache.set(false);
                    let _ = self.tournament_hashes_mmap.set(None);
                    None
                }
                Err(_) => {
                    // Transient I/O error: do NOT poison OnceLock forever.
                    return None;
                }
            }
        };
        let mm = mm_opt?;
        Some(bytemuck::cast_slice(mm.as_bytes()))
    }

    /// O(1) lookup of the precomputed 64-bit `tournament_hash` for `local_idx` (`0` when cash/absent).
    /// Lazily maps `tournament_hashes.bin` on first access; transient I/O errors are never cached forever.
    #[inline]
    pub fn tournament_hash(&self, local_idx: u32) -> u64 {
        self.tournament_hashes_slice()
            .and_then(|hashes| hashes.get(local_idx as usize).copied())
            .unwrap_or(0)
    }

    // -------------------------------------------------------------------------
    // Generic Safe Atomic Sidecar I/O & Zero-Copy `hand_seats_hot.bin` Access
    // -------------------------------------------------------------------------

    /// Full path `seg_XXXXXX/<filename>` for a per-segment sidecar file.
    #[inline]
    pub fn sidecar_path(&self, filename: &str) -> PathBuf {
        fast_index::sidecar_path_in_dir(&self.dir, filename)
    }

    /// Build a standard 48-byte [`SidecarHeader`] stamped with this segment's identity and counts.
    #[inline]
    pub fn sidecar_header(&self, magic: [u8; 8], version: u32, flags: u32) -> SidecarHeader {
        SidecarHeader::from_segment_header(&self.header, magic, version, flags)
    }

    /// Open and memory-map `seg_XXXXXX/<filename>`, validating its 48-byte [`SidecarHeader`]
    /// (`magic`, `version`, `segment_id`, `n_hands`, `n_events`, `n_player_hands`).
    /// Returns `None` if missing, truncated, corrupted, stale, or on transient I/O error.
    #[inline]
    pub fn open_sidecar_mmap(
        &self,
        filename: &str,
        expected_magic: [u8; 8],
        expected_version: u32,
    ) -> Option<Mmap> {
        fast_index::open_validated_sidecar_mmap(
            &self.dir,
            &self.header,
            filename,
            expected_magic,
            expected_version,
        )
    }

    /// Atomically write `seg_XXXXXX/<filename>` with a standard 48-byte [`SidecarHeader`]
    /// (`flags = 0`): writes `<filename>.tmp.<pid>.<tid>.<seq>`, invokes `payload_writer`,
    /// flushes + `sync_all`, and atomically renames into place.
    ///
    /// Returns `Ok(true)` if installed (or already installed by a concurrent thread), or
    /// `Ok(false)` cleanly without erroring on read-only filesystems.
    pub fn write_sidecar_atomic<F>(
        &self,
        filename: &str,
        magic: [u8; 8],
        version: u32,
        payload_writer: F,
    ) -> Result<bool>
    where
        F: FnOnce(&mut BufWriter<File>) -> Result<()>,
    {
        self.write_sidecar_atomic_with_flags(filename, magic, version, 0, payload_writer)
    }

    /// Variant of [`Self::write_sidecar_atomic`] that records custom sidecar `flags` in the
    /// 48-byte [`SidecarHeader`].
    pub fn write_sidecar_atomic_with_flags<F>(
        &self,
        filename: &str,
        magic: [u8; 8],
        version: u32,
        flags: u32,
        payload_writer: F,
    ) -> Result<bool>
    where
        F: FnOnce(&mut BufWriter<File>) -> Result<()>,
    {
        fast_index::write_sidecar_atomic_in_dir(
            &self.dir,
            &self.header,
            filename,
            magic,
            version,
            flags,
            payload_writer,
        )
    }

    /// Return a cached, validated `Arc<Mmap>` for an immutable segment sidecar file (e.g.
    /// `decisions_hot.bin`, `decisions_ev.bin`, `decisions_num.bin`, `pot_meta.bin`).
    ///
    /// Uses a lightweight `stat()` stamp (`len`, `modified`, `ino`) so warm queries avoid
    /// repeated `open + mmap + munmap` syscalls and TLB shootdowns while safely detecting
    /// external deletion, truncation, or replacement (never risking SIGBUS or stale cache).
    /// Returns `None` without caching when the file is missing or fails `validate`.
    pub fn get_or_open_cached_mmap<F>(&self, filename: &str, validate: F) -> Option<Arc<Mmap>>
    where
        F: FnOnce(&Mmap) -> bool,
    {
        let path = self.dir.join(filename);
        let meta = match fs::metadata(&path) {
            Ok(m) if m.is_file() && m.len() > 0 => m,
            _ => {
                if self
                    .cached_sidecar_mmaps
                    .read()
                    .is_ok_and(|g| g.contains_key(filename))
                {
                    if let Ok(mut guard) = self.cached_sidecar_mmaps.write() {
                        guard.remove(filename);
                    }
                }
                return None;
            }
        };
        let stamp = CachedSidecarStamp::from_meta(&meta);
        if let Ok(guard) = self.cached_sidecar_mmaps.read() {
            if let Some(entry) = guard.get(filename) {
                if entry.stamp == stamp {
                    return Some(Arc::clone(&entry.mmap));
                }
            }
        }
        let file = File::open(&path).ok()?;
        let opened_meta = file.metadata().ok()?;
        if opened_meta.len() == 0 {
            return None;
        }
        let opened_stamp = CachedSidecarStamp::from_meta(&opened_meta);
        // SAFETY: Sidecar files are written atomically via temp file + rename; stamp re-check
        // above prevents reading past truncated files if replaced externally.
        let mmap = unsafe { Mmap::map(&file).ok()? };
        if !validate(&mmap) {
            if self
                .cached_sidecar_mmaps
                .read()
                .is_ok_and(|g| g.contains_key(filename))
            {
                if let Ok(mut guard) = self.cached_sidecar_mmaps.write() {
                    guard.remove(filename);
                }
            }
            return None;
        }
        let arc = Arc::new(mmap);
        if let Ok(mut guard) = self.cached_sidecar_mmaps.write() {
            if let Some(existing) = guard.get(filename) {
                if existing.stamp == opened_stamp {
                    return Some(Arc::clone(&existing.mmap));
                }
            }
            guard.insert(
                filename.to_string(),
                CachedSidecarMmap {
                    mmap: Arc::clone(&arc),
                    stamp: opened_stamp,
                },
            );
        }
        Some(arc)
    }

    /// Zero-copy columnar view of `hand_seats_hot.bin` if present and valid (lazily mapped on first use).
    /// Returns `None` without writing when absent or corrupt; call [`Self::ensure_hand_seats_hot`]
    /// to lazily build it atomically on writable filesystems.
    #[inline]
    pub fn hand_seats_hot(&self) -> Option<HandSeatsHotView<'_>> {
        if let Some(mm) = self.hand_seats_hot_mmap.get() {
            return HandSeatsHotView::parse(mm, &self.header);
        }
        if self.hand_seats_hot_missing.load(Ordering::Acquire) {
            return None;
        }
        if let Some(mm) = self.open_sidecar_mmap(
            HAND_SEATS_HOT_FILENAME,
            HAND_SEATS_HOT_MAGIC,
            HAND_SEATS_HOT_VERSION,
        ) {
            if HandSeatsHotView::parse(&mm, &self.header).is_some() {
                let _ = self.hand_seats_hot_mmap.set(mm);
                let cached = self.hand_seats_hot_mmap.get()?;
                return HandSeatsHotView::parse(cached, &self.header);
            }
        }
        // Only cache the negative probe when the file genuinely does not exist (avoid caching
        // transient I/O errors forever). `ensure_hand_seats_hot` resets this flag upon building.
        if !self.dir.join(HAND_SEATS_HOT_FILENAME).is_file() {
            self.hand_seats_hot_missing.store(true, Ordering::Release);
        }
        None
    }

    /// Returns `true` if a valid `hand_seats_hot.bin` sidecar is already mapped or present on disk.
    #[inline]
    pub fn has_hand_seats_hot(&self) -> bool {
        self.hand_seats_hot().is_some()
    }

    /// Byte size of `hand_seats_hot.bin` if mapped or present on disk (`0` if absent).
    #[inline]
    pub fn hand_seats_hot_disk_bytes(&self) -> u64 {
        if let Some(mm) = self.hand_seats_hot_mmap.get() {
            return mm.len() as u64;
        }
        fs::metadata(self.dir.join(HAND_SEATS_HOT_FILENAME))
            .map(|m| m.len())
            .unwrap_or(0)
    }

    /// Ensure `hand_seats_hot.bin` exists for this segment (building it atomically via
    /// `tmp -> rename` if missing/corrupt) and return its zero-copy [`HandSeatsHotView`].
    /// Gracefully returns `Ok(None)` on read-only filesystems without erroring.
    pub fn ensure_hand_seats_hot(&self) -> Result<Option<HandSeatsHotView<'_>>> {
        self.ensure_hand_seats_hot_cancellable(None)
    }

    /// Cancellable variant of [`Self::ensure_hand_seats_hot`].
    pub fn ensure_hand_seats_hot_cancellable(
        &self,
        cancel: Option<&AtomicBool>,
    ) -> Result<Option<HandSeatsHotView<'_>>> {
        if let Some(view) = self.hand_seats_hot() {
            return Ok(Some(view));
        }
        if !fast_index::build_hand_seats_hot_for_segment(self, cancel)? {
            return Ok(None);
        }
        self.hand_seats_hot_missing.store(false, Ordering::Release);
        if let Some(mm) = self.open_sidecar_mmap(
            HAND_SEATS_HOT_FILENAME,
            HAND_SEATS_HOT_MAGIC,
            HAND_SEATS_HOT_VERSION,
        ) {
            if HandSeatsHotView::parse(&mm, &self.header).is_some() {
                let _ = self.hand_seats_hot_mmap.set(mm);
                if let Some(cached) = self.hand_seats_hot_mmap.get() {
                    return Ok(HandSeatsHotView::parse(cached, &self.header));
                }
            }
        }
        Ok(None)
    }

    /// Drop cached `tournament_hashes.bin` mmap and presence flag (e.g. after atomic backfill).
    pub fn reset_tournament_hashes_cache(&mut self) {
        let _ = self.tournament_hashes_mmap.take();
        let _ = self.has_tournament_hashes_cache.take();
        let _ = self.room_hand_ids_mmap.take();
        let _ = self.has_room_hand_ids_cache.take();
    }

    /// Returns `true` if `room_hand_ids.bin` exists for this segment (lazily checked on first call).
    #[inline]
    pub fn has_room_hand_ids(&self) -> bool {
        if let Some(opt) = self.room_hand_ids_mmap.get() {
            return opt.is_some();
        }
        *self
            .has_room_hand_ids_cache
            .get_or_init(|| self.dir.join("room_hand_ids.bin").is_file())
    }

    /// O(1) lookup of the precomputed 64-bit room hand ID (`#Game No`) for `local_idx` (`0` when absent/non-numeric).
    /// Lazily maps `room_hand_ids.bin` on first access; transient I/O errors are never cached forever.
    #[inline]
    pub fn room_hand_id_u64(&self, local_idx: u32) -> u64 {
        let mm_opt = if let Some(cached) = self.room_hand_ids_mmap.get() {
            cached.as_ref()
        } else {
            let path = self.dir.join("room_hand_ids.bin");
            match MmapFile::open(&path) {
                Ok(mm) => {
                    let expected =
                        (self.header.n_hands as usize).saturating_mul(std::mem::size_of::<u64>());
                    let valid = mm.as_bytes().len() == expected
                        && bytemuck::try_cast_slice::<u8, u64>(mm.as_bytes()).is_ok();
                    let val = if valid { Some(mm) } else { None };
                    let _ = self.has_room_hand_ids_cache.set(val.is_some());
                    let _ = self.room_hand_ids_mmap.set(val);
                    self.room_hand_ids_mmap.get().and_then(|o| o.as_ref())
                }
                Err(StorageError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => {
                    let _ = self.has_room_hand_ids_cache.set(false);
                    let _ = self.room_hand_ids_mmap.set(None);
                    None
                }
                Err(_) => {
                    return 0;
                }
            }
        };
        let Some(mm) = mm_opt else {
            return 0;
        };
        let ids: &[u64] = bytemuck::cast_slice(mm.as_bytes());
        ids.get(local_idx as usize).copied().unwrap_or(0)
    }

    #[inline]
    pub(crate) fn is_raw_blocks_mapped(&self) -> bool {
        self.raw_blocks_file.get().is_some()
    }

    /// Exact byte size of core segment files already resident in memory / open handles (0 syscalls).
    pub(crate) fn core_disk_bytes_no_io(&self) -> u64 {
        let mut sum = std::mem::size_of::<SegmentHeader>() as u64;
        sum = sum.saturating_add(self.hands_mmap.as_bytes().len() as u64);
        sum = sum.saturating_add(self.player_csr_mmap.as_bytes().len() as u64);
        match &self.payload {
            SegmentPayload::V1 {
                events_mmap,
                player_hands_mmap,
            } => {
                sum = sum.saturating_add(events_mmap.as_bytes().len() as u64);
                sum = sum.saturating_add(player_hands_mmap.as_bytes().len() as u64);
            }
            SegmentPayload::V2 {
                events_zst_len,
                event_blocks_mmap,
                player_hands_zst_len,
                player_blocks_mmap,
                ..
            } => {
                sum = sum.saturating_add(*events_zst_len);
                sum = sum.saturating_add(event_blocks_mmap.as_bytes().len() as u64);
                sum = sum.saturating_add(*player_hands_zst_len);
                sum = sum.saturating_add(player_blocks_mmap.as_bytes().len() as u64);
                sum = sum.saturating_add(
                    24u64
                        .saturating_add(self.header.n_hands.saturating_add(1).saturating_mul(8))
                        .saturating_add(self.header.n_player_hands.saturating_mul(4)),
                );
            }
        }
        if let Some(Some(th)) = self.tournament_hashes_mmap.get() {
            sum = sum.saturating_add(th.as_bytes().len() as u64);
        } else if self
            .has_tournament_hashes_cache
            .get()
            .copied()
            .unwrap_or(false)
        {
            sum = sum.saturating_add(self.header.n_hands.saturating_mul(8));
        }
        if let Some(Some(rh)) = self.room_hand_ids_mmap.get() {
            sum = sum.saturating_add(rh.as_bytes().len() as u64);
        } else if self
            .has_room_hand_ids_cache
            .get()
            .copied()
            .unwrap_or(false)
        {
            sum = sum.saturating_add(self.header.n_hands.saturating_mul(8));
        }
        if let Some(hsh) = self.hand_seats_hot_mmap.get() {
            sum = sum.saturating_add(hsh.len() as u64);
        }
        if self.has_raw_text {
            sum = sum.saturating_add(
                self.header
                    .n_hands
                    .saturating_mul(std::mem::size_of::<RawIndexEntry>() as u64),
            );
            if let Some((_, rb_len)) = self.raw_blocks_file.get() {
                sum = sum.saturating_add(*rb_len);
            }
        }
        sum
    }

    /// Hand index range `(h_start, h_end)` covered by `block_idx` (`256` on v2, `64` on v3; O(1), zero decompression).
    #[inline]
    pub fn event_block_hand_range(&self, block_idx: usize) -> Option<(usize, usize)> {
        let n_hands = self.header.n_hands as usize;
        let step = self.event_block_hands.max(1);
        let h_start = block_idx.saturating_mul(step);
        if h_start >= n_hands {
            return None;
        }
        let h_end = (h_start + step).min(n_hands);
        Some((h_start, h_end))
    }

    /// Lock-free, bounded-RAM ephemeral decompression of a single event block into a reusable
    /// caller-owned buffer `buf` (zero per-block allocation or zero-fill once `buf` reaches block capacity).
    /// Returns `Ok(Some((hand_start_idx, hand_end_idx, first_event_offset, event_len)))`;
    /// valid events live in `&buf[..event_len]`.
    pub fn read_event_block_into(
        &self,
        block_idx: usize,
        buf: &mut Vec<EventV2Rec>,
    ) -> Result<Option<(usize, usize, u64, usize)>> {
        let Some((h_start, h_end)) = self.event_block_hand_range(block_idx) else {
            return Ok(None);
        };
        match &self.payload {
            SegmentPayload::V1 { events_mmap, .. } => {
                let all: &[EventV2Rec] = bytemuck::cast_slice(events_mmap.as_bytes());
                let hands = self.hands();
                let ev_start = hands[h_start].event_offset as usize;
                let last_h = &hands[h_end - 1];
                let ev_end = (last_h.event_offset as usize)
                    .saturating_add(last_h.event_count as usize)
                    .min(all.len());
                let slice = if ev_start <= ev_end {
                    &all[ev_start..ev_end]
                } else {
                    &[]
                };
                if buf.len() < slice.len() {
                    buf.resize(slice.len(), EventV2Rec::zeroed());
                }
                buf[..slice.len()].copy_from_slice(slice);
                Ok(Some((h_start, h_end, ev_start as u64, slice.len())))
            }
            SegmentPayload::V2 {
                event_blocks_mmap, ..
            } => {
                let blocks: &[EventBlockEntry] =
                    bytemuck::cast_slice(event_blocks_mmap.as_bytes());
                let Some(entry) = blocks.get(block_idx) else {
                    return Ok(None);
                };
                let len = self.decompress_event_block_into(block_idx, buf)?;
                Ok(Some((h_start, h_end, entry.first_event_offset, len)))
            }
        }
    }

    /// Bulk sequential read of up to `max_blocks` contiguous compressed event blocks starting at
    /// `start_block` from `events.zst` in ONE positional read syscall into reusable `comp_buf`.
    /// Enforces monotonic layout, bounded inter-block gaps, and `EVENT_SUPERCHUNK_MAX_BYTES` cap.
    /// Returns `Ok(Some((actual_end_block, base_file_offset, byte_len)))` on v2/v3, or `Ok(None)`
    /// on v1 / OOB / non-contiguous / oversized single block (caller falls back to per-block reads).
    pub fn read_event_superchunk_raw(
        &self,
        start_block: usize,
        max_blocks: usize,
        comp_buf: &mut Vec<u8>,
    ) -> Result<Option<(usize, u64, usize)>> {
        let SegmentPayload::V2 {
            events_zst_file,
            events_zst_len,
            event_blocks_mmap,
            ..
        } = &self.payload
        else {
            return Ok(None);
        };
        let blocks: &[EventBlockEntry] = bytemuck::cast_slice(event_blocks_mmap.as_bytes());
        let Some(span) = plan_superchunk_span(
            blocks,
            start_block,
            max_blocks,
            *events_zst_len,
            EVENT_SUPERCHUNK_MAX_BYTES,
            &self.dir,
            "events.zst",
            |e| (e.block_offset, e.compressed_len),
        )?
        else {
            return Ok(None);
        };
        if span.total_bytes == 0 {
            return Ok(Some((span.actual_end, span.base_off, 0)));
        }
        if comp_buf.len() < span.total_bytes {
            comp_buf.resize(span.total_bytes, 0);
        }
        read_file_exact_at(
            events_zst_file,
            span.base_off,
            &mut comp_buf[..span.total_bytes],
            &self.dir,
            "events.zst",
        )?;
        Ok(Some((span.actual_end, span.base_off, span.total_bytes)))
    }

    /// Decompress event block `block_idx` directly from a previously loaded compressed super-chunk
    /// slice `&comp_slice` (zero syscalls). Falls back seamlessly to `read_event_block_into`
    /// if `block_idx` lies outside the loaded byte window or on v1 segments.
    pub fn decompress_event_block_from_superchunk(
        &self,
        block_idx: usize,
        base_file_offset: u64,
        comp_slice: &[u8],
        buf: &mut Vec<EventV2Rec>,
    ) -> Result<Option<(usize, usize, u64, usize)>> {
        let Some((h_start, h_end)) = self.event_block_hand_range(block_idx) else {
            return Ok(None);
        };
        match &self.payload {
            SegmentPayload::V1 { .. } => self.read_event_block_into(block_idx, buf),
            SegmentPayload::V2 {
                event_blocks_mmap, ..
            } => {
                let blocks: &[EventBlockEntry] =
                    bytemuck::cast_slice(event_blocks_mmap.as_bytes());
                let Some(entry) = blocks.get(block_idx) else {
                    return Ok(None);
                };
                if entry.event_count == 0 {
                    return Ok(Some((h_start, h_end, entry.first_event_offset, 0)));
                }
                if entry.compressed_len > 0 {
                    if let Some(rel_start_u64) = entry.block_offset.checked_sub(base_file_offset) {
                        if let Ok(rel_start) = usize::try_from(rel_start_u64) {
                            if let Some(rel_end) = rel_start.checked_add(entry.compressed_len as usize)
                            {
                                if rel_end <= comp_slice.len() {
                                    let len = decompress_pod_block_into::<EventV2Rec>(
                                        &comp_slice[rel_start..rel_end],
                                        entry.event_count as usize,
                                        &self.dir,
                                        "events.zst",
                                        buf,
                                    )?;
                                    return Ok(Some((
                                        h_start,
                                        h_end,
                                        entry.first_event_offset,
                                        len,
                                    )));
                                }
                            }
                        }
                    }
                }
                let len = self.decompress_event_block_into(block_idx, buf)?;
                Ok(Some((h_start, h_end, entry.first_event_offset, len)))
            }
        }
    }

    /// Lock-free, bounded-RAM ephemeral decompression of a single event block.
    /// Returns `Ok(Some((hand_start_idx, hand_end_idx, first_event_offset, events)))` without pinning
    /// any memory in `OnceLock` caches (flat ~30 MB peak RAM even across 500M-hand databases).
    /// Propagates decompression/corruption errors explicitly (zero silent drops).
    pub fn read_event_block_ephemeral(
        &self,
        block_idx: usize,
    ) -> Result<Option<(usize, usize, u64, Vec<EventV2Rec>)>> {
        let Some((h_start, h_end)) = self.event_block_hand_range(block_idx) else {
            return Ok(None);
        };
        match &self.payload {
            SegmentPayload::V1 { events_mmap, .. } => {
                let all: &[EventV2Rec] = bytemuck::cast_slice(events_mmap.as_bytes());
                let hands = self.hands();
                let ev_start = hands[h_start].event_offset as usize;
                let last_h = &hands[h_end - 1];
                let ev_end = (last_h.event_offset as usize)
                    .saturating_add(last_h.event_count as usize)
                    .min(all.len());
                let evs = if ev_start <= ev_end {
                    all[ev_start..ev_end].to_vec()
                } else {
                    Vec::new()
                };
                Ok(Some((h_start, h_end, ev_start as u64, evs)))
            }
            SegmentPayload::V2 {
                event_blocks_mmap, ..
            } => {
                let blocks: &[EventBlockEntry] =
                    bytemuck::cast_slice(event_blocks_mmap.as_bytes());
                let Some(entry) = blocks.get(block_idx) else {
                    return Ok(None);
                };
                let evs = self.decompress_event_block_raw(block_idx)?;
                Ok(Some((h_start, h_end, entry.first_event_offset, evs)))
            }
        }
    }

    /// Number of compressed player blocks in this segment (`1` on v1 if non-empty).
    #[inline]
    pub fn player_block_count(&self) -> usize {
        match &self.payload {
            SegmentPayload::V1 { .. } => usize::from(self.header.n_player_hands > 0),
            SegmentPayload::V2 {
                player_blocks_mmap, ..
            } => {
                let blocks: &[PlayerBlockEntry] =
                    bytemuck::cast_slice(player_blocks_mmap.as_bytes());
                blocks.len()
            }
        }
    }

    /// Serial (current-thread) variant of [`SegmentReader::read_all_player_hands_into_cancellable`]
    /// for callers that already parallelize across segments without nested thread-pool barriers.
    /// Uses 64-block super-chunk I/O on v2/v3 segments to minimize syscalls.
    pub fn read_all_player_hands_serial_into_cancellable(
        &self,
        cancel: Option<&AtomicBool>,
        buf: &mut Vec<PlayerHandRec>,
    ) -> Result<usize> {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err(StorageError::Cancelled);
        }
        match &self.payload {
            SegmentPayload::V1 {
                player_hands_mmap, ..
            } => {
                let slice: &[PlayerHandRec] = bytemuck::cast_slice(player_hands_mmap.as_bytes());
                if buf.len() < slice.len() {
                    buf.resize(slice.len(), PlayerHandRec::zeroed());
                }
                buf[..slice.len()].copy_from_slice(slice);
                Ok(slice.len())
            }
            SegmentPayload::V2 {
                player_hands_zst_file,
                player_hands_zst_len,
                player_blocks_mmap,
                all_player_hands_slot,
                ..
            } => {
                if let Some(existing) = all_player_hands_slot.get() {
                    if buf.len() < existing.len() {
                        buf.resize(existing.len(), PlayerHandRec::zeroed());
                    }
                    buf[..existing.len()].copy_from_slice(existing);
                    return Ok(existing.len());
                }
                let blocks: &[PlayerBlockEntry] =
                    bytemuck::cast_slice(player_blocks_mmap.as_bytes());
                let n_blocks = blocks.len();
                if n_blocks == 0 {
                    return Ok(0);
                }
                let mut exact_total = 0usize;
                for e in blocks {
                    exact_total = exact_total.saturating_add(e.rec_count as usize);
                }
                if exact_total == 0 {
                    return Ok(0);
                }
                if buf.len() < exact_total {
                    buf.resize(exact_total, PlayerHandRec::zeroed());
                }
                let mut comp_buf: Vec<u8> = Vec::new();
                let mut off = 0usize;
                let mut start_b = 0usize;
                while start_b < n_blocks {
                    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                        return Err(StorageError::Cancelled);
                    }
                    let span_opt = plan_superchunk_span(
                        blocks,
                        start_b,
                        PLAYER_SUPERCHUNK_BLOCKS,
                        *player_hands_zst_len,
                        PLAYER_SUPERCHUNK_MAX_BYTES,
                        &self.dir,
                        "player_hands.zst",
                        |e| (e.block_offset, e.compressed_len),
                    )?;
                    if let Some(span) = span_opt {
                        if span.total_bytes > 0 {
                            if comp_buf.len() < span.total_bytes {
                                comp_buf.resize(span.total_bytes, 0);
                            }
                            read_file_exact_at(
                                player_hands_zst_file,
                                span.base_off,
                                &mut comp_buf[..span.total_bytes],
                                &self.dir,
                                "player_hands.zst",
                            )?;
                            let comp_slice = &comp_buf[..span.total_bytes];
                            for (rel_idx, entry) in
                                blocks[start_b..span.actual_end].iter().enumerate()
                            {
                                if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                                    return Err(StorageError::Cancelled);
                                }
                                let cnt = entry.rec_count as usize;
                                if cnt == 0 {
                                    continue;
                                }
                                let dst = &mut buf[off..off + cnt];
                                let mut decoded = false;
                                if entry.compressed_len > 0 {
                                    if let Some(rel_start_u64) =
                                        entry.block_offset.checked_sub(span.base_off)
                                    {
                                        if let Ok(rel_start) = usize::try_from(rel_start_u64) {
                                            if let Some(rel_end) = rel_start
                                                .checked_add(entry.compressed_len as usize)
                                            {
                                                if rel_end <= comp_slice.len() {
                                                    decompress_pod_into_slice::<PlayerHandRec>(
                                                        &comp_slice[rel_start..rel_end],
                                                        dst,
                                                        &self.dir,
                                                        "player_hands.zst",
                                                    )?;
                                                    decoded = true;
                                                }
                                            }
                                        }
                                    }
                                }
                                if !decoded {
                                    self.decompress_player_block_into_slice(
                                        start_b + rel_idx,
                                        dst,
                                    )?;
                                }
                                off += cnt;
                            }
                        } else {
                            for b in start_b..span.actual_end {
                                if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                                    return Err(StorageError::Cancelled);
                                }
                                let cnt = blocks[b].rec_count as usize;
                                if cnt == 0 {
                                    continue;
                                }
                                self.decompress_player_block_into_slice(
                                    b,
                                    &mut buf[off..off + cnt],
                                )?;
                                off += cnt;
                            }
                        }
                        start_b = span.actual_end;
                    } else {
                        let fallback_end = (start_b + PLAYER_SUPERCHUNK_BLOCKS).min(n_blocks);
                        for b in start_b..fallback_end {
                            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                                return Err(StorageError::Cancelled);
                            }
                            let cnt = blocks[b].rec_count as usize;
                            if cnt == 0 {
                                continue;
                            }
                            self.decompress_player_block_into_slice(
                                b,
                                &mut buf[off..off + cnt],
                            )?;
                            off += cnt;
                        }
                        start_b = fallback_end;
                    }
                }
                Ok(off)
            }
        }
    }

    /// Reads specific `PlayerHandRec` rows by their positions in `player_hands` (e.g. from
    /// [`SegmentReader::hand_players_index`]), decompressing each referenced 4,096-record player
    /// block at most once into a single reusable buffer (zero permanent cache growth).
    ///
    /// **Ordering & Deduplication Contract (unified across V1, cached V2/V3, and uncached V2/V3):**
    /// - Input `positions` are sorted in ascending order and deduplicated (zero-copy when already
    ///   strictly ascending).
    /// - Returned `PlayerHandRec` rows are therefore deduplicated and ordered by ascending
    ///   `player_hands` position (canonical `(player_id, hand_uid, seat_idx)` order).
    /// - Out-of-bounds positions are silently skipped.
    pub fn read_player_positions_ephemeral(&self, positions: &[u32]) -> Result<Vec<PlayerHandRec>> {
        if positions.is_empty() {
            return Ok(Vec::new());
        }
        let sorted: Cow<'_, [u32]> = if positions.windows(2).all(|w| w[0] < w[1]) {
            Cow::Borrowed(positions)
        } else {
            let mut v = positions.to_vec();
            v.sort_unstable();
            v.dedup();
            Cow::Owned(v)
        };
        let sorted_slice = sorted.as_ref();

        match &self.payload {
            SegmentPayload::V1 {
                player_hands_mmap, ..
            } => {
                let slice: &[PlayerHandRec] = bytemuck::cast_slice(player_hands_mmap.as_bytes());
                let mut out = Vec::with_capacity(sorted_slice.len());
                for &pos in sorted_slice {
                    if let Some(&rec) = slice.get(pos as usize) {
                        out.push(rec);
                    }
                }
                Ok(out)
            }
            SegmentPayload::V2 {
                player_blocks_mmap,
                player_slice_slots,
                all_player_hands_slot,
                ..
            } => {
                if let Some(existing) = all_player_hands_slot.get() {
                    let mut out = Vec::with_capacity(sorted_slice.len());
                    for &pos in sorted_slice {
                        if let Some(&rec) = existing.get(pos as usize) {
                            out.push(rec);
                        }
                    }
                    return Ok(out);
                }
                let blocks: &[PlayerBlockEntry] =
                    bytemuck::cast_slice(player_blocks_mmap.as_bytes());
                let n_blocks = blocks.len();
                let mut out = Vec::with_capacity(sorted_slice.len());
                let mut blk_buf: Vec<PlayerHandRec> = Vec::new();
                let mut i = 0usize;
                while i < sorted_slice.len() {
                    let b = (sorted_slice[i] as usize) / PLAYER_BLOCK_RECS;
                    if b >= n_blocks {
                        break;
                    }
                    let base = b * PLAYER_BLOCK_RECS;
                    let mut j = i + 1;
                    while j < sorted_slice.len()
                        && ((sorted_slice[j] as usize) / PLAYER_BLOCK_RECS) == b
                    {
                        j += 1;
                    }
                    let slice_ref: &[PlayerHandRec] =
                        if let Some(cached) = player_slice_slots.get(b).and_then(|s| s.get()) {
                            cached.as_ref()
                        } else {
                            let n = self.decompress_player_block_into(b, &mut blk_buf)?;
                            &blk_buf[..n]
                        };
                    for &pos in &sorted_slice[i..j] {
                        let rel = (pos as usize) - base;
                        if let Some(&rec) = slice_ref.get(rel) {
                            out.push(rec);
                        }
                    }
                    i = j;
                }
                Ok(out)
            }
        }
    }

    /// Parallel bounded-RAM ephemeral decompression of all `PlayerHandRec` in this single segment
    /// into a caller-reusable buffer `buf` (eliminates repeated 30–60 MB OS VirtualAlloc/VirtualFree
    /// and demand-zero page faults across multi-segment scans!).
    /// Returns the number of valid `PlayerHandRec`s written into `&buf[..len]`.
    pub fn read_all_player_hands_into(&self, buf: &mut Vec<PlayerHandRec>) -> Result<usize> {
        self.read_all_player_hands_into_cancellable(None, buf)
    }

    /// Cancellable variant of [`SegmentReader::read_all_player_hands_into`].
    pub fn read_all_player_hands_into_cancellable(
        &self,
        cancel: Option<&AtomicBool>,
        buf: &mut Vec<PlayerHandRec>,
    ) -> Result<usize> {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err(StorageError::Cancelled);
        }
        match &self.payload {
            SegmentPayload::V1 {
                player_hands_mmap, ..
            } => {
                let slice: &[PlayerHandRec] = bytemuck::cast_slice(player_hands_mmap.as_bytes());
                if buf.len() < slice.len() {
                    buf.resize(slice.len(), PlayerHandRec::zeroed());
                }
                buf[..slice.len()].copy_from_slice(slice);
                Ok(slice.len())
            }
            SegmentPayload::V2 {
                player_blocks_mmap,
                all_player_hands_slot,
                ..
            } => {
                if let Some(existing) = all_player_hands_slot.get() {
                    if buf.len() < existing.len() {
                        buf.resize(existing.len(), PlayerHandRec::zeroed());
                    }
                    buf[..existing.len()].copy_from_slice(existing);
                    return Ok(existing.len());
                }
                let blocks: &[PlayerBlockEntry] =
                    bytemuck::cast_slice(player_blocks_mmap.as_bytes());
                let n_blocks = blocks.len();
                if n_blocks == 0 {
                    return Ok(0);
                }
                let total_len = self.header.n_player_hands as usize;
                let uniform_blocks = blocks.iter().enumerate().all(|(b, e)| {
                    let expected_off = (b * PLAYER_BLOCK_RECS) as u64;
                    let expected_cnt =
                        (total_len.saturating_sub(b * PLAYER_BLOCK_RECS)).min(PLAYER_BLOCK_RECS);
                    e.first_rec_idx == expected_off && (e.rec_count as usize) == expected_cnt
                });
                if uniform_blocks && total_len > 0 {
                    if buf.len() < total_len {
                        buf.resize(total_len, PlayerHandRec::zeroed());
                    }
                    let dst = &mut buf[..total_len];
                    if n_blocks >= 2 {
                        compression_pool().install(|| {
                            dst.par_chunks_mut(PLAYER_BLOCK_RECS)
                                .enumerate()
                                .try_for_each(|(b, chunk)| {
                                    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                                        return Err(StorageError::Cancelled);
                                    }
                                    self.decompress_player_block_into_slice(b, chunk)
                                })
                        })?;
                    } else {
                        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                            return Err(StorageError::Cancelled);
                        }
                        self.decompress_player_block_into_slice(0, dst)?;
                    }
                    return Ok(total_len);
                }
                let parts: Vec<Result<Vec<PlayerHandRec>>> = if n_blocks >= 2 {
                    compression_pool().install(|| {
                        (0..n_blocks)
                            .into_par_iter()
                            .map(|b| {
                                if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                                    return Err(StorageError::Cancelled);
                                }
                                self.decompress_player_block_raw(b)
                            })
                            .collect()
                    })
                } else {
                    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                        return Err(StorageError::Cancelled);
                    }
                    vec![self.decompress_player_block_raw(0)]
                };
                let mut decoded = Vec::with_capacity(parts.len());
                let mut exact_total = 0usize;
                for res in parts {
                    let v = res?;
                    exact_total += v.len();
                    decoded.push(v);
                }
                if buf.len() < exact_total {
                    buf.resize(exact_total, PlayerHandRec::zeroed());
                }
                let mut off = 0usize;
                for p in decoded {
                    buf[off..off + p.len()].copy_from_slice(&p);
                    off += p.len();
                }
                Ok(exact_total)
            }
        }
    }

    /// Parallel bounded-RAM ephemeral decompression of all `PlayerHandRec` in this single segment
    /// (~24 MB per 50k-hand segment, dropped immediately when the segment scan finishes).
    pub fn read_all_player_hands_ephemeral(&self) -> Result<Vec<PlayerHandRec>> {
        let mut out = Vec::new();
        let len = self.read_all_player_hands_into(&mut out)?;
        out.truncate(len);
        Ok(out)
    }

    /// Streaming zero-allocation sequential block iteration over all `PlayerHandRec` in this segment
    /// using one reusable 4,096-record buffer (~400 KB). Ideal when the caller parallelizes across
    /// segments on `stats_pool()`: flat O(1) RAM per thread even on 500M-hand databases!
    pub fn for_each_player_block_into<F>(
        &self,
        blk_buf: &mut Vec<PlayerHandRec>,
        f: F,
    ) -> Result<()>
    where
        F: FnMut(&[PlayerHandRec]),
    {
        self.for_each_player_block_into_cancellable(None, blk_buf, f)
    }

    /// Cancellable variant of [`SegmentReader::for_each_player_block_into`].
    pub fn for_each_player_block_into_cancellable<F>(
        &self,
        cancel: Option<&AtomicBool>,
        blk_buf: &mut Vec<PlayerHandRec>,
        mut f: F,
    ) -> Result<()>
    where
        F: FnMut(&[PlayerHandRec]),
    {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err(StorageError::Cancelled);
        }
        match &self.payload {
            SegmentPayload::V1 {
                player_hands_mmap, ..
            } => {
                let slice: &[PlayerHandRec] = bytemuck::cast_slice(player_hands_mmap.as_bytes());
                for chunk in slice.chunks(PLAYER_BLOCK_RECS) {
                    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                        return Err(StorageError::Cancelled);
                    }
                    f(chunk);
                }
                Ok(())
            }
            SegmentPayload::V2 {
                player_blocks_mmap,
                all_player_hands_slot,
                ..
            } => {
                if let Some(existing) = all_player_hands_slot.get() {
                    for chunk in existing.chunks(PLAYER_BLOCK_RECS) {
                        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                            return Err(StorageError::Cancelled);
                        }
                        f(chunk);
                    }
                    return Ok(());
                }
                let blocks: &[PlayerBlockEntry] =
                    bytemuck::cast_slice(player_blocks_mmap.as_bytes());
                for b in 0..blocks.len() {
                    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                        return Err(StorageError::Cancelled);
                    }
                    let len = self.decompress_player_block_into(b, blk_buf)?;
                    f(&blk_buf[..len]);
                }
                Ok(())
            }
        }
    }

    /// Bulk-read streaming iteration over all `PlayerHandRec` blocks in this segment.
    /// Reads up to 64 contiguous compressed `player_hands.zst` blocks (`<= 32 MiB`) per single OS
    /// positional read into reusable `comp_buf`, cutting Windows `seek_read` syscalls while
    /// avoiding `compression_pool` contention when callers already parallelize across segments.
    pub fn for_each_player_block_bulk_cancellable<F>(
        &self,
        cancel: Option<&AtomicBool>,
        blk_buf: &mut Vec<PlayerHandRec>,
        comp_buf: &mut Vec<u8>,
        mut f: F,
    ) -> Result<()>
    where
        F: FnMut(&[PlayerHandRec]),
    {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err(StorageError::Cancelled);
        }
        match &self.payload {
            SegmentPayload::V1 { .. } => {
                self.for_each_player_block_into_cancellable(cancel, blk_buf, f)
            }
            SegmentPayload::V2 {
                player_hands_zst_file,
                player_hands_zst_len,
                player_blocks_mmap,
                all_player_hands_slot,
                ..
            } => {
                if let Some(existing) = all_player_hands_slot.get() {
                    for chunk in existing.chunks(PLAYER_BLOCK_RECS) {
                        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                            return Err(StorageError::Cancelled);
                        }
                        f(chunk);
                    }
                    return Ok(());
                }
                let blocks: &[PlayerBlockEntry] =
                    bytemuck::cast_slice(player_blocks_mmap.as_bytes());
                let mut start_b = 0usize;
                while start_b < blocks.len() {
                    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                        return Err(StorageError::Cancelled);
                    }
                    let span_opt = plan_superchunk_span(
                        blocks,
                        start_b,
                        PLAYER_SUPERCHUNK_BLOCKS,
                        *player_hands_zst_len,
                        PLAYER_SUPERCHUNK_MAX_BYTES,
                        &self.dir,
                        "player_hands.zst",
                        |e| (e.block_offset, e.compressed_len),
                    )?;
                    if let Some(span) = span_opt {
                        if span.total_bytes > 0 {
                            if comp_buf.len() < span.total_bytes {
                                comp_buf.resize(span.total_bytes, 0);
                            }
                            read_file_exact_at(
                                player_hands_zst_file,
                                span.base_off,
                                &mut comp_buf[..span.total_bytes],
                                &self.dir,
                                "player_hands.zst",
                            )?;
                            let comp_slice = &comp_buf[..span.total_bytes];
                            for (rel_idx, entry) in blocks[start_b..span.actual_end].iter().enumerate() {
                                if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                                    return Err(StorageError::Cancelled);
                                }
                                if entry.rec_count == 0 {
                                    continue;
                                }
                                let b_idx = start_b + rel_idx;
                                let mut decoded_len: Option<usize> = None;
                                if entry.compressed_len > 0 {
                                    if let Some(rel_start_u64) =
                                        entry.block_offset.checked_sub(span.base_off)
                                    {
                                        if let Ok(rel_start) = usize::try_from(rel_start_u64) {
                                            if let Some(rel_end) =
                                                rel_start.checked_add(entry.compressed_len as usize)
                                            {
                                                if rel_end <= comp_slice.len() {
                                                    let n = decompress_pod_block_into::<PlayerHandRec>(
                                                        &comp_slice[rel_start..rel_end],
                                                        entry.rec_count as usize,
                                                        &self.dir,
                                                        "player_hands.zst",
                                                        blk_buf,
                                                    )?;
                                                    decoded_len = Some(n);
                                                }
                                            }
                                        }
                                    }
                                }
                                let len = match decoded_len {
                                    Some(n) => n,
                                    None => self.decompress_player_block_into(b_idx, blk_buf)?,
                                };
                                f(&blk_buf[..len]);
                            }
                        } else {
                            for b in start_b..span.actual_end {
                                if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                                    return Err(StorageError::Cancelled);
                                }
                                if blocks[b].rec_count == 0 {
                                    continue;
                                }
                                let len = self.decompress_player_block_into(b, blk_buf)?;
                                f(&blk_buf[..len]);
                            }
                        }
                        start_b = span.actual_end;
                    } else {
                        let fallback_end = (start_b + PLAYER_SUPERCHUNK_BLOCKS).min(blocks.len());
                        for b in start_b..fallback_end {
                            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                                return Err(StorageError::Cancelled);
                            }
                            if blocks[b].rec_count == 0 {
                                continue;
                            }
                            let len = self.decompress_player_block_into(b, blk_buf)?;
                            f(&blk_buf[..len]);
                        }
                        start_b = fallback_end;
                    }
                }
                Ok(())
            }
        }
    }

    /// Streaming zero-copy-to-Vec sequential block iteration over all `PlayerHandRec` in this segment.
    /// Ideal when the caller already parallelizes across segments: avoids nested `compression_pool`
    /// contention and eliminates the ~58 MB per-segment contiguous `Vec` allocation/copy.
    pub fn for_each_player_block_serial<F>(&self, f: F) -> Result<()>
    where
        F: FnMut(&[PlayerHandRec]),
    {
        self.for_each_player_block_serial_cancellable(None, f)
    }

    /// Cancellable variant of [`SegmentReader::for_each_player_block_serial`].
    pub fn for_each_player_block_serial_cancellable<F>(
        &self,
        cancel: Option<&AtomicBool>,
        f: F,
    ) -> Result<()>
    where
        F: FnMut(&[PlayerHandRec]),
    {
        with_player_blk_buf(|blk_buf| {
            self.for_each_player_block_into_cancellable(cancel, blk_buf, f)
        })
    }

    #[inline]
    pub fn version(&self) -> u32 {
        self.header.version
    }

    #[inline]
    pub fn has_raw_text(&self) -> bool {
        self.has_raw_text
    }

    #[inline]
    pub fn header(&self) -> &SegmentHeader {
        &self.header
    }

    #[inline]
    pub fn hands(&self) -> &[HandRec] {
        bytemuck::cast_slice(self.hands_mmap.as_bytes())
    }

    #[inline]
    pub fn hand(&self, local_idx: u32) -> Option<&HandRec> {
        self.hands().get(local_idx as usize)
    }

    #[inline]
    pub fn player_csr(&self) -> &[PlayerCsrEntry] {
        bytemuck::cast_slice(self.player_csr_mmap.as_bytes())
    }

    /// O(1) Bloom pruning + O(log P) binary search on `player_csr.idx` with zero decompression.
    #[inline]
    pub fn player_csr_entry(&self, player_id: u64) -> Option<PlayerCsrEntry> {
        if !self.header.bloom_may_contain(player_id) {
            return None;
        }
        let csr = self.player_csr();
        let idx = csr.binary_search_by_key(&player_id, |e| e.player_id).ok()?;
        Some(csr[idx])
    }

    #[inline]
    pub fn raw_index(&self) -> &[RawIndexEntry] {
        if !self.has_raw_text {
            return &[];
        }
        if let Some(mm) = self.raw_index_mmap.get() {
            return bytemuck::cast_slice(mm.as_bytes());
        }
        let p = self.dir.join("raw_index.bin");
        let expected = (self.header.n_hands as usize) * std::mem::size_of::<RawIndexEntry>();
        match MmapFile::open(&p) {
            Ok(m) if m.as_bytes().len() == expected => {
                let _ = self.raw_index_mmap.set(m);
                self.raw_index_mmap
                    .get()
                    .map(|mm| bytemuck::cast_slice(mm.as_bytes()))
                    .unwrap_or(&[])
            }
            _ => &[],
        }
    }

    fn raw_index_checked(&self) -> Result<&[RawIndexEntry]> {
        if !self.has_raw_text {
            return Ok(&[]);
        }
        if let Some(mm) = self.raw_index_mmap.get() {
            return Ok(bytemuck::cast_slice(mm.as_bytes()));
        }
        let p = self.dir.join("raw_index.bin");
        let mm = MmapFile::open(&p)?;
        validate_pod_mmap::<RawIndexEntry>(&p, &mm, self.header.n_hands as usize)?;
        let _ = self.raw_index_mmap.set(mm);
        Ok(bytemuck::cast_slice(
            self.raw_index_mmap.get().unwrap().as_bytes(),
        ))
    }

    /// Ephemeral zero-cache streaming scan over raw hand texts in this segment for hands matching
    /// `want_hand(local_idx)`. Skips decompressing any 1,024-hand raw block with zero matching hands
    /// and drops temporary mmaps immediately on return (zero permanent VA growth).
    pub(crate) fn scan_raw_texts_ephemeral<P, F>(
        &self,
        mut want_hand: P,
        mut on_hand: F,
    ) -> Result<()>
    where
        P: FnMut(u32) -> bool,
        F: FnMut(u32, &str),
    {
        if !self.has_raw_text || self.header.n_hands == 0 {
            return Ok(());
        }
        let idx_path = self.dir.join("raw_index.bin");
        let blocks_path = self.dir.join("raw_blocks.zst");
        let idx_mm = MmapFile::open(&idx_path)?;
        validate_pod_mmap::<RawIndexEntry>(&idx_path, &idx_mm, self.header.n_hands as usize)?;
        let blocks_file = File::open(&blocks_path)?;
        let blocks_len = blocks_file.metadata()?.len();

        let index: &[RawIndexEntry] = bytemuck::cast_slice(idx_mm.as_bytes());
        let n = index.len();
        let mut i = 0usize;
        let mut wanted_in_block: Vec<usize> = Vec::with_capacity(RAW_BLOCK_HANDS);
        while i < n {
            let blk_off = index[i].block_offset;
            let blk_comp = index[i].block_compressed_len;
            let blk_uncomp = index[i].block_uncompressed_len;
            let mut j = i;
            wanted_in_block.clear();
            while j < n
                && index[j].block_offset == blk_off
                && index[j].block_compressed_len == blk_comp
                && index[j].block_uncompressed_len == blk_uncomp
            {
                if index[j].raw_len > 0 && want_hand(j as u32) {
                    wanted_in_block.push(j);
                }
                j += 1;
            }
            if !wanted_in_block.is_empty() && blk_uncomp > 0 {
                let decompressed = decompress_block_from_file(
                    &blocks_file,
                    blocks_len,
                    blk_off,
                    blk_comp,
                    blk_uncomp as usize,
                    &self.dir,
                    "raw_blocks.zst",
                )?;
                for &h_idx in &wanted_in_block {
                    let e = &index[h_idx];
                    let s = e.in_block_offset as usize;
                    let t = s.saturating_add(e.raw_len as usize);
                    if t <= decompressed.len() {
                        match std::str::from_utf8(&decompressed[s..t]) {
                            Ok(txt) => on_hand(h_idx as u32, txt),
                            Err(_) => {
                                let lossy = String::from_utf8_lossy(&decompressed[s..t]);
                                on_hand(h_idx as u32, &lossy);
                            }
                        }
                    }
                }
            }
            i = j;
        }
        Ok(())
    }

    /// Release any lazily materialized v2 slice, LRU caches, and lazy auxiliary mmaps to reclaim heap RAM and kernel VA.
    pub fn release_slice_caches(&mut self) {
        let _ = self.raw_blocks_file.take();
        let _ = self.raw_index_mmap.take();
        let _ = self.hand_players_mmap.take();
        let _ = self.tournament_hashes_mmap.take();
        let _ = self.has_tournament_hashes_cache.take();
        let _ = self.room_hand_ids_mmap.take();
        let _ = self.has_room_hand_ids_cache.take();
        let _ = self.hand_seats_hot_mmap.take();
        self.hand_seats_hot_missing.store(false, Ordering::Relaxed);
        if let Ok(mut sm) = self.cached_sidecar_mmaps.write() {
            sm.clear();
        }
        if let Ok(mut rc) = self.raw_cache.lock() {
            rc.clear();
        }
        if let SegmentPayload::V2 {
            event_lru,
            player_lru,
            event_slice_slots,
            player_slice_slots,
            player_span_slots,
            all_events_slot,
            all_player_hands_slot,
            ..
        } = &mut self.payload
        {
            if let Ok(mut lru) = event_lru.lock() {
                lru.clear();
            }
            if let Ok(mut lru) = player_lru.lock() {
                lru.clear();
            }
            for s in event_slice_slots.iter_mut() {
                let _ = s.take();
            }
            for s in player_slice_slots.iter_mut() {
                let _ = s.take();
            }
            for s in player_span_slots.iter_mut() {
                let _ = s.take();
            }
            let _ = all_events_slot.take();
            let _ = all_player_hands_slot.take();
        }
    }

    /// Full slice of all `EventV2Rec` in this segment.
    /// On v1 this is a zero-copy `mmap` slice; on v2 it lazily decompresses all event blocks once.
    /// Prefer [`SegmentReader::hand_events`] or [`SegmentReader::with_hand_events`] for single-hand access.
    #[inline]
    pub fn events(&self) -> &[EventV2Rec] {
        match &self.payload {
            SegmentPayload::V1 { events_mmap, .. } => bytemuck::cast_slice(events_mmap.as_bytes()),
            SegmentPayload::V2 {
                all_events_slot,
                event_blocks_mmap,
                ..
            } => all_events_slot.get_or_init(|| {
                let blocks: &[EventBlockEntry] = bytemuck::cast_slice(event_blocks_mmap.as_bytes());
                let mut all = Vec::with_capacity(self.header.n_events as usize);
                for b in 0..blocks.len() {
                    if let Ok(blk) = self.decompress_event_block_raw(b) {
                        all.extend_from_slice(&blk);
                    }
                }
                all.into_boxed_slice()
            }),
        }
    }

    /// Return the slice of `EventV2Rec` belonging to `hand`.
    /// On v1: zero-copy `mmap` slice.
    /// On v2: lock-free lazy per-block (256-hand) decompression — only the single block containing `hand` is decompressed.
    #[inline]
    pub fn hand_events(&self, hand: &HandRec) -> &[EventV2Rec] {
        if hand.event_count == 0 {
            return &[];
        }
        match &self.payload {
            SegmentPayload::V1 { events_mmap, .. } => {
                let all: &[EventV2Rec] = bytemuck::cast_slice(events_mmap.as_bytes());
                let start = hand.event_offset as usize;
                let end = start.saturating_add(hand.event_count as usize);
                if end <= all.len() {
                    &all[start..end]
                } else {
                    &[]
                }
            }
            SegmentPayload::V2 {
                event_blocks_mmap,
                event_slice_slots,
                ..
            } => {
                let blocks: &[EventBlockEntry] = bytemuck::cast_slice(event_blocks_mmap.as_bytes());
                let Some((block_idx, rel_start, rel_end)) =
                    locate_event_block(blocks, hand, self.event_block_hands)
                else {
                    return &[];
                };
                let block_arc = event_slice_slots[block_idx]
                    .get_or_init(|| self.load_event_block_cached(block_idx).unwrap_or_else(|_| Arc::from(Vec::new())));
                if rel_end <= block_arc.len() {
                    &block_arc[rel_start..rel_end]
                } else {
                    &[]
                }
            }
        }
    }

    /// Bounded-RAM callback access to `hand`'s events using the 16-slot LRU block cache on v2
    /// (does not grow per-block `OnceLock` memory; ideal for streaming full-DB scans and compaction).
    #[inline]
    pub fn with_hand_events<R, F>(&self, hand: &HandRec, f: F) -> R
    where
        F: FnOnce(&[EventV2Rec]) -> R,
    {
        if hand.event_count == 0 {
            return f(&[]);
        }
        match &self.payload {
            SegmentPayload::V1 { .. } => f(self.hand_events(hand)),
            SegmentPayload::V2 {
                event_blocks_mmap,
                event_slice_slots,
                ..
            } => {
                let blocks: &[EventBlockEntry] = bytemuck::cast_slice(event_blocks_mmap.as_bytes());
                let Some((block_idx, rel_start, rel_end)) =
                    locate_event_block(blocks, hand, self.event_block_hands)
                else {
                    return f(&[]);
                };
                if let Some(existing) = event_slice_slots[block_idx].get() {
                    return if rel_end <= existing.len() {
                        f(&existing[rel_start..rel_end])
                    } else {
                        f(&[])
                    };
                }
                match self.load_event_block_cached(block_idx) {
                    Ok(block_arc) if rel_end <= block_arc.len() => f(&block_arc[rel_start..rel_end]),
                    _ => f(&[]),
                }
            }
        }
    }

    /// Fallible zero-allocation callback access to `hand`'s events using the 16-slot LRU block cache on v2.
    /// Aborts with `StorageError::Corrupt` if any event block/index entry is missing or count-mismatched.
    #[inline]
    pub fn try_with_hand_events<R, F>(&self, hand: &HandRec, f: F) -> Result<R>
    where
        F: FnOnce(&[EventV2Rec]) -> R,
    {
        if hand.event_count == 0 {
            return Ok(f(&[]));
        }
        match &self.payload {
            SegmentPayload::V1 { events_mmap, .. } => {
                let all: &[EventV2Rec] = bytemuck::cast_slice(events_mmap.as_bytes());
                let start = hand.event_offset as usize;
                let end = start.checked_add(hand.event_count as usize).ok_or_else(|| {
                    StorageError::Corrupt {
                        path: self.dir.join("events.bin"),
                        detail: format!("hand {} event range overflow", hand.hand_uid),
                    }
                })?;
                let slice = all.get(start..end).ok_or_else(|| StorageError::Corrupt {
                    path: self.dir.join("events.bin"),
                    detail: format!(
                        "hand {} expects events [{}..{}), segment has {}",
                        hand.hand_uid,
                        start,
                        end,
                        all.len()
                    ),
                })?;
                Ok(f(slice))
            }
            SegmentPayload::V2 {
                event_blocks_mmap,
                event_slice_slots,
                ..
            } => {
                let blocks: &[EventBlockEntry] = bytemuck::cast_slice(event_blocks_mmap.as_bytes());
                let (block_idx, rel_start, rel_end) =
                    locate_event_block(blocks, hand, self.event_block_hands).ok_or_else(|| {
                        StorageError::Corrupt {
                            path: self.dir.join("event_blocks.idx"),
                            detail: format!(
                                "hand {} expects {} events but is missing from event block index",
                                hand.hand_uid, hand.event_count
                            ),
                        }
                    })?;
                let expected = hand.event_count as usize;
                if let Some(existing) = event_slice_slots[block_idx].get() {
                    let slice = existing
                        .get(rel_start..rel_end)
                        .filter(|s| s.len() == expected)
                        .ok_or_else(|| StorageError::Corrupt {
                            path: self.dir.join("events.zst"),
                            detail: format!(
                                "hand {} expects {} events, block slice truncated ({})",
                                hand.hand_uid,
                                expected,
                                existing.len()
                            ),
                        })?;
                    return Ok(f(slice));
                }
                let block_arc = self.load_event_block_cached(block_idx)?;
                let slice = block_arc
                    .get(rel_start..rel_end)
                    .filter(|s| s.len() == expected)
                    .ok_or_else(|| StorageError::Corrupt {
                        path: self.dir.join("events.zst"),
                        detail: format!(
                            "hand {} expects {} events, decompressed block has {}",
                            hand.hand_uid,
                            expected,
                            block_arc.len()
                        ),
                    })?;
                Ok(f(slice))
            }
        }
    }

    /// Fallible bounded-RAM read of `hand`'s events via the 16-slot LRU block cache.
    pub fn read_hand_events(&self, hand: &HandRec) -> Result<Vec<EventV2Rec>> {
        if hand.event_count == 0 {
            return Ok(Vec::new());
        }
        match &self.payload {
            SegmentPayload::V1 { .. } => Ok(self.hand_events(hand).to_vec()),
            SegmentPayload::V2 {
                event_blocks_mmap,
                event_slice_slots,
                ..
            } => {
                let blocks: &[EventBlockEntry] = bytemuck::cast_slice(event_blocks_mmap.as_bytes());
                let Some((block_idx, rel_start, rel_end)) =
                    locate_event_block(blocks, hand, self.event_block_hands)
                else {
                    return Ok(Vec::new());
                };
                if let Some(existing) = event_slice_slots[block_idx].get() {
                    return Ok(existing.get(rel_start..rel_end).unwrap_or(&[]).to_vec());
                }
                let block_arc = self.load_event_block_cached(block_idx)?;
                Ok(block_arc.get(rel_start..rel_end).unwrap_or(&[]).to_vec())
            }
        }
    }

    /// Full slice of all `PlayerHandRec` in this segment (sorted by `player_id`).
    /// On v1: zero-copy `mmap` slice.
    /// On v2: lazily decompresses all player blocks once on demand.
    #[inline]
    pub fn player_hands(&self) -> &[PlayerHandRec] {
        match &self.payload {
            SegmentPayload::V1 {
                player_hands_mmap, ..
            } => bytemuck::cast_slice(player_hands_mmap.as_bytes()),
            SegmentPayload::V2 {
                all_player_hands_slot,
                player_blocks_mmap,
                ..
            } => all_player_hands_slot.get_or_init(|| {
                let blocks: &[PlayerBlockEntry] =
                    bytemuck::cast_slice(player_blocks_mmap.as_bytes());
                let mut all = Vec::with_capacity(self.header.n_player_hands as usize);
                for b in 0..blocks.len() {
                    if let Ok(blk) = self.decompress_player_block_raw(b) {
                        all.extend_from_slice(&blk);
                    }
                }
                all.into_boxed_slice()
            }),
        }
    }

    /// O(1) Bloom pruning + O(log P) binary search on `player_csr.idx` returning slice of `PlayerHandRec`.
    /// On v1: zero-copy `mmap` slice.
    /// On v2: decompresses ONLY the 4,096-record block(s) belonging to `player_id` (zero full-segment decompression).
    #[inline]
    pub fn player_hands_slice(&self, player_id: u64) -> &[PlayerHandRec] {
        let Some(entry) = self.player_csr_entry(player_id) else {
            return &[];
        };
        let count = entry.count as usize;
        if count == 0 {
            return &[];
        }
        let start = entry.offset as usize;
        let end = start.saturating_add(count);

        match &self.payload {
            SegmentPayload::V1 {
                player_hands_mmap, ..
            } => {
                let all: &[PlayerHandRec] = bytemuck::cast_slice(player_hands_mmap.as_bytes());
                if end <= all.len() {
                    &all[start..end]
                } else {
                    &[]
                }
            }
            SegmentPayload::V2 {
                player_slice_slots,
                player_span_slots,
                ..
            } => {
                if end > self.header.n_player_hands as usize {
                    return &[];
                }
                let first_block = start / PLAYER_BLOCK_RECS;
                let last_block = (end - 1) / PLAYER_BLOCK_RECS;
                if first_block >= player_slice_slots.len() || last_block >= player_slice_slots.len()
                {
                    return &[];
                }
                if first_block == last_block {
                    let blk = player_slice_slots[first_block].get_or_init(|| {
                        self.load_player_block_cached(first_block)
                            .unwrap_or_else(|_| Arc::from(Vec::new()))
                    });
                    let rel_start = start % PLAYER_BLOCK_RECS;
                    let rel_end = rel_start + count;
                    if rel_end <= blk.len() {
                        &blk[rel_start..rel_end]
                    } else {
                        &[]
                    }
                } else {
                    // Mathematical invariant: player_hands is sorted by player_id, so at most ONE player
                    // starts in `first_block` and crosses past the end of `first_block`!
                    let span = player_span_slots[first_block].get_or_init(|| {
                        self.read_player_range_boxed(start, count)
                    });
                    &**span
                }
            }
        }
    }

    /// Ephemeral zero-cache read of all `PlayerHandRec` for `player_id` in this segment.
    /// Uses O(1) Bloom pruning + O(log P) CSR binary search and decompresses ONLY the 1..N blocks
    /// touching `player_id`, without mutating any `OnceLock` or LRU cache (lock-free, 0 permanent RAM).
    pub fn read_player_hands_ephemeral(&self, player_id: u64) -> Result<Vec<PlayerHandRec>> {
        let Some(entry) = self.player_csr_entry(player_id) else {
            return Ok(Vec::new());
        };
        let count = entry.count as usize;
        if count == 0 {
            return Ok(Vec::new());
        }
        let start = entry.offset as usize;
        let end = start.saturating_add(count);

        match &self.payload {
            SegmentPayload::V1 {
                player_hands_mmap, ..
            } => {
                let all: &[PlayerHandRec] = bytemuck::cast_slice(player_hands_mmap.as_bytes());
                if end <= all.len() {
                    Ok(all[start..end].to_vec())
                } else {
                    Ok(Vec::new())
                }
            }
            SegmentPayload::V2 {
                player_slice_slots, ..
            } => {
                if end > self.header.n_player_hands as usize {
                    return Ok(Vec::new());
                }
                let first_block = start / PLAYER_BLOCK_RECS;
                let last_block = (end - 1) / PLAYER_BLOCK_RECS;
                let mut out = Vec::with_capacity(count);
                let mut blk_buf: Vec<PlayerHandRec> = Vec::new();
                for b in first_block..=last_block {
                    let blk_start = b * PLAYER_BLOCK_RECS;
                    let take_from = start.saturating_sub(blk_start);
                    let take_to = (end - blk_start).min(PLAYER_BLOCK_RECS);
                    if let Some(existing) = player_slice_slots.get(b).and_then(|s| s.get()) {
                        let clamped_to = take_to.min(existing.len());
                        if take_from < clamped_to {
                            out.extend_from_slice(&existing[take_from..clamped_to]);
                        }
                    } else {
                        let n = self.decompress_player_block_into(b, &mut blk_buf)?;
                        let clamped_to = take_to.min(n);
                        if take_from < clamped_to {
                            out.extend_from_slice(&blk_buf[take_from..clamped_to]);
                        }
                    }
                }
                Ok(out)
            }
        }
    }

    /// Batch ephemeral read of `PlayerHandRec` for multiple `(player_id, min_ts, max_ts)` alias/cohort
    /// members in this segment, decompressing each 4,096-record `player_hands.zst` block AT MOST ONCE!
    /// Eliminates 20–300× redundant Zstd block decompressions when querying large aliases (100–10,000+ players).
    ///
    /// - `req_pf_flags`: fast pre-filter checked inline before calling `accept`.
    /// - `parallel_blocks`: when `true` and >= 4 distinct compressed player blocks are touched,
    ///   decompresses blocks in parallel across `compression_pool()`. Pass `false` when the caller
    ///   is already parallelizing across segments on `stats_pool()`.
    /// - `accept(&rec, min_ts, max_ts)`: caller filter (tombstones, timestamp window, hand filter, etc.).
    pub fn read_multi_player_hands_ephemeral<F>(
        &self,
        members: &[(u64, Option<i64>, Option<i64>)],
        req_pf_flags: u64,
        parallel_blocks: bool,
        accept: F,
    ) -> Result<Vec<PlayerHandRec>>
    where
        F: Fn(&PlayerHandRec, Option<i64>, Option<i64>) -> bool + Sync,
    {
        self.read_multi_player_hands_ephemeral_cancellable(
            members,
            req_pf_flags,
            parallel_blocks,
            None,
            accept,
        )
    }

    /// Cancellable variant of [`SegmentReader::read_multi_player_hands_ephemeral`].
    pub fn read_multi_player_hands_ephemeral_cancellable<F>(
        &self,
        members: &[(u64, Option<i64>, Option<i64>)],
        req_pf_flags: u64,
        parallel_blocks: bool,
        cancel: Option<&AtomicBool>,
        accept: F,
    ) -> Result<Vec<PlayerHandRec>>
    where
        F: Fn(&PlayerHandRec, Option<i64>, Option<i64>) -> bool + Sync,
    {
        if members.is_empty() {
            return Ok(Vec::new());
        }
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err(StorageError::Cancelled);
        }
        let n_ph = self.header.n_player_hands as usize;
        let mut ranges: Vec<(usize, usize, Option<i64>, Option<i64>)> =
            Vec::with_capacity(members.len());
        let mut est_total = 0usize;
        for &(pid, min_ts, max_ts) in members {
            let Some(entry) = self.player_csr_entry(pid) else {
                continue;
            };
            let count = entry.count as usize;
            if count == 0 {
                continue;
            }
            let start = entry.offset as usize;
            let end = start.saturating_add(count);
            if end <= n_ph {
                ranges.push((start, end, min_ts, max_ts));
                est_total = est_total.saturating_add(count);
            }
        }
        if ranges.is_empty() {
            return Ok(Vec::new());
        }

        match &self.payload {
            SegmentPayload::V1 {
                player_hands_mmap, ..
            } => {
                let all: &[PlayerHandRec] = bytemuck::cast_slice(player_hands_mmap.as_bytes());
                let mut out = Vec::with_capacity(if req_pf_flags == 0 { est_total } else { (est_total / 4).max(64) });
                for (start, end, min_ts, max_ts) in ranges {
                    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                        return Err(StorageError::Cancelled);
                    }
                    for &rec in &all[start..end] {
                        if (rec.preflop_flags & req_pf_flags) == req_pf_flags
                            && accept(&rec, min_ts, max_ts)
                        {
                            out.push(rec);
                        }
                    }
                }
                Ok(out)
            }
            SegmentPayload::V2 {
                player_slice_slots,
                all_player_hands_slot,
                ..
            } => {
                if let Some(all) = all_player_hands_slot.get() {
                    let mut out = Vec::with_capacity(if req_pf_flags == 0 { est_total } else { (est_total / 4).max(64) });
                    for (start, end, min_ts, max_ts) in ranges {
                        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                            return Err(StorageError::Cancelled);
                        }
                        for &rec in &all[start..end] {
                            if (rec.preflop_flags & req_pf_flags) == req_pf_flags
                                && accept(&rec, min_ts, max_ts)
                            {
                                out.push(rec);
                            }
                        }
                    }
                    return Ok(out);
                }

                // Split CSR ranges into per-block `(block_idx, rel_start, rel_end, min_ts, max_ts)` slices
                let mut slices: Vec<(usize, u16, u16, Option<i64>, Option<i64>)> =
                    Vec::with_capacity(ranges.len() + 16);
                for (start, end, min_ts, max_ts) in ranges {
                    let first_b = start / PLAYER_BLOCK_RECS;
                    let last_b = (end - 1) / PLAYER_BLOCK_RECS;
                    for b in first_b..=last_b {
                        let blk_start = b * PLAYER_BLOCK_RECS;
                        let take_from = start.saturating_sub(blk_start) as u16;
                        let take_to = (end - blk_start).min(PLAYER_BLOCK_RECS) as u16;
                        if take_from < take_to {
                            slices.push((b, take_from, take_to, min_ts, max_ts));
                        }
                    }
                }
                if slices.is_empty() {
                    return Ok(Vec::new());
                }
                slices.sort_unstable_by_key(|s| (s.0, s.1));

                // Group contiguous slices sharing the same `block_idx`
                let mut groups: Vec<(usize, usize, usize)> = Vec::new();
                let mut g_start = 0usize;
                while g_start < slices.len() {
                    let b = slices[g_start].0;
                    let mut g_end = g_start + 1;
                    while g_end < slices.len() && slices[g_end].0 == b {
                        g_end += 1;
                    }
                    groups.push((b, g_start, g_end));
                    g_start = g_end;
                }

                if parallel_blocks && groups.len() >= 4 {
                    let parts: Vec<Result<Vec<PlayerHandRec>>> = compression_pool().install(|| {
                        groups
                            .par_iter()
                            .map(|&(b, gs, ge)| -> Result<Vec<PlayerHandRec>> {
                                if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                                    return Err(StorageError::Cancelled);
                                }
                                with_player_blk_buf(|blk_buf| {
                                    let mut local = Vec::new();
                                    let slice_ref: &[PlayerHandRec] = if let Some(existing) =
                                        player_slice_slots.get(b).and_then(|s| s.get())
                                    {
                                        existing
                                    } else {
                                        let n = self.decompress_player_block_into(b, blk_buf)?;
                                        &blk_buf[..n]
                                    };
                                    for &(_, from, to, min_ts, max_ts) in &slices[gs..ge] {
                                        let clamped_to = (to as usize).min(slice_ref.len());
                                        let f = from as usize;
                                        if f < clamped_to {
                                            for &rec in &slice_ref[f..clamped_to] {
                                                if (rec.preflop_flags & req_pf_flags) == req_pf_flags
                                                    && accept(&rec, min_ts, max_ts)
                                                {
                                                    local.push(rec);
                                                }
                                            }
                                        }
                                    }
                                    Ok(local)
                                })
                            })
                            .collect()
                    });
                    let mut total_len = 0usize;
                    let mut decoded = Vec::with_capacity(parts.len());
                    for p in parts {
                        let v = p?;
                        total_len += v.len();
                        decoded.push(v);
                    }
                    let mut out = Vec::with_capacity(total_len);
                    for v in decoded {
                        out.extend_from_slice(&v);
                    }
                    Ok(out)
                } else {
                    let mut out = Vec::with_capacity(if req_pf_flags == 0 {
                        est_total
                    } else {
                        (est_total / 4).max(64)
                    });
                    with_player_blk_buf(|blk_buf| {
                        for (b, gs, ge) in groups {
                            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                                return Err(StorageError::Cancelled);
                            }
                            let slice_ref: &[PlayerHandRec] = if let Some(existing) =
                                player_slice_slots.get(b).and_then(|s| s.get())
                            {
                                existing
                            } else {
                                let n = self.decompress_player_block_into(b, blk_buf)?;
                                &blk_buf[..n]
                            };
                            for &(_, from, to, min_ts, max_ts) in &slices[gs..ge] {
                                let clamped_to = (to as usize).min(slice_ref.len());
                                let f = from as usize;
                                if f < clamped_to {
                                    for &rec in &slice_ref[f..clamped_to] {
                                        if (rec.preflop_flags & req_pf_flags) == req_pf_flags
                                            && accept(&rec, min_ts, max_ts)
                                        {
                                            out.push(rec);
                                        }
                                    }
                                }
                            }
                        }
                        Ok(out)
                    })
                }
            }
        }
    }

    /// Block index (`0..event_block_count()`) containing `hand_local_idx` (`256` on v2, `64` on v3).
    #[inline]
    pub fn event_block_for_hand_idx(&self, hand_local_idx: u32) -> usize {
        (hand_local_idx as usize) / self.event_block_hands.max(1)
    }

    /// Bounded-RAM streaming callback over all `PlayerHandRec` for `player_id` in this segment
    /// using the 16-slot LRU block cache on v2.
    pub fn for_each_player_hand_rec<F>(&self, player_id: u64, mut f: F)
    where
        F: FnMut(PlayerHandRec),
    {
        let Some(entry) = self.player_csr_entry(player_id) else {
            return;
        };
        let count = entry.count as usize;
        if count == 0 {
            return;
        }
        let start = entry.offset as usize;
        let end = start.saturating_add(count);

        match &self.payload {
            SegmentPayload::V1 { .. } => {
                for &rec in self.player_hands_slice(player_id) {
                    f(rec);
                }
            }
            SegmentPayload::V2 {
                player_slice_slots,
                player_span_slots,
                ..
            } => {
                if end > self.header.n_player_hands as usize {
                    return;
                }
                let first_block = start / PLAYER_BLOCK_RECS;
                let last_block = (end - 1) / PLAYER_BLOCK_RECS;
                if first_block < last_block {
                    if let Some(span) = player_span_slots.get(first_block).and_then(|s| s.get()) {
                        for &rec in span.iter() {
                            f(rec);
                        }
                        return;
                    }
                }
                for b in first_block..=last_block {
                    let blk_start = b * PLAYER_BLOCK_RECS;
                    let rel_start = start.saturating_sub(blk_start);
                    let blk_end = ((b + 1) * PLAYER_BLOCK_RECS).min(end);
                    let rel_end = blk_end - blk_start;

                    if let Some(existing) = player_slice_slots.get(b).and_then(|s| s.get()) {
                        for &rec in existing.get(rel_start..rel_end).unwrap_or(&[]) {
                            f(rec);
                        }
                        continue;
                    }
                    with_player_blk_buf(|blk_buf| {
                        if let Ok(n) = self.decompress_player_block_into(b, blk_buf) {
                            for &rec in blk_buf[..n].get(rel_start..rel_end).unwrap_or(&[]) {
                                f(rec);
                            }
                        }
                    });
                }
            }
        }
    }

    /// Bounded-RAM sequential scan over every `PlayerHandRec` in this segment (4,096 records at a time on v2).
    pub fn for_each_all_player_hands<F>(&self, mut f: F)
    where
        F: FnMut(PlayerHandRec),
    {
        match &self.payload {
            SegmentPayload::V1 { .. } => {
                for &rec in self.player_hands() {
                    f(rec);
                }
            }
            SegmentPayload::V2 {
                player_blocks_mmap,
                player_slice_slots,
                ..
            } => {
                let blocks: &[PlayerBlockEntry] =
                    bytemuck::cast_slice(player_blocks_mmap.as_bytes());
                for b in 0..blocks.len() {
                    if let Some(existing) = player_slice_slots[b].get() {
                        for &rec in existing.iter() {
                            f(rec);
                        }
                        continue;
                    }
                    with_player_blk_buf(|blk_buf| {
                        if let Ok(n) = self.decompress_player_block_into(b, blk_buf) {
                            for &rec in &blk_buf[..n] {
                                f(rec);
                            }
                        }
                    });
                }
            }
        }
    }

    /// Bounded-RAM fetch of all `PlayerHandRec` for `player_id` in this segment.
    pub fn read_player_hands(&self, player_id: u64) -> Result<Vec<PlayerHandRec>> {
        let Some(entry) = self.player_csr_entry(player_id) else {
            return Ok(Vec::new());
        };
        let mut out = Vec::with_capacity(entry.count as usize);
        self.for_each_player_hand_rec(player_id, |rec| out.push(rec));
        Ok(out)
    }

    /// Ephemeral variant of [`hand_players`] that NEVER populates per-segment caches/OnceLocks.
    /// Used by dedup card-merge checks during large multi-million-hand imports so old segments
    /// retain zero decompressed `player_hands` RAM.
    pub fn hand_players_ephemeral(&self, local_idx: u32) -> Vec<PlayerHandRec> {
        let mut scratch = HashMap::new();
        self.hand_players_ephemeral_cached(local_idx, &mut scratch)
    }

    /// Bounded chunk-local cached variant of [`hand_players_ephemeral`]: reuses decompressed
    /// `player_hands.zst` blocks across duplicate card-merge checks within a single upload chunk
    /// (capped at 64 blocks ≈ 16 MB max, dropped immediately when the chunk finishes so zero
    /// permanent RAM is retained).
    pub fn hand_players_ephemeral_cached(
        &self,
        local_idx: u32,
        block_cache: &mut HashMap<(u32, usize), Vec<PlayerHandRec>>,
    ) -> Vec<PlayerHandRec> {
        const MAX_CACHED_BLOCKS: usize = 64;
        if let Some((offsets, positions)) = self.hand_players_index() {
            let n_hands = self.header.n_hands as usize;
            let idx = local_idx as usize;
            if idx < n_hands {
                let start = offsets[idx] as usize;
                let end = offsets[idx + 1] as usize;
                if start <= end && end <= positions.len() {
                    let mut out = Vec::with_capacity(end - start);
                    match &self.payload {
                        SegmentPayload::V1 { .. } => {
                            let all = self.player_hands();
                            for &pos in &positions[start..end] {
                                if let Some(&rec) = all.get(pos as usize) {
                                    out.push(rec);
                                }
                            }
                        }
                        SegmentPayload::V2 {
                            player_slice_slots, ..
                        } => {
                            let seg_id = self.header.segment_id;
                            let span = &positions[start..end];
                            for &pos in span {
                                let p = pos as usize;
                                let b = p / PLAYER_BLOCK_RECS;
                                let rel = p % PLAYER_BLOCK_RECS;
                                if let Some(existing) =
                                    player_slice_slots.get(b).and_then(|s| s.get())
                                {
                                    if let Some(&rec) = existing.get(rel) {
                                        out.push(rec);
                                    }
                                    continue;
                                }
                                let key = (seg_id, b);
                                if !block_cache.contains_key(&key) {
                                    if block_cache.len() >= MAX_CACHED_BLOCKS {
                                        block_cache.clear();
                                    }
                                    if let Ok(blk) = self.decompress_player_block_raw(b) {
                                        block_cache.insert(key, blk);
                                    }
                                }
                                if let Some(blk) = block_cache.get(&key) {
                                    if let Some(&rec) = blk.get(rel) {
                                        out.push(rec);
                                    }
                                }
                            }
                        }
                    }
                    return out;
                }
            }
        }
        self.hand_players(local_idx)
    }

    /// Fetch all `PlayerHandRec` records belonging to `local_idx` in canonical `seat_idx` order.
    /// Uses O(1) `hand_players.idx` + bounded 16-slot LRU block cache on v2 (zero full-segment decompression).
    pub fn hand_players(&self, local_idx: u32) -> Vec<PlayerHandRec> {
        if let Some((offsets, positions)) = self.hand_players_index() {
            let n_hands = self.header.n_hands as usize;
            let idx = local_idx as usize;
            if idx < n_hands {
                let start = offsets[idx] as usize;
                let end = offsets[idx + 1] as usize;
                if start <= end && end <= positions.len() {
                    let mut out = Vec::with_capacity(end - start);
                    match &self.payload {
                        SegmentPayload::V1 { .. } => {
                            let all = self.player_hands();
                            for &pos in &positions[start..end] {
                                if let Some(&rec) = all.get(pos as usize) {
                                    out.push(rec);
                                }
                            }
                        }
                        SegmentPayload::V2 {
                            player_slice_slots, ..
                        } => {
                            for &pos in &positions[start..end] {
                                let p = pos as usize;
                                let b = p / PLAYER_BLOCK_RECS;
                                let rel = p % PLAYER_BLOCK_RECS;
                                if let Some(existing) =
                                    player_slice_slots.get(b).and_then(|s| s.get())
                                {
                                    if let Some(&rec) = existing.get(rel) {
                                        out.push(rec);
                                    }
                                } else if let Ok(blk) = self.load_player_block_cached(b) {
                                    if let Some(&rec) = blk.get(rel) {
                                        out.push(rec);
                                    }
                                }
                            }
                        }
                    }
                    return out;
                }
            }
        }
        // Fallback linear scan (bounded RAM on v2)
        let mut out = Vec::new();
        self.for_each_all_player_hands(|rec| {
            if rec.hand_local_idx == local_idx {
                out.push(rec);
            }
        });
        out.sort_unstable_by_key(|r| r.seat_idx);
        out
    }

    /// Decompress and return the verbatim raw hand text for `local_idx` (uses 4-slot block cache).
    /// Returns `Ok(String::new())` cleanly when the segment was written with `store_raw_text = false`.
    pub fn read_raw_hand(&self, local_idx: u32) -> Result<String> {
        if (local_idx as u64) >= self.header.n_hands {
            return Err(StorageError::InvalidIndex(format!(
                "local_idx {local_idx} out of range ({}) in segment {}",
                self.header.n_hands, self.header.segment_id
            )));
        }
        if !self.has_raw_text {
            return Ok(String::new());
        }
        let entry = *self.raw_index_checked()?.get(local_idx as usize).ok_or_else(|| {
            StorageError::InvalidIndex(format!(
                "local_idx {local_idx} out of range ({}) in segment {}",
                self.header.n_hands, self.header.segment_id
            ))
        })?;
        if entry.raw_len == 0 {
            return Ok(String::new());
        }

        let block_data = {
            let cached = self
                .raw_cache
                .lock()
                .ok()
                .and_then(|c| c.get(entry.block_offset));
            if let Some(buf) = cached {
                buf
            } else {
                let decompressed = Arc::new(self.decompress_raw_block(&entry)?);
                if let Ok(mut c) = self.raw_cache.lock() {
                    c.insert(entry.block_offset, Arc::clone(&decompressed));
                }
                decompressed
            }
        };

        slice_raw_text(&block_data, &entry, &self.dir)
    }

    /// Like [`SegmentReader::read_raw_hand`], returning `Ok(None)` when raw text was not stored for this segment.
    pub fn read_raw_hand_opt(&self, local_idx: u32) -> Result<Option<String>> {
        if (local_idx as u64) >= self.header.n_hands {
            return Err(StorageError::InvalidIndex(format!(
                "local_idx {local_idx} out of range ({}) in segment {}",
                self.header.n_hands, self.header.segment_id
            )));
        }
        if !self.has_raw_text {
            return Ok(None);
        }
        self.read_raw_hand(local_idx).map(Some)
    }

    /// Cold uncached raw hand decompression (bypasses block cache; ideal for cold-latency benchmarks).
    /// Returns `Ok(String::new())` cleanly when raw text was not stored.
    pub fn read_raw_hand_uncached(&self, local_idx: u32) -> Result<String> {
        if (local_idx as u64) >= self.header.n_hands {
            return Err(StorageError::InvalidIndex(format!(
                "local_idx {local_idx} out of range ({}) in segment {}",
                self.header.n_hands, self.header.segment_id
            )));
        }
        if !self.has_raw_text {
            return Ok(String::new());
        }
        let entry = *self.raw_index_checked()?.get(local_idx as usize).ok_or_else(|| {
            StorageError::InvalidIndex(format!(
                "local_idx {local_idx} out of range ({}) in segment {}",
                self.header.n_hands, self.header.segment_id
            ))
        })?;
        if entry.raw_len == 0 {
            return Ok(String::new());
        }
        let decompressed = self.decompress_raw_block(&entry)?;
        slice_raw_text(&decompressed, &entry, &self.dir)
    }

    fn decompress_event_block_into(
        &self,
        block_idx: usize,
        buf: &mut Vec<EventV2Rec>,
    ) -> Result<usize> {
        let SegmentPayload::V2 {
            events_zst_file,
            events_zst_len,
            event_blocks_mmap,
            ..
        } = &self.payload
        else {
            return Ok(0);
        };
        let blocks: &[EventBlockEntry] = bytemuck::cast_slice(event_blocks_mmap.as_bytes());
        let entry = blocks.get(block_idx).ok_or_else(|| {
            StorageError::InvalidIndex(format!(
                "event block {block_idx} out of range ({})",
                blocks.len()
            ))
        })?;
        if entry.event_count == 0 {
            return Ok(0);
        }
        decompress_pod_from_file_into::<EventV2Rec>(
            events_zst_file,
            *events_zst_len,
            entry.block_offset,
            entry.compressed_len,
            entry.event_count as usize,
            &self.dir,
            "events.zst",
            buf,
        )
    }

    fn decompress_event_block_raw(&self, block_idx: usize) -> Result<Vec<EventV2Rec>> {
        let mut out = Vec::new();
        let len = self.decompress_event_block_into(block_idx, &mut out)?;
        out.truncate(len);
        Ok(out)
    }

    fn load_event_block_cached(&self, block_idx: usize) -> Result<Arc<[EventV2Rec]>> {
        let SegmentPayload::V2 { event_lru, .. } = &self.payload else {
            return Ok(Arc::from(Vec::new()));
        };
        if let Ok(mut lru) = event_lru.lock() {
            if let Some(hit) = lru.get(block_idx) {
                return Ok(hit);
            }
        }
        let decompressed: Arc<[EventV2Rec]> =
            Arc::from(self.decompress_event_block_raw(block_idx)?);
        if let Ok(mut lru) = event_lru.lock() {
            lru.insert(block_idx, Arc::clone(&decompressed));
        }
        Ok(decompressed)
    }

    fn decompress_player_block_into_slice(
        &self,
        block_idx: usize,
        dst: &mut [PlayerHandRec],
    ) -> Result<()> {
        let SegmentPayload::V2 {
            player_hands_zst_file,
            player_hands_zst_len,
            player_blocks_mmap,
            ..
        } = &self.payload
        else {
            return Ok(());
        };
        let blocks: &[PlayerBlockEntry] = bytemuck::cast_slice(player_blocks_mmap.as_bytes());
        let entry = blocks.get(block_idx).ok_or_else(|| {
            StorageError::InvalidIndex(format!(
                "player block {block_idx} out of range ({})",
                blocks.len()
            ))
        })?;
        if entry.rec_count as usize != dst.len() {
            return Err(StorageError::Corrupt {
                path: self.dir.join("player_hands.zst"),
                detail: format!(
                    "player block {block_idx} count mismatch: expected {}, slice {}",
                    entry.rec_count,
                    dst.len()
                ),
            });
        }
        if entry.rec_count == 0 {
            return Ok(());
        }
        decompress_pod_from_file_into_slice::<PlayerHandRec>(
            player_hands_zst_file,
            *player_hands_zst_len,
            entry.block_offset,
            entry.compressed_len,
            dst,
            &self.dir,
            "player_hands.zst",
        )
    }

    fn decompress_player_block_into(
        &self,
        block_idx: usize,
        buf: &mut Vec<PlayerHandRec>,
    ) -> Result<usize> {
        let SegmentPayload::V2 {
            player_hands_zst_file,
            player_hands_zst_len,
            player_blocks_mmap,
            ..
        } = &self.payload
        else {
            return Ok(0);
        };
        let blocks: &[PlayerBlockEntry] = bytemuck::cast_slice(player_blocks_mmap.as_bytes());
        let entry = blocks.get(block_idx).ok_or_else(|| {
            StorageError::InvalidIndex(format!(
                "player block {block_idx} out of range ({})",
                blocks.len()
            ))
        })?;
        if entry.rec_count == 0 {
            return Ok(0);
        }
        decompress_pod_from_file_into::<PlayerHandRec>(
            player_hands_zst_file,
            *player_hands_zst_len,
            entry.block_offset,
            entry.compressed_len,
            entry.rec_count as usize,
            &self.dir,
            "player_hands.zst",
            buf,
        )
    }

    fn decompress_player_block_raw(&self, block_idx: usize) -> Result<Vec<PlayerHandRec>> {
        let mut out = Vec::new();
        let len = self.decompress_player_block_into(block_idx, &mut out)?;
        out.truncate(len);
        Ok(out)
    }

    fn load_player_block_cached(&self, block_idx: usize) -> Result<Arc<[PlayerHandRec]>> {
        let SegmentPayload::V2 { player_lru, .. } = &self.payload else {
            return Ok(Arc::from(Vec::new()));
        };
        if let Ok(mut lru) = player_lru.lock() {
            if let Some(hit) = lru.get(block_idx) {
                return Ok(hit);
            }
        }
        let decompressed: Arc<[PlayerHandRec]> =
            Arc::from(self.decompress_player_block_raw(block_idx)?);
        if let Ok(mut lru) = player_lru.lock() {
            lru.insert(block_idx, Arc::clone(&decompressed));
        }
        Ok(decompressed)
    }

    fn read_player_range_boxed(&self, start: usize, count: usize) -> Box<[PlayerHandRec]> {
        let mut out = Vec::with_capacity(count);
        let end = start + count;
        let first_block = start / PLAYER_BLOCK_RECS;
        let last_block = (end - 1) / PLAYER_BLOCK_RECS;
        for b in first_block..=last_block {
            let blk_start = b * PLAYER_BLOCK_RECS;
            let rel_start = start.saturating_sub(blk_start);
            let blk_end = ((b + 1) * PLAYER_BLOCK_RECS).min(end);
            let rel_end = blk_end - blk_start;
            if let Ok(blk) = self.load_player_block_cached(b) {
                if let Some(sub) = blk.get(rel_start..rel_end) {
                    out.extend_from_slice(sub);
                }
            }
        }
        out.into_boxed_slice()
    }

    fn raw_blocks_file_handle(&self) -> Result<&(File, u64)> {
        if let Some(pair) = self.raw_blocks_file.get() {
            return Ok(pair);
        }
        let p = self.dir.join("raw_blocks.zst");
        let file = File::open(&p)?;
        let len = file.metadata()?.len();
        let _ = self.raw_blocks_file.set((file, len));
        Ok(self.raw_blocks_file.get().unwrap())
    }

    fn decompress_raw_block(&self, entry: &RawIndexEntry) -> Result<Vec<u8>> {
        let (file, file_len) = self.raw_blocks_file_handle()?;
        decompress_block_from_file(
            file,
            *file_len,
            entry.block_offset,
            entry.block_compressed_len,
            entry.block_uncompressed_len as usize,
            &self.dir,
            "raw_blocks.zst",
        )
    }
}

/// Locate the event block containing `hand`, returning `(block_idx, rel_start, rel_end)`.
#[inline]
fn locate_event_block(
    blocks: &[EventBlockEntry],
    hand: &HandRec,
    event_block_hands: usize,
) -> Option<(usize, usize, usize)> {
    if blocks.is_empty() || hand.event_count == 0 {
        return None;
    }
    let ev_start = hand.event_offset;
    let ev_end = ev_start.saturating_add(hand.event_count as u64);

    // Fast path O(1): `raw_entry_idx` equals `local_idx` in every segment written by SegmentWriter
    let cand = (hand.raw_entry_idx as usize) / event_block_hands.max(1);
    if let Some(b) = blocks.get(cand) {
        let b_end = b.first_event_offset.saturating_add(b.event_count as u64);
        if ev_start >= b.first_event_offset && ev_end <= b_end {
            let rel_start = (ev_start - b.first_event_offset) as usize;
            let rel_end = rel_start + (hand.event_count as usize);
            return Some((cand, rel_start, rel_end));
        }
    }

    // Fallback O(log B): binary search on `first_event_offset`
    let idx = blocks
        .partition_point(|b| b.first_event_offset <= ev_start)
        .saturating_sub(1);
    let b = blocks.get(idx)?;
    let b_end = b.first_event_offset.saturating_add(b.event_count as u64);
    if ev_start >= b.first_event_offset && ev_end <= b_end {
        let rel_start = (ev_start - b.first_event_offset) as usize;
        let rel_end = rel_start + (hand.event_count as usize);
        Some((idx, rel_start, rel_end))
    } else {
        None
    }
}

fn slice_raw_text(block_data: &[u8], entry: &RawIndexEntry, dir: &Path) -> Result<String> {
    let start = entry.in_block_offset as usize;
    let end = start.saturating_add(entry.raw_len as usize);
    if end > block_data.len() {
        return Err(StorageError::Corrupt {
            path: dir.join("raw_index.bin"),
            detail: format!(
                "raw hand slice {}..{} exceeds decompressed block size {}",
                start,
                end,
                block_data.len()
            ),
        });
    }
    String::from_utf8(block_data[start..end].to_vec()).map_err(|e| StorageError::Corrupt {
        path: dir.join("raw_blocks.zst"),
        detail: format!("invalid UTF-8 in raw hand text: {e}"),
    })
}

fn validate_pod_mmap<T: Pod>(path: &Path, mm: &MmapFile, expected_count: usize) -> Result<()> {
    let bytes = mm.as_bytes();
    let expected_bytes = expected_count.saturating_mul(std::mem::size_of::<T>());
    if bytes.len() != expected_bytes {
        return Err(StorageError::Corrupt {
            path: path.to_path_buf(),
            detail: format!("expected {expected_bytes} bytes, found {}", bytes.len()),
        });
    }
    if !bytes.is_empty() {
        bytemuck::try_cast_slice::<u8, T>(bytes).map_err(|e| StorageError::Corrupt {
            path: path.to_path_buf(),
            detail: format!("slice cast error: {e}"),
        })?;
    }
    Ok(())
}

fn validate_hand_players_mmap(mm: &MmapFile, n_hands: usize, n_player_hands: usize) -> bool {
    let bytes = mm.as_bytes();
    let expected = 24 + (n_hands + 1) * 8 + n_player_hands * 4;
    if bytes.len() != expected {
        return false;
    }
    if &bytes[0..8] != HAND_PLAYERS_MAGIC.as_slice() {
        return false;
    }
    let stored_hands = u64::from_le_bytes(bytes[8..16].try_into().unwrap()) as usize;
    let stored_ph = u64::from_le_bytes(bytes[16..24].try_into().unwrap()) as usize;
    if stored_hands != n_hands || stored_ph != n_player_hands {
        return false;
    }
    let offsets_end = 24 + (n_hands + 1) * 8;
    bytemuck::try_cast_slice::<u8, u64>(&bytes[24..offsets_end]).is_ok()
        && bytemuck::try_cast_slice::<u8, u32>(&bytes[offsets_end..]).is_ok()
}

struct SuperchunkSpan {
    actual_end: usize,
    base_off: u64,
    total_bytes: usize,
}

fn plan_superchunk_span<T, F>(
    blocks: &[T],
    start_block: usize,
    max_blocks: usize,
    file_len: u64,
    max_bytes: usize,
    dir: &Path,
    file_name: &str,
    offset_and_len: F,
) -> Result<Option<SuperchunkSpan>>
where
    F: Fn(&T) -> (u64, u32),
{
    if start_block >= blocks.len() || max_blocks == 0 {
        return Ok(None);
    }
    let end_limit = start_block.saturating_add(max_blocks).min(blocks.len());
    let mut base_off: Option<u64> = None;
    let mut end_off: u64 = 0;
    let mut actual_end = start_block;
    for entry in &blocks[start_block..end_limit] {
        let (blk_off, comp_len) = offset_and_len(entry);
        if comp_len == 0 {
            actual_end += 1;
            continue;
        }
        let e = blk_off
            .checked_add(comp_len as u64)
            .ok_or_else(|| StorageError::Corrupt {
                path: dir.join(file_name),
                detail: format!("superchunk block offset overflow: {blk_off} + {comp_len}"),
            })?;
        if e > file_len {
            return Err(StorageError::Corrupt {
                path: dir.join(file_name),
                detail: format!(
                    "superchunk slice {blk_off}..{e} exceeds file len {file_len}"
                ),
            });
        }
        match base_off {
            None => {
                if (comp_len as usize) > max_bytes {
                    return Ok(None);
                }
                base_off = Some(blk_off);
                end_off = e;
                actual_end += 1;
            }
            Some(cur_base) => {
                if blk_off < cur_base {
                    return Ok(None);
                }
                if blk_off > end_off.saturating_add(SUPERCHUNK_MAX_GAP_BYTES) {
                    break;
                }
                let cand_end = end_off.max(e);
                if (cand_end - cur_base) > max_bytes as u64 {
                    break;
                }
                end_off = cand_end;
                actual_end += 1;
            }
        }
    }
    let Some(cur_base) = base_off else {
        return Ok(Some(SuperchunkSpan {
            actual_end,
            base_off: 0,
            total_bytes: 0,
        }));
    };
    Ok(Some(SuperchunkSpan {
        actual_end,
        base_off: cur_base,
        total_bytes: (end_off - cur_base) as usize,
    }))
}
