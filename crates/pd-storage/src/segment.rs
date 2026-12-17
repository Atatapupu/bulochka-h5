use crate::error::{Result, StorageError};
use crate::meta::PlayerSummaryDelta;
use bytemuck::{Pod, Zeroable};
use memmap2::Mmap;
use pd_model::{
    ev_flags, pf_flags, ActionKind, EventV2Rec, HandRec, PlayerCsrEntry, PlayerHandRec,
    RawIndexEntry, SegmentHeader, Street, SEGMENT_MAGIC,
};
use rayon::prelude::*;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{self, File};
use std::hash::{BuildHasherDefault, Hasher};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};

mod cursor;
pub use cursor::{EventCursor, PlayerEventCache};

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

/// Number of decompressed blocks cached per block kind for each v2 segment in the global LRU cache.
pub const BLOCK_LRU_SLOTS: usize = 16;
const BLOCK_LRU_MAX_BYTES_PER_SEG: usize = 4 * 1024 * 1024;
const GLOBAL_LRU_MAX_BYTES: usize = 128 * 1024 * 1024;
const BLOCK_KIND_EVENT: u8 = 0;
const BLOCK_KIND_PLAYER: u8 = 1;

const HAND_PLAYERS_MAGIC: [u8; 8] = *b"PDDBHPI1";
const CSR_INTEGRITY_MAGIC: [u8; 8] = *b"PDCSR001";
const CSR_INTEGRITY_LEN: usize = 32;
const CSR_INTEGRITY_MAGIC_V2: [u8; 8] = *b"PDCSR002";
const CSR_INTEGRITY_V2_HEADER_LEN: usize = 48;
const CSR_INTEGRITY_MAGIC_V3: [u8; 8] = *b"PDCSR003";
const CSR_INTEGRITY_V3_HEADER_LEN: usize = 56;
pub const SEGMENT_BINDING_MAGIC: [u8; 8] = *b"PDBIND02";
const SEGMENT_BINDING_LEN_V2_BASE: usize = 80;
pub const SEGMENT_BINDING_LEN: usize = 88;
pub const SEGMENT_BINDING_FLAG_HAS_DICT: u32 = 1 << 0;
pub const SEGMENT_BINDING_FLAG_HAS_PAYLOAD_HASHES: u32 = 1 << 1;
pub const SEGMENT_BINDING_FLAG_HAS_EVENTS_ZST_HASH: u32 = 1 << 2;
const RAW_BLOCK_CACHE_SLOTS: usize = 4;

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct SegmentBinding {
    pub segment_id: u32,
    pub flags: u32,
    pub header_hash: u64,
    pub csr_semantic_hash: u64,
    pub dict_hash: u64,
    pub hands_hash: u64,
    pub player_hands_logical_hash: u64,
    pub events_logical_hash: u64,
    pub player_blocks_digest: u64,
    pub raw_logical_hash: u64,
    pub events_zst_hash: u64,
}

#[inline]
pub(crate) fn compute_header_hash(hdr: &SegmentHeader) -> u64 {
    xxhash_rust::xxh3::xxh3_64(bytemuck::bytes_of(hdr))
}

/// Hash semantic CSR layout `(player_id, offset, count)` while ignoring `_pad` room-tag bits
/// so legacy untagged `_pad == 0` conversions preserve semantic binding.
pub(crate) fn compute_csr_semantic_hash(csr: &[PlayerCsrEntry]) -> u64 {
    let mut h = xxhash_rust::xxh3::Xxh3::new();
    h.update(&(csr.len() as u64).to_le_bytes());
    for e in csr {
        h.update(&e.player_id.to_le_bytes());
        h.update(&e.offset.to_le_bytes());
        h.update(&e.count.to_le_bytes());
    }
    h.digest()
}

/// Full content hash over ALL `HandRec` entries and optional `room_hand_ids.bin` entries.
pub(crate) fn compute_hands_full_hash(
    hands: &[HandRec],
    room_hand_ids: Option<&[u64]>,
) -> u64 {
    let mut h = xxhash_rust::xxh3::Xxh3::new();
    h.update(&(hands.len() as u64).to_le_bytes());
    if !hands.is_empty() {
        h.update(bytemuck::cast_slice(hands));
    }
    match room_hand_ids {
        Some(ids) => {
            h.update(&[1u8]);
            h.update(&(ids.len() as u64).to_le_bytes());
            if !ids.is_empty() {
                h.update(bytemuck::cast_slice(ids));
            }
        }
        None => {
            h.update(&[0u8]);
        }
    }
    h.digest()
}

/// Full logical content hash over ALL uncompressed `PlayerHandRec` entries (invariant to zstd compression level).
pub(crate) fn compute_player_hands_logical_hash(recs: &[PlayerHandRec]) -> u64 {
    let mut h = xxhash_rust::xxh3::Xxh3::new();
    h.update(&(recs.len() as u64).to_le_bytes());
    if !recs.is_empty() {
        h.update(bytemuck::cast_slice(recs));
    }
    h.digest()
}

/// Full logical content hash over ALL uncompressed `EventV2Rec` entries (invariant to zstd compression level).
pub(crate) fn compute_events_logical_hash(events: &[EventV2Rec]) -> u64 {
    let mut h = xxhash_rust::xxh3::Xxh3::new();
    h.update(&(events.len() as u64).to_le_bytes());
    if !events.is_empty() {
        h.update(bytemuck::cast_slice(events));
    }
    h.digest()
}

/// Digest over `PDCSR003`'s uncompressed per-block `PlayerHandRec` hashes (O(1) verification without decompressing).
pub(crate) fn compute_player_blocks_digest(block_hashes: &[u64]) -> u64 {
    let mut h = xxhash_rust::xxh3::Xxh3::new();
    h.update(&(block_hashes.len() as u64).to_le_bytes());
    if !block_hashes.is_empty() {
        h.update(bytemuck::cast_slice(block_hashes));
    }
    h.digest()
}

/// Digest over `event_blocks.idx` + compressed `events.zst` byte stream for fast verified open without Zstd decompression.
pub(crate) fn compute_events_zst_digest(
    event_blocks_idx_bytes: &[u8],
    events_zst_len: u64,
    events_zst_content_hash: u64,
) -> u64 {
    let mut h = xxhash_rust::xxh3::Xxh3::new();
    h.update(&(event_blocks_idx_bytes.len() as u64).to_le_bytes());
    if !event_blocks_idx_bytes.is_empty() {
        h.update(event_blocks_idx_bytes);
    }
    h.update(&events_zst_len.to_le_bytes());
    h.update(&events_zst_content_hash.to_le_bytes());
    h.digest()
}

pub(crate) fn compute_segment_dict_hash<F>(csr: &[PlayerCsrEntry], mut lookup: F) -> Option<u64>
where
    F: FnMut(u64) -> Option<(u8, u64)>,
{
    let mut h = xxhash_rust::xxh3::Xxh3::new();
    h.update(&(csr.len() as u64).to_le_bytes());
    for e in csr {
        let (rid, name_hash) = lookup(e.player_id)?;
        h.update(&e.player_id.to_le_bytes());
        h.update(&[rid]);
        h.update(&name_hash.to_le_bytes());
    }
    Some(h.digest())
}

/// Full logical content hash over uncompressed raw hand texts (invariant to zstd compression level).
fn compute_raw_blocks_logical_hash(
    n_hands: u64,
    store_raw_text: bool,
    raw_blocks: &[RawBlockDraft],
) -> u64 {
    let mut h = xxhash_rust::xxh3::Xxh3::new();
    h.update(&n_hands.to_le_bytes());
    h.update(&[u8::from(store_raw_text)]);
    if store_raw_text {
        for draft in raw_blocks {
            for &(off, len) in &draft.entries {
                let s = off as usize;
                let e = s + (len as usize);
                h.update(&len.to_le_bytes());
                h.update(&draft.bytes[s..e]);
            }
        }
    }
    h.digest()
}

pub(crate) fn encode_segment_binding_bytes(b: &SegmentBinding) -> [u8; SEGMENT_BINDING_LEN] {
    let mut buf = [0u8; SEGMENT_BINDING_LEN];
    buf[0..8].copy_from_slice(&SEGMENT_BINDING_MAGIC);
    buf[8..12].copy_from_slice(&b.segment_id.to_le_bytes());
    buf[12..16].copy_from_slice(&b.flags.to_le_bytes());
    buf[16..24].copy_from_slice(&b.header_hash.to_le_bytes());
    buf[24..32].copy_from_slice(&b.csr_semantic_hash.to_le_bytes());
    buf[32..40].copy_from_slice(&b.dict_hash.to_le_bytes());
    buf[40..48].copy_from_slice(&b.hands_hash.to_le_bytes());
    buf[48..56].copy_from_slice(&b.player_hands_logical_hash.to_le_bytes());
    buf[56..64].copy_from_slice(&b.events_logical_hash.to_le_bytes());
    buf[64..72].copy_from_slice(&b.player_blocks_digest.to_le_bytes());
    buf[72..80].copy_from_slice(&b.raw_logical_hash.to_le_bytes());
    buf[80..88].copy_from_slice(&b.events_zst_hash.to_le_bytes());
    buf
}

pub(crate) fn write_segment_binding_file(path: &Path, b: &SegmentBinding) -> Result<()> {
    let bytes = encode_segment_binding_bytes(b);
    let mut f = File::create(path)?;
    f.write_all(&bytes)?;
    f.sync_all()?;
    Ok(())
}

pub(crate) fn parse_segment_binding_bytes(bytes: &[u8], path: &Path) -> Result<SegmentBinding> {
    if (bytes.len() != SEGMENT_BINDING_LEN && bytes.len() != SEGMENT_BINDING_LEN_V2_BASE)
        || bytes[0..8] != SEGMENT_BINDING_MAGIC
    {
        return Err(StorageError::Corrupt {
            path: path.to_path_buf(),
            detail: format!(
                "invalid segment_binding.bin (len={}, expected {SEGMENT_BINDING_LEN} or {SEGMENT_BINDING_LEN_V2_BASE})",
                bytes.len()
            ),
        });
    }
    let flags = u32::from_le_bytes(bytes[12..16].try_into().unwrap());
    let events_zst_hash = if bytes.len() == SEGMENT_BINDING_LEN_V2_BASE {
        if (flags & SEGMENT_BINDING_FLAG_HAS_EVENTS_ZST_HASH) != 0 {
            return Err(StorageError::Corrupt {
                path: path.to_path_buf(),
                detail: "80-byte segment_binding.bin sets HAS_EVENTS_ZST_HASH flag".into(),
            });
        }
        0
    } else {
        u64::from_le_bytes(bytes[80..88].try_into().unwrap())
    };
    Ok(SegmentBinding {
        segment_id: u32::from_le_bytes(bytes[8..12].try_into().unwrap()),
        flags,
        header_hash: u64::from_le_bytes(bytes[16..24].try_into().unwrap()),
        csr_semantic_hash: u64::from_le_bytes(bytes[24..32].try_into().unwrap()),
        dict_hash: u64::from_le_bytes(bytes[32..40].try_into().unwrap()),
        hands_hash: u64::from_le_bytes(bytes[40..48].try_into().unwrap()),
        player_hands_logical_hash: u64::from_le_bytes(bytes[48..56].try_into().unwrap()),
        events_logical_hash: u64::from_le_bytes(bytes[56..64].try_into().unwrap()),
        player_blocks_digest: u64::from_le_bytes(bytes[64..72].try_into().unwrap()),
        raw_logical_hash: u64::from_le_bytes(bytes[72..80].try_into().unwrap()),
        events_zst_hash,
    })
}

fn validate_segment_binding_against_payload(
    binding: &SegmentBinding,
    header: &SegmentHeader,
    path: &Path,
) -> Result<()> {
    if binding.segment_id != header.segment_id {
        return Err(StorageError::Corrupt {
            path: path.to_path_buf(),
            detail: format!(
                "segment_binding.bin segment_id {} != header segment_id {}",
                binding.segment_id, header.segment_id
            ),
        });
    }
    let actual_hdr = compute_header_hash(header);
    if binding.header_hash != actual_hdr {
        return Err(StorageError::Corrupt {
            path: path.to_path_buf(),
            detail: format!(
                "segment {} segment_binding.bin header_hash mismatch",
                header.segment_id
            ),
        });
    }
    Ok(())
}

fn build_csr_integrity_v3_bytes(
    player_csr: &[PlayerCsrEntry],
    n_player_hands: u64,
    player_blocks_idx: &[PlayerBlockEntry],
    player_hands_zst_hash: u64,
    block_hashes: &[u64],
) -> Vec<u8> {
    let csr_bytes: &[u8] = bytemuck::cast_slice(player_csr);
    let csr_hash = xxhash_rust::xxh3::xxh3_64(csr_bytes);
    let blocks_bytes: &[u8] = bytemuck::cast_slice(player_blocks_idx);
    let blocks_idx_hash = xxhash_rust::xxh3::xxh3_64(blocks_bytes);
    let mut out = Vec::with_capacity(CSR_INTEGRITY_V3_HEADER_LEN + block_hashes.len() * 8);
    out.extend_from_slice(&CSR_INTEGRITY_MAGIC_V3);
    out.extend_from_slice(&csr_hash.to_le_bytes());
    out.extend_from_slice(&n_player_hands.to_le_bytes());
    out.extend_from_slice(&(csr_bytes.len() as u64).to_le_bytes());
    out.extend_from_slice(&(block_hashes.len() as u64).to_le_bytes());
    out.extend_from_slice(&blocks_idx_hash.to_le_bytes());
    out.extend_from_slice(&player_hands_zst_hash.to_le_bytes());
    for &bh in block_hashes {
        out.extend_from_slice(&bh.to_le_bytes());
    }
    out
}

fn hash_file_xxh3(file: &File, file_len: u64, dir: &Path, file_name: &str) -> Result<u64> {
    const CHUNK_BYTES: usize = 256 * 1024;
    let mut hasher = xxhash_rust::xxh3::Xxh3::new();
    let mut buf = vec![0u8; (file_len as usize).min(CHUNK_BYTES)];
    let mut offset = 0u64;
    while offset < file_len {
        let to_read = ((file_len - offset) as usize).min(buf.len());
        read_file_exact_at(file, offset, &mut buf[..to_read], dir, file_name)?;
        hasher.update(&buf[..to_read]);
        offset += to_read as u64;
    }
    Ok(hasher.digest())
}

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

pub fn compress_block(data: &[u8], level: i32) -> Result<Vec<u8>> {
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
            let mut fresh = zstd::bulk::Compressor::new(level).map_err(StorageError::Io)?;
            fresh.include_checksum(true).map_err(StorageError::Io)?;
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

/// Fixed binary sidecar storing per-hand non-default splash/jackpot/cashout accounting atomically inside a segment.
const ACCOUNTING_EXT_MAGIC: [u8; 4] = *b"PDAC";
const ACCOUNTING_EXT_VERSION_V1: u32 = 1;
const ACCOUNTING_EXT_VERSION_V2: u32 = 2;
const ACCOUNTING_EXT_RECORD_LEN_V1: usize = 40;
const ACCOUNTING_EXT_RECORD_BASE_V2: usize = 48;
const ACCOUNTING_EXT_MAX_DECLARED_LAYERS: usize = 16;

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
    player_dict_hashes: HashMap<u64, (u8, u64)>,
    accounting_ext: Vec<(u64, crate::meta::HandAccountingExt)>,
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
            player_dict_hashes: HashMap::with_capacity(est_players.min(4_096)),
            accounting_ext: Vec::new(),
        }
    }

    pub(crate) fn push_accounting_ext(&mut self, hand_uid: u64, ext: crate::meta::HandAccountingExt) {
        self.accounting_ext.push((hand_uid, ext));
    }

    pub fn register_player_dict(&mut self, pid: u64, room_id: u8, name: &str) {
        if pid != 0 {
            self.player_dict_hashes
                .entry(pid)
                .or_insert_with(|| (room_id, xxhash_rust::xxh3::xxh3_64(name.as_bytes())));
        }
    }

    pub fn register_player_dict_hash(&mut self, pid: u64, room_id: u8, name_hash: u64) {
        if pid != 0 {
            self.player_dict_hashes
                .entry(pid)
                .or_insert((room_id, name_hash));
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
    /// flush all v2/v3 segment files, and return `(header, expected_accounting_ext_hash)`.
    pub fn finish_with_accounting_hash(mut self) -> Result<(SegmentHeader, Option<u64>)> {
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
            let mut single_rid: Option<u8> = None;
            let mut mixed_rid = false;
            for r in &self.player_hands[start..i] {
                if let Some(hand) = self.hands.get(r.hand_local_idx as usize) {
                    match single_rid {
                        None => single_rid = Some(hand.room_id),
                        Some(prev) if prev != hand.room_id => {
                            mixed_rid = true;
                            break;
                        }
                        _ => {}
                    }
                }
            }
            let room_tag = match single_rid {
                Some(rid) if !mixed_rid => 0x8000_0000u32 | (rid as u32),
                _ => 0u32,
            };
            header.bloom_insert(pid);
            player_csr.push(PlayerCsrEntry {
                player_id: pid,
                offset: start as u64,
                count: (i - start) as u32,
                _pad: room_tag,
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
        let events_logical_hash = compute_events_logical_hash(&events);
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
        let mut ev_zst_hasher = xxhash_rust::xxh3::Xxh3::new();
        let mut ev_zst_len: u64 = 0;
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
                    ev_zst_hasher.update(&comp);
                    ev_zst_len += comp.len() as u64;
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
        let events_zst_hash = compute_events_zst_digest(
            bytemuck::cast_slice(&event_blocks_idx),
            ev_zst_len,
            ev_zst_hasher.digest(),
        );

        // 5. Compress PlayerHandRec blocks (4,096 records per zstd level-1 block) -> `player_hands.zst` + `player_blocks.idx`
        let player_hands = std::mem::take(&mut self.player_hands);
        let player_hands_logical_hash = compute_player_hands_logical_hash(&player_hands);
        let n_ph = player_hands.len();
        let n_player_blocks = n_ph.div_ceil(PLAYER_BLOCK_RECS);
        let compressed_player_blocks: Vec<Result<(Vec<u8>, u64)>> = if n_player_blocks >= 2 {
            compression_pool().install(|| {
                (0..n_player_blocks)
                    .into_par_iter()
                    .map(|b| {
                        let start = b * PLAYER_BLOCK_RECS;
                        let end = (start + PLAYER_BLOCK_RECS).min(n_ph);
                        let raw: &[u8] = bytemuck::cast_slice(&player_hands[start..end]);
                        let uncomp_hash = xxhash_rust::xxh3::xxh3_64(raw);
                        Ok((compress_block(raw, ZSTD_COLUMN_LEVEL)?, uncomp_hash))
                    })
                    .collect()
            })
        } else {
            (0..n_player_blocks)
                .map(|b| {
                    let start = b * PLAYER_BLOCK_RECS;
                    let end = (start + PLAYER_BLOCK_RECS).min(n_ph);
                    let raw: &[u8] = bytemuck::cast_slice(&player_hands[start..end]);
                    let uncomp_hash = xxhash_rust::xxh3::xxh3_64(raw);
                    Ok((compress_block(raw, ZSTD_COLUMN_LEVEL)?, uncomp_hash))
                })
                .collect()
        };
        drop(player_hands);

        let mut player_blocks_idx: Vec<PlayerBlockEntry> = Vec::with_capacity(n_player_blocks);
        let mut player_block_hashes: Vec<u64> = Vec::with_capacity(n_player_blocks);
        let mut zst_hasher = xxhash_rust::xxh3::Xxh3::new();
        {
            let ph_file = File::create(self.segment_dir.join("player_hands.zst"))?;
            let mut ph_writer = BufWriter::with_capacity(1 << 20, ph_file);
            let mut block_offset = 0u64;
            for (b, comp_res) in compressed_player_blocks.into_iter().enumerate() {
                let start = b * PLAYER_BLOCK_RECS;
                let end = (start + PLAYER_BLOCK_RECS).min(n_ph);
                let (comp, uncomp_hash) = comp_res?;
                let comp_len = comp.len() as u32;
                if !comp.is_empty() {
                    zst_hasher.update(&comp);
                    ph_writer.write_all(&comp)?;
                }
                player_blocks_idx.push(PlayerBlockEntry {
                    first_rec_idx: start as u64,
                    rec_count: (end - start) as u32,
                    compressed_len: comp_len,
                    block_offset,
                });
                player_block_hashes.push(uncomp_hash);
                block_offset += comp_len as u64;
            }
            let ph_inner = ph_writer.into_inner().map_err(|e| e.into_error())?;
            ph_inner.sync_all()?;
        }
        let player_hands_zst_hash = zst_hasher.digest();
        let player_blocks_digest = compute_player_blocks_digest(&player_block_hashes);

        // 6. Optional raw text blocks (1,024 hands per zstd level-3 block)
        let raw_logical_hash = compute_raw_blocks_logical_hash(
            n_hands as u64,
            self.store_raw_text,
            &self.raw_blocks,
        );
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
        let csr_integrity = build_csr_integrity_v3_bytes(
            &player_csr,
            header.n_player_hands,
            &player_blocks_idx,
            player_hands_zst_hash,
            &player_block_hashes,
        );
        fs::write(self.segment_dir.join("csr_integrity.bin"), &csr_integrity)?;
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

        let expected_acct_hash = if !self.accounting_ext.is_empty() {
            self.accounting_ext.sort_unstable_by_key(|(uid, _)| *uid);
            Some(write_accounting_ext_file(
                &self.segment_dir.join("accounting_ext.bin"),
                &self.accounting_ext,
            )?)
        } else {
            None
        };

        let dict_hash_opt = if !player_csr.is_empty() {
            compute_segment_dict_hash(&player_csr, |pid| {
                self.player_dict_hashes.get(&pid).copied()
            })
        } else {
            None
        };
        let (bind_flags, dict_hash) = match dict_hash_opt {
            Some(dh) => (
                SEGMENT_BINDING_FLAG_HAS_DICT
                    | SEGMENT_BINDING_FLAG_HAS_PAYLOAD_HASHES
                    | SEGMENT_BINDING_FLAG_HAS_EVENTS_ZST_HASH,
                dh,
            ),
            None => (
                SEGMENT_BINDING_FLAG_HAS_PAYLOAD_HASHES | SEGMENT_BINDING_FLAG_HAS_EVENTS_ZST_HASH,
                0u64,
            ),
        };
        let binding = SegmentBinding {
            segment_id: header.segment_id,
            flags: bind_flags,
            header_hash: compute_header_hash(&header),
            csr_semantic_hash: compute_csr_semantic_hash(&player_csr),
            dict_hash,
            hands_hash: compute_hands_full_hash(
                &self.hands,
                self.has_any_room_hand_id
                    .then_some(self.room_hand_ids.as_slice()),
            ),
            player_hands_logical_hash,
            events_logical_hash,
            player_blocks_digest,
            raw_logical_hash,
            events_zst_hash,
        };
        write_segment_binding_file(&self.segment_dir.join("segment_binding.bin"), &binding)?;

        // Write header.bin last as segment commit marker
        write_pod_slice(
            &self.segment_dir.join("header.bin"),
            std::slice::from_ref(&header),
        )?;

        Ok((header, expected_acct_hash))
    }

    /// Finalize this segment writer and return its [`SegmentHeader`].
    pub fn finish(self) -> Result<SegmentHeader> {
        self.finish_with_accounting_hash().map(|(hdr, _)| hdr)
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

fn write_accounting_ext_file(
    path: &Path,
    rows: &[(u64, crate::meta::HandAccountingExt)],
) -> Result<u64> {
    let needs_v2 = rows.iter().any(|(_, ext)| !ext.declared_net_layers.is_empty());
    let cnt = u32::try_from(rows.len()).map_err(|_| StorageError::Corrupt {
        path: path.to_path_buf(),
        detail: "accounting_ext.bin record count overflow".into(),
    })?;
    let buf = if !needs_v2 {
        let mut b = Vec::with_capacity(16 + rows.len() * ACCOUNTING_EXT_RECORD_LEN_V1);
        b.extend_from_slice(&ACCOUNTING_EXT_MAGIC);
        b.extend_from_slice(&ACCOUNTING_EXT_VERSION_V1.to_le_bytes());
        b.extend_from_slice(&cnt.to_le_bytes());
        b.extend_from_slice(&0u32.to_le_bytes());
        for (uid, ext) in rows {
            b.extend_from_slice(&uid.to_le_bytes());
            b.extend_from_slice(&ext.splash_fee_units.to_le_bytes());
            b.extend_from_slice(&ext.splash_dropped_units.to_le_bytes());
            b.extend_from_slice(&ext.jackpot_units.to_le_bytes());
            b.extend_from_slice(&ext.cashout_fee_units.to_le_bytes());
        }
        b
    } else {
        let mut b = Vec::with_capacity(16 + rows.len() * ACCOUNTING_EXT_RECORD_BASE_V2);
        b.extend_from_slice(&ACCOUNTING_EXT_MAGIC);
        b.extend_from_slice(&ACCOUNTING_EXT_VERSION_V2.to_le_bytes());
        b.extend_from_slice(&cnt.to_le_bytes());
        b.extend_from_slice(&0u32.to_le_bytes());
        for (uid, ext) in rows {
            if ext.declared_net_layers.len() > ACCOUNTING_EXT_MAX_DECLARED_LAYERS {
                return Err(StorageError::Corrupt {
                    path: path.to_path_buf(),
                    detail: format!(
                        "accounting_ext.bin v2 declared_net_layers len {} > {ACCOUNTING_EXT_MAX_DECLARED_LAYERS}",
                        ext.declared_net_layers.len()
                    ),
                });
            }
            b.extend_from_slice(&uid.to_le_bytes());
            b.extend_from_slice(&ext.splash_fee_units.to_le_bytes());
            b.extend_from_slice(&ext.splash_dropped_units.to_le_bytes());
            b.extend_from_slice(&ext.jackpot_units.to_le_bytes());
            b.extend_from_slice(&ext.cashout_fee_units.to_le_bytes());
            b.push(ext.declared_net_layers.len() as u8);
            b.extend_from_slice(&[0u8; 7]);
            for &nv in &ext.declared_net_layers {
                b.extend_from_slice(&nv.to_le_bytes());
            }
        }
        b
    };
    let hash = xxhash_rust::xxh3::xxh3_64(&buf);
    let mut f = File::create(path)?;
    f.write_all(&buf)?;
    f.sync_all()?;
    Ok(hash)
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
    Mapped(Arc<Mmap>),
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
        Ok(Self::Mapped(Arc::new(mmap)))
    }

    #[inline]
    fn as_bytes(&self) -> &[u8] {
        match self {
            Self::Empty => &[],
            Self::Mapped(m) => m.as_ref(),
        }
    }

    #[inline]
    fn clone_arc(&self) -> Option<Arc<Mmap>> {
        match self {
            Self::Empty => None,
            Self::Mapped(m) => Some(Arc::clone(m)),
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

type BlockKey = (u64, u8, usize);

#[derive(Clone)]
enum CachedBlock {
    Events(Arc<[EventV2Rec]>),
    Players(Arc<[PlayerHandRec]>),
}

struct CachedEntry {
    data: CachedBlock,
    bytes: usize,
    seq: u64,
}

#[derive(Default)]
struct SegLruState {
    total_bytes: usize,
    event_slots: usize,
    player_slots: usize,
    keys: Vec<(u8, usize)>,
}

impl SegLruState {
    #[inline]
    fn kind_slots(&self, kind: u8) -> usize {
        if kind == BLOCK_KIND_EVENT {
            self.event_slots
        } else {
            self.player_slots
        }
    }
}

/// Process-wide true LRU block cache shared across all open v2 segments.
/// Enforces per-kind slot cap (16), combined event+player per-segment cap (4 MiB),
/// and true cross-segment global eviction (128 MiB) so cold segments never starve new ones.
struct BlockCache {
    map: HashMap<BlockKey, CachedEntry>,
    seg_usage: HashMap<u64, SegLruState>,
    lru_queue: VecDeque<(BlockKey, u64)>,
    total_bytes: usize,
    next_seq: u64,
    max_total_bytes: usize,
    max_seg_bytes: usize,
    max_seg_kind_slots: usize,
}

impl BlockCache {
    fn new(max_total_bytes: usize, max_seg_bytes: usize, max_seg_kind_slots: usize) -> Self {
        Self {
            map: HashMap::new(),
            seg_usage: HashMap::new(),
            lru_queue: VecDeque::new(),
            total_bytes: 0,
            next_seq: 0,
            max_total_bytes,
            max_seg_bytes,
            max_seg_kind_slots,
        }
    }

    fn maybe_compact_queue(&mut self) {
        let limit = self.map.len().saturating_mul(4).saturating_add(64);
        if self.lru_queue.len() > limit {
            self.lru_queue
                .retain(|&(k, s)| self.map.get(&k).is_some_and(|e| e.seq == s));
        }
    }

    fn get(&mut self, reader_id: u64, kind: u8, block_idx: usize) -> Option<CachedBlock> {
        let key = (reader_id, kind, block_idx);
        let entry = self.map.get_mut(&key)?;
        if self.lru_queue.back().is_none_or(|&(k, _)| k != key) {
            self.next_seq = self.next_seq.saturating_add(1);
            entry.seq = self.next_seq;
            self.lru_queue.push_back((key, entry.seq));
            let cloned = entry.data.clone();
            self.maybe_compact_queue();
            return Some(cloned);
        }
        Some(entry.data.clone())
    }

    fn get_events(&mut self, reader_id: u64, block_idx: usize) -> Option<Arc<[EventV2Rec]>> {
        match self.get(reader_id, BLOCK_KIND_EVENT, block_idx)? {
            CachedBlock::Events(arc) => Some(arc),
            CachedBlock::Players(_) => None,
        }
    }

    fn get_players(&mut self, reader_id: u64, block_idx: usize) -> Option<Arc<[PlayerHandRec]>> {
        match self.get(reader_id, BLOCK_KIND_PLAYER, block_idx)? {
            CachedBlock::Players(arc) => Some(arc),
            CachedBlock::Events(_) => None,
        }
    }

    fn remove_entry(&mut self, key: BlockKey) -> bool {
        let Some(old) = self.map.remove(&key) else {
            return false;
        };
        self.total_bytes = self.total_bytes.saturating_sub(old.bytes);
        let remove_seg = if let Some(seg) = self.seg_usage.get_mut(&key.0) {
            seg.total_bytes = seg.total_bytes.saturating_sub(old.bytes);
            if key.1 == BLOCK_KIND_EVENT {
                seg.event_slots = seg.event_slots.saturating_sub(1);
            } else {
                seg.player_slots = seg.player_slots.saturating_sub(1);
            }
            if let Some(pos) = seg.keys.iter().position(|&k| k == (key.1, key.2)) {
                seg.keys.swap_remove(pos);
            }
            seg.keys.is_empty()
        } else {
            false
        };
        if remove_seg {
            self.seg_usage.remove(&key.0);
        }
        true
    }

    fn evict_oldest_in_segment(&mut self, reader_id: u64, kind_filter: Option<u8>) -> bool {
        let best = self.seg_usage.get(&reader_id).and_then(|seg| {
            seg.keys
                .iter()
                .filter(|&&(k, _)| kind_filter.is_none_or(|kf| k == kf))
                .filter_map(|&(k, b)| {
                    self.map
                        .get(&(reader_id, k, b))
                        .map(|e| ((k, b), e.seq))
                })
                .min_by_key(|&(_, seq)| seq)
                .map(|(kb, _)| kb)
        });
        match best {
            Some((k, b)) => self.remove_entry((reader_id, k, b)),
            None => false,
        }
    }

    fn evict_global_oldest(&mut self) -> bool {
        while let Some((k, s)) = self.lru_queue.pop_front() {
            if self.map.get(&k).is_some_and(|e| e.seq == s) {
                return self.remove_entry(k);
            }
        }
        false
    }

    fn insert(
        &mut self,
        reader_id: u64,
        kind: u8,
        block_idx: usize,
        data: CachedBlock,
        item_bytes: usize,
    ) {
        let key = (reader_id, kind, block_idx);
        self.remove_entry(key);
        if item_bytes > self.max_seg_bytes || item_bytes > self.max_total_bytes {
            return;
        }
        while self
            .seg_usage
            .get(&reader_id)
            .is_some_and(|s| s.kind_slots(kind) >= self.max_seg_kind_slots)
        {
            if !self.evict_oldest_in_segment(reader_id, Some(kind)) {
                break;
            }
        }
        while self
            .seg_usage
            .get(&reader_id)
            .is_some_and(|s| s.total_bytes.saturating_add(item_bytes) > self.max_seg_bytes)
        {
            if !self.evict_oldest_in_segment(reader_id, None) {
                break;
            }
        }
        while self.total_bytes.saturating_add(item_bytes) > self.max_total_bytes {
            if !self.evict_global_oldest() {
                break;
            }
        }
        if self.total_bytes.saturating_add(item_bytes) > self.max_total_bytes {
            return;
        }
        self.next_seq = self.next_seq.saturating_add(1);
        let seq = self.next_seq;
        self.total_bytes = self.total_bytes.saturating_add(item_bytes);
        let seg = self.seg_usage.entry(reader_id).or_default();
        seg.total_bytes = seg.total_bytes.saturating_add(item_bytes);
        if kind == BLOCK_KIND_EVENT {
            seg.event_slots += 1;
        } else {
            seg.player_slots += 1;
        }
        seg.keys.push((kind, block_idx));
        self.map.insert(
            key,
            CachedEntry {
                data,
                bytes: item_bytes,
                seq,
            },
        );
        self.lru_queue.push_back((key, seq));
        self.maybe_compact_queue();
    }

    fn insert_events(&mut self, reader_id: u64, block_idx: usize, data: Arc<[EventV2Rec]>) {
        let bytes = data.len().saturating_mul(std::mem::size_of::<EventV2Rec>());
        self.insert(reader_id, BLOCK_KIND_EVENT, block_idx, CachedBlock::Events(data), bytes);
    }

    fn insert_players(&mut self, reader_id: u64, block_idx: usize, data: Arc<[PlayerHandRec]>) {
        let bytes = data.len().saturating_mul(std::mem::size_of::<PlayerHandRec>());
        self.insert(reader_id, BLOCK_KIND_PLAYER, block_idx, CachedBlock::Players(data), bytes);
    }

    fn remove_segment(&mut self, reader_id: u64) {
        if let Some(seg) = self.seg_usage.remove(&reader_id) {
            for (kind, block_idx) in seg.keys {
                if let Some(old) = self.map.remove(&(reader_id, kind, block_idx)) {
                    self.total_bytes = self.total_bytes.saturating_sub(old.bytes);
                }
            }
            self.maybe_compact_queue();
        }
    }
}

static GLOBAL_BLOCK_CACHE: OnceLock<Mutex<BlockCache>> = OnceLock::new();

#[inline]
fn global_block_cache() -> &'static Mutex<BlockCache> {
    GLOBAL_BLOCK_CACHE.get_or_init(|| {
        Mutex::new(BlockCache::new(
            GLOBAL_LRU_MAX_BYTES,
            BLOCK_LRU_MAX_BYTES_PER_SEG,
            BLOCK_LRU_SLOTS,
        ))
    })
}

#[inline]
fn remove_segment_from_global_cache(reader_id: u64) {
    if let Some(cache) = GLOBAL_BLOCK_CACHE.get() {
        if let Ok(mut guard) = cache.lock() {
            guard.remove_segment(reader_id);
        }
    }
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

struct LoadedPlayerWindow<'a> {
    base_pos: usize,
    recs: &'a [PlayerHandRec],
    prev_base: usize,
    prev_recs: &'a [PlayerHandRec],
}

enum HandPlayersView<'a> {
    Cached(&'a MmapFile),
    Ephemeral(MmapFile),
    Absent,
}

impl<'a> HandPlayersView<'a> {
    #[inline]
    fn as_slices(&self, n_hands: usize) -> Option<(&[u64], &[u32])> {
        let mm = match self {
            HandPlayersView::Cached(mm) => *mm,
            HandPlayersView::Ephemeral(mm) => mm,
            HandPlayersView::Absent => return None,
        };
        let bytes = mm.as_bytes();
        let offsets_end = 24 + (n_hands + 1) * 8;
        if offsets_end > bytes.len() {
            return None;
        }
        let offsets: &[u64] = bytemuck::cast_slice(&bytes[24..offsets_end]);
        let positions: &[u32] = bytemuck::cast_slice(&bytes[offsets_end..]);
        Some((offsets, positions))
    }
}

/// Read-only reader over an immutable v1, v2, or v3 segment directory (`segments/seg_XXXXXX/`).
/// Metadata indices stay memory-mapped while compressed `.zst` payloads use positional file I/O
/// so large 500M+ hand databases keep minimal kernel WorkingSet and page-table overhead.
pub struct SegmentReader {
    // A segment number or file name can be reused after closing and replacing a DB.
    // Only the lifetime of this reader identifies one immutable set of event blocks.
    reader_id: u64,
    dir: PathBuf,
    header: SegmentHeader,
    segment_binding: Option<SegmentBinding>,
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
    csr_validated: OnceLock<std::result::Result<(), String>>,
    csr_integrity_validated: OnceLock<std::result::Result<bool, String>>,
    full_zst_integrity_verified: OnceLock<bool>,
    player_block_hashes: OnceLock<Option<Arc<[u64]>>>,
    actual_hands_full_hash: OnceLock<std::result::Result<u64, String>>,
    no_hp_fallback_validated: OnceLock<std::result::Result<(), String>>,
    legacy_csr_checked_pids: RwLock<HashSet<u64>>,
    legacy_csr_endpoints_validated: OnceLock<std::result::Result<(), String>>,
    all_players_stream_validated: OnceLock<std::result::Result<(), String>>,
    events_binding_verified: OnceLock<std::result::Result<(), String>>,
    raw_binding_verified: OnceLock<std::result::Result<(), String>>,
    validated_legacy_peer_pids: RwLock<HashSet<u64>>,
    accounting_ext: OnceLock<
        std::result::Result<Option<(u64, HashMap<u64, crate::meta::HandAccountingExt>)>, String>,
    >,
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
        let binding_path = dir.join("segment_binding.bin");
        let segment_binding = match fs::read(&binding_path) {
            Ok(bytes) => {
                let b = parse_segment_binding_bytes(&bytes, &binding_path)?;
                validate_segment_binding_against_payload(
                    &b,
                    &header,
                    &binding_path,
                )?;
                Some(b)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        };

        static NEXT_READER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        Ok(Self {
            reader_id: NEXT_READER.fetch_add(1, Ordering::Relaxed),
            dir,
            header,
            segment_binding,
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
            csr_validated: OnceLock::new(),
            csr_integrity_validated: OnceLock::new(),
            full_zst_integrity_verified: OnceLock::new(),
            player_block_hashes: OnceLock::new(),
            actual_hands_full_hash: OnceLock::new(),
            no_hp_fallback_validated: OnceLock::new(),
            legacy_csr_checked_pids: RwLock::new(HashSet::new()),
            legacy_csr_endpoints_validated: OnceLock::new(),
            all_players_stream_validated: OnceLock::new(),
            events_binding_verified: OnceLock::new(),
            raw_binding_verified: OnceLock::new(),
            validated_legacy_peer_pids: RwLock::new(HashSet::new()),
            accounting_ext: OnceLock::new(),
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
    pub fn segment_binding(&self) -> Option<SegmentBinding> {
        self.segment_binding
    }

    #[inline]
    pub fn has_payload_binding(&self) -> bool {
        self.segment_binding
            .is_some_and(|b| (b.flags & SEGMENT_BINDING_FLAG_HAS_PAYLOAD_HASHES) != 0)
    }

    pub(crate) fn checked_room_hand_ids_slice(&self) -> Result<Option<&[u64]>> {
        let mm_opt = if let Some(cached) = self.room_hand_ids_mmap.get() {
            cached.as_ref()
        } else {
            let path = self.dir.join("room_hand_ids.bin");
            match MmapFile::open(&path) {
                Ok(mm) => {
                    let expected =
                        (self.header.n_hands as usize).saturating_mul(std::mem::size_of::<u64>());
                    if mm.as_bytes().len() != expected
                        || bytemuck::try_cast_slice::<u8, u64>(mm.as_bytes()).is_err()
                    {
                        return Err(StorageError::Corrupt {
                            path,
                            detail: format!(
                                "segment {} room_hand_ids.bin len {} != expected {expected}",
                                self.header.segment_id,
                                mm.as_bytes().len()
                            ),
                        });
                    }
                    let _ = self.has_room_hand_ids_cache.set(true);
                    let _ = self.room_hand_ids_mmap.set(Some(mm));
                    self.room_hand_ids_mmap.get().and_then(|o| o.as_ref())
                }
                Err(StorageError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => {
                    let _ = self.has_room_hand_ids_cache.set(false);
                    let _ = self.room_hand_ids_mmap.set(None);
                    None
                }
                Err(e) => return Err(e),
            }
        };
        Ok(mm_opt.map(|mm| bytemuck::cast_slice(mm.as_bytes())))
    }

    pub(crate) fn compute_actual_hands_full_hash(&self) -> Result<u64> {
        let res = self.actual_hands_full_hash.get_or_init(|| {
            let room_ids = self
                .checked_room_hand_ids_slice()
                .map_err(|e| e.to_string())?;
            Ok(compute_hands_full_hash(self.hands(), room_ids))
        });
        match res {
            Ok(v) => Ok(*v),
            Err(detail) => Err(StorageError::Corrupt {
                path: self.dir.join("room_hand_ids.bin"),
                detail: detail.clone(),
            }),
        }
    }

    pub fn validate_hands_binding(&self) -> Result<()> {
        if let Some(sb) = self.segment_binding {
            let actual = self.compute_actual_hands_full_hash()?;
            if actual != sb.hands_hash {
                return Err(StorageError::Corrupt {
                    path: self.dir.join("segment_binding.bin"),
                    detail: format!(
                        "segment {} segment_binding.bin hands_hash mismatch",
                        self.header.segment_id
                    ),
                });
            }
        }
        Ok(())
    }

    pub fn compute_actual_player_hands_logical_hash(&self) -> Result<u64> {
        let mut h = xxhash_rust::xxh3::Xxh3::new();
        h.update(&self.header.n_player_hands.to_le_bytes());
        let mut count = 0u64;
        self.try_for_each_all_player_hands(|rec| {
            h.update(bytemuck::bytes_of(&rec));
            count = count.saturating_add(1);
        })?;
        if count != self.header.n_player_hands {
            return Err(StorageError::Corrupt {
                path: self.dir.join("player_hands.zst"),
                detail: format!(
                    "segment {} player_hands record count {count} != header {}",
                    self.header.segment_id, self.header.n_player_hands
                ),
            });
        }
        Ok(h.digest())
    }

    pub fn compute_actual_events_logical_hash(&self) -> Result<u64> {
        let mut h = xxhash_rust::xxh3::Xxh3::new();
        h.update(&self.header.n_events.to_le_bytes());
        let mut ev_buf: Vec<EventV2Rec> = Vec::new();
        let mut total_ev = 0u64;
        for blk_idx in 0..self.event_block_count() {
            let Some((_, _, _, len)) = self.read_event_block_into_unchecked(blk_idx, &mut ev_buf)?
            else {
                break;
            };
            if len > 0 {
                h.update(bytemuck::cast_slice(&ev_buf[..len]));
                total_ev = total_ev.saturating_add(len as u64);
            }
        }
        if total_ev != self.header.n_events {
            return Err(StorageError::Corrupt {
                path: self.dir.join("events.zst"),
                detail: format!(
                    "segment {} event count {total_ev} != header {}",
                    self.header.segment_id, self.header.n_events
                ),
            });
        }
        Ok(h.digest())
    }

    pub fn compute_actual_raw_logical_hash(&self) -> Result<u64> {
        let mut h = xxhash_rust::xxh3::Xxh3::new();
        h.update(&self.header.n_hands.to_le_bytes());
        h.update(&[u8::from(self.has_raw_text)]);
        if self.has_raw_text {
            let idx = self.raw_index_checked()?;
            if idx.len() != (self.header.n_hands as usize) {
                return Err(StorageError::Corrupt {
                    path: self.dir.join("raw_index.bin"),
                    detail: format!(
                        "segment {} raw_index.bin len {} != n_hands {}",
                        self.header.segment_id,
                        idx.len(),
                        self.header.n_hands
                    ),
                });
            }
            let mut cur_blk: Option<(u64, u32, u32, Vec<u8>)> = None;
            for entry in idx {
                if entry.raw_len == 0 {
                    h.update(&0u32.to_le_bytes());
                    continue;
                }
                let blk = match cur_blk {
                    Some((off, clen, ulen, ref buf))
                        if off == entry.block_offset
                            && clen == entry.block_compressed_len
                            && ulen == entry.block_uncompressed_len =>
                    {
                        buf.as_slice()
                    }
                    _ => {
                        let decompressed = self.decompress_raw_block(entry)?;
                        cur_blk = Some((
                            entry.block_offset,
                            entry.block_compressed_len,
                            entry.block_uncompressed_len,
                            decompressed,
                        ));
                        cur_blk.as_ref().unwrap().3.as_slice()
                    }
                };
                let raw_str = slice_raw_str(blk, entry, &self.dir)?;
                let raw_bytes = raw_str.as_bytes();
                h.update(&(raw_bytes.len() as u32).to_le_bytes());
                h.update(raw_bytes);
            }
        }
        Ok(h.digest())
    }

    /// Verifies `events.zst` / `events.bin` against `PDBIND02::events_logical_hash` once per segment
    /// when payload hashes are bound; O(1) no-op for legacy unbound segments.
    pub fn ensure_events_binding_valid(&self) -> Result<()> {
        if !self.has_payload_binding() {
            return Ok(());
        }
        let Some(sb) = self.segment_binding else {
            return Ok(());
        };
        let res = self.events_binding_verified.get_or_init(|| {
            if (sb.flags & SEGMENT_BINDING_FLAG_HAS_EVENTS_ZST_HASH) != 0 {
                if let SegmentPayload::V2 {
                    events_zst_file,
                    events_zst_len,
                    event_blocks_mmap,
                    ..
                } = &self.payload
                {
                    let zst_content_hash = hash_file_xxh3(
                        events_zst_file,
                        *events_zst_len,
                        &self.dir,
                        "events.zst",
                    )
                    .map_err(|e| e.to_string())?;
                    let actual_digest = compute_events_zst_digest(
                        event_blocks_mmap.as_bytes(),
                        *events_zst_len,
                        zst_content_hash,
                    );
                    if actual_digest == sb.events_zst_hash {
                        return Ok(());
                    }
                }
            }
            let actual = self
                .compute_actual_events_logical_hash()
                .map_err(|e| e.to_string())?;
            if actual != sb.events_logical_hash {
                return Err(format!(
                    "segment {} segment_binding.bin events_logical_hash mismatch",
                    self.header.segment_id
                ));
            }
            Ok(())
        });
        match res {
            Ok(()) => Ok(()),
            Err(detail) => Err(StorageError::Corrupt {
                path: self.dir.join("segment_binding.bin"),
                detail: detail.clone(),
            }),
        }
    }

    /// Verifies `raw_blocks.zst` / `raw_index.bin` (or `--no-raw` state) against
    /// `PDBIND02::raw_logical_hash` once per segment; O(1) no-op for legacy unbound segments.
    pub fn ensure_raw_binding_valid(&self) -> Result<()> {
        if !self.has_payload_binding() {
            return Ok(());
        }
        let Some(sb) = self.segment_binding else {
            return Ok(());
        };
        let res = self.raw_binding_verified.get_or_init(|| {
            let actual = self
                .compute_actual_raw_logical_hash()
                .map_err(|e| e.to_string())?;
            if actual != sb.raw_logical_hash {
                return Err(format!(
                    "segment {} segment_binding.bin raw_logical_hash mismatch",
                    self.header.segment_id
                ));
            }
            Ok(())
        });
        match res {
            Ok(()) => Ok(()),
            Err(detail) => Err(StorageError::Corrupt {
                path: self.dir.join("segment_binding.bin"),
                detail: detail.clone(),
            }),
        }
    }

    /// Re-verify `player_hands` logical hash against `PDBIND02` for legacy v1 payload-bound
    /// segments lacking `player_hands.zst` integrity metadata (fast sequential check on v1 mmap).
    pub fn check_v1_player_hands_binding(&self) -> Result<()> {
        if self.is_v2() || !self.has_payload_binding() {
            return Ok(());
        }
        let Some(sb) = self.segment_binding else {
            return Ok(());
        };
        let actual = self.compute_actual_player_hands_logical_hash()?;
        if actual != sb.player_hands_logical_hash {
            return Err(StorageError::Corrupt {
                path: self.dir.join("player_hands.bin"),
                detail: format!(
                    "segment {} player_hands_logical_hash mismatch vs segment_binding.bin",
                    self.header.segment_id
                ),
            });
        }
        Ok(())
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

    fn parse_accounting_ext_bytes(
        segment_id: u32,
        bytes: &[u8],
    ) -> std::result::Result<(u64, HashMap<u64, crate::meta::HandAccountingExt>), String> {
        if bytes.len() < 16 || bytes[0..4] != ACCOUNTING_EXT_MAGIC {
            return Err(format!(
                "segment {segment_id} invalid accounting_ext.bin magic/header"
            ));
        }
        let ver = u32::from_le_bytes(bytes[4..8].try_into().unwrap());
        let cnt = u32::from_le_bytes(bytes[8..12].try_into().unwrap()) as usize;
        let mut map = HashMap::with_capacity(cnt);
        if ver == ACCOUNTING_EXT_VERSION_V1 {
            let expected_len =
                16usize.saturating_add(cnt.saturating_mul(ACCOUNTING_EXT_RECORD_LEN_V1));
            if bytes.len() != expected_len {
                return Err(format!(
                    "segment {segment_id} truncated or padded accounting_ext.bin v1 (len={}, expected {expected_len})",
                    bytes.len()
                ));
            }
            for idx in 0..cnt {
                let off = 16 + idx * ACCOUNTING_EXT_RECORD_LEN_V1;
                let uid = u64::from_le_bytes(bytes[off..off + 8].try_into().unwrap());
                let splash_fee_units =
                    i64::from_le_bytes(bytes[off + 8..off + 16].try_into().unwrap());
                let splash_dropped_units =
                    i64::from_le_bytes(bytes[off + 16..off + 24].try_into().unwrap());
                let jackpot_units =
                    i64::from_le_bytes(bytes[off + 24..off + 32].try_into().unwrap());
                let cashout_fee_units =
                    i64::from_le_bytes(bytes[off + 32..off + 40].try_into().unwrap());
                map.insert(
                    uid,
                    crate::meta::HandAccountingExt {
                        splash_fee_units,
                        splash_dropped_units,
                        jackpot_units,
                        cashout_fee_units,
                        declared_net_layers: Vec::new(),
                    },
                );
            }
        } else if ver == ACCOUNTING_EXT_VERSION_V2 {
            let mut off = 16usize;
            for _ in 0..cnt {
                if off + ACCOUNTING_EXT_RECORD_BASE_V2 > bytes.len() {
                    return Err(format!(
                        "segment {segment_id} truncated accounting_ext.bin v2"
                    ));
                }
                let uid = u64::from_le_bytes(bytes[off..off + 8].try_into().unwrap());
                let splash_fee_units =
                    i64::from_le_bytes(bytes[off + 8..off + 16].try_into().unwrap());
                let splash_dropped_units =
                    i64::from_le_bytes(bytes[off + 16..off + 24].try_into().unwrap());
                let jackpot_units =
                    i64::from_le_bytes(bytes[off + 24..off + 32].try_into().unwrap());
                let cashout_fee_units =
                    i64::from_le_bytes(bytes[off + 32..off + 40].try_into().unwrap());
                let n_layers = bytes[off + 40] as usize;
                if bytes[off + 41..off + 48] != [0u8; 7]
                    || n_layers > ACCOUNTING_EXT_MAX_DECLARED_LAYERS
                {
                    return Err(format!(
                        "segment {segment_id} corrupt accounting_ext.bin v2 layer header"
                    ));
                }
                off += ACCOUNTING_EXT_RECORD_BASE_V2;
                let layers_bytes = n_layers * 8;
                if off + layers_bytes > bytes.len() {
                    return Err(format!(
                        "segment {segment_id} truncated accounting_ext.bin v2 layers"
                    ));
                }
                let mut declared_net_layers = Vec::with_capacity(n_layers);
                for l in 0..n_layers {
                    let lo = off + l * 8;
                    declared_net_layers
                        .push(i64::from_le_bytes(bytes[lo..lo + 8].try_into().unwrap()));
                }
                off += layers_bytes;
                map.insert(
                    uid,
                    crate::meta::HandAccountingExt {
                        splash_fee_units,
                        splash_dropped_units,
                        jackpot_units,
                        cashout_fee_units,
                        declared_net_layers,
                    },
                );
            }
            if off != bytes.len() {
                return Err(format!(
                    "segment {segment_id} trailing bytes in accounting_ext.bin v2 (off={off}, len={})",
                    bytes.len()
                ));
            }
        } else {
            return Err(format!(
                "segment {segment_id} unsupported accounting_ext.bin version {ver}"
            ));
        }
        let hash = xxhash_rust::xxh3::xxh3_64(bytes);
        Ok((hash, map))
    }

    fn load_accounting_ext_cached(
        &self,
    ) -> Result<Option<(u64, &HashMap<u64, crate::meta::HandAccountingExt>)>> {
        let path = self.dir.join("accounting_ext.bin");
        let res = self.accounting_ext.get_or_init(|| {
            let bytes = match fs::read(&path) {
                Ok(b) => b,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(e) => return Err(format!("io error reading accounting_ext.bin: {e}")),
            };
            Self::parse_accounting_ext_bytes(self.header.segment_id, &bytes).map(Some)
        });
        match res {
            Ok(Some((h, map))) => Ok(Some((*h, map))),
            Ok(None) => Ok(None),
            Err(detail) => Err(StorageError::Corrupt {
                path,
                detail: detail.clone(),
            }),
        }
    }

    pub(crate) fn verify_accounting_ext_on_disk(&self, expected: Option<u64>) -> Result<Option<u64>> {
        let path = self.dir.join("accounting_ext.bin");
        match fs::read(&path) {
            Ok(bytes) => {
                let Some(exp) = expected else {
                    return Err(StorageError::Corrupt {
                        path,
                        detail: format!(
                            "segment {} unexpected staged accounting_ext.bin",
                            self.header.segment_id
                        ),
                    });
                };
                let (actual, _) = Self::parse_accounting_ext_bytes(self.header.segment_id, &bytes)
                    .map_err(|detail| StorageError::Corrupt {
                        path: path.clone(),
                        detail,
                    })?;
                if actual != exp {
                    return Err(StorageError::Corrupt {
                        path,
                        detail: format!(
                            "segment {} staged accounting_ext.bin hash mismatch ({actual:016x} != expected {exp:016x})",
                            self.header.segment_id
                        ),
                    });
                }
                Ok(Some(actual))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if let Some(exp) = expected {
                    Err(StorageError::Corrupt {
                        path,
                        detail: format!(
                            "segment {} missing required staged accounting_ext.bin (expected {exp:016x})",
                            self.header.segment_id
                        ),
                    })
                } else {
                    Ok(None)
                }
            }
            Err(e) => Err(e.into()),
        }
    }

    pub(crate) fn accounting_ext_hash(&self) -> Result<Option<u64>> {
        Ok(self.load_accounting_ext_cached()?.map(|(h, _)| h))
    }

    pub(crate) fn accounting_ext_for(
        &self,
        hand_uid: u64,
    ) -> Result<Option<crate::meta::HandAccountingExt>> {
        Ok(self
            .load_accounting_ext_cached()?
            .and_then(|(_, map)| map.get(&hand_uid).cloned()))
    }

    /// Checked zero-copy view of `hand_players.idx` `(offsets, positions)` when present on disk.
    /// Returns `Ok(None)` strictly when `hand_players.idx` does not exist (legacy v1 segment), and
    /// propagates `StorageError::Corrupt` / `Io` if the index file exists on disk but fails validation.
    #[inline]
    pub fn checked_hand_players_index(&self) -> Result<Option<(&[u64], &[u32])>> {
        self.ensure_csr_integrity()?;
        let hp_mm = if let Some(cached) = self.hand_players_mmap.get() {
            match cached.as_ref() {
                Some(mm) => mm,
                None => return Ok(None),
            }
        } else {
            let hp_path = self.dir.join("hand_players.idx");
            match MmapFile::open(&hp_path) {
                Ok(mm) => {
                    if !validate_hand_players_mmap(
                        &mm,
                        self.header.n_hands as usize,
                        self.header.n_player_hands as usize,
                    ) {
                        return Err(StorageError::Corrupt {
                            path: hp_path,
                            detail: format!(
                                "segment {} corrupt hand_players.idx header/length/offsets",
                                self.header.segment_id
                            ),
                        });
                    }
                    let _ = self.hand_players_mmap.set(Some(mm));
                    match self.hand_players_mmap.get().and_then(|c| c.as_ref()) {
                        Some(mm) => mm,
                        None => {
                            return Err(StorageError::Corrupt {
                                path: hp_path,
                                detail: format!(
                                    "segment {} corrupt hand_players.idx state",
                                    self.header.segment_id
                                ),
                            });
                        }
                    }
                }
                Err(StorageError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => {
                    let _ = self.hand_players_mmap.set(None);
                    return Ok(None);
                }
                Err(e) => return Err(e),
            }
        };
        let bytes = hp_mm.as_bytes();
        let n_hands = self.header.n_hands as usize;
        let offsets_end = 24 + (n_hands + 1) * 8;
        if offsets_end > bytes.len() {
            return Err(StorageError::Corrupt {
                path: self.dir.join("hand_players.idx"),
                detail: format!("segment {} hand_players.idx truncated", self.header.segment_id),
            });
        }
        let offsets: &[u64] = bytemuck::cast_slice(&bytes[24..offsets_end]);
        let positions: &[u32] = bytemuck::cast_slice(&bytes[offsets_end..]);
        Ok(Some((offsets, positions)))
    }

    /// Ephemeral zero-permanent-RAM view of `hand_players.idx` for bulk player scans:
    /// reuses `hand_players_mmap` if already cached, otherwise validates and drops the mmap after the call.
    fn checked_hand_players_ephemeral(&self) -> Result<HandPlayersView<'_>> {
        self.ensure_csr_integrity()?;
        if let Some(cached) = self.hand_players_mmap.get() {
            return Ok(match cached.as_ref() {
                Some(mm) => HandPlayersView::Cached(mm),
                None => HandPlayersView::Absent,
            });
        }
        let hp_path = self.dir.join("hand_players.idx");
        match MmapFile::open(&hp_path) {
            Ok(mm) => {
                if !validate_hand_players_mmap(
                    &mm,
                    self.header.n_hands as usize,
                    self.header.n_player_hands as usize,
                ) {
                    return Err(StorageError::Corrupt {
                        path: hp_path,
                        detail: format!(
                            "segment {} corrupt hand_players.idx header/length/offsets",
                            self.header.segment_id
                        ),
                    });
                }
                Ok(HandPlayersView::Ephemeral(mm))
            }
            Err(StorageError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => {
                let _ = self.hand_players_mmap.set(None);
                Ok(HandPlayersView::Absent)
            }
            Err(e) => Err(e),
        }
    }

    /// Direct zero-copy view of `hand_players.idx` `(offsets, positions)` when present (lazily mapped on first use).
    /// Transient I/O / mmap errors are NOT permanently cached in `OnceLock`.
    #[inline]
    pub fn hand_players_index(&self) -> Option<(&[u64], &[u32])> {
        self.checked_hand_players_index().ok().flatten()
    }

    /// Returns `true` if `hand_players.idx` exists for this segment (zero mmap page faults).
    #[inline]
    pub fn has_hand_players_idx(&self) -> bool {
        if let Some(opt) = self.hand_players_mmap.get() {
            return opt.is_some();
        }
        self.dir.join("hand_players.idx").exists()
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

    /// Returns the full validated mmap slice of `tournament_hashes.bin` if present, caching once per segment.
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
        mm_opt.map(|mm| bytemuck::cast_slice(mm.as_bytes()))
    }

    /// O(1) lookup of the precomputed 64-bit `tournament_hash` for `local_idx` (`0` when cash/absent).
    /// Lazily maps `tournament_hashes.bin` on first access; transient I/O errors are never cached forever.
    #[inline]
    pub fn tournament_hash(&self, local_idx: u32) -> u64 {
        self.tournament_hashes_slice()
            .and_then(|hashes| hashes.get(local_idx as usize).copied())
            .unwrap_or(0)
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
        self.ensure_events_binding_valid()?;
        self.read_event_block_into_unchecked(block_idx, buf)
    }

    fn read_event_block_into_unchecked(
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
        self.ensure_events_binding_valid()?;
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
        self.ensure_events_binding_valid()?;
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
        self.ensure_csr_integrity()?;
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
        self.ensure_csr_integrity()?;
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
        self.ensure_csr_integrity()?;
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
                                                    self.verify_player_block_hash(b_idx, &blk_buf[..n])?;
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
    pub(crate) fn hands_mmap_arc(&self) -> Option<Arc<Mmap>> {
        self.hands_mmap.clone_arc()
    }

    #[inline]
    pub fn hand(&self, local_idx: u32) -> Option<&HandRec> {
        self.hands().get(local_idx as usize)
    }

    #[inline]
    pub fn player_csr(&self) -> &[PlayerCsrEntry] {
        bytemuck::cast_slice(self.player_csr_mmap.as_bytes())
    }

    /// Returns `true` when `player_csr.idx` contains per-player room tags written by v5.0.100+.
    #[inline]
    pub fn csr_has_room_tags(&self) -> bool {
        self.player_csr()
            .iter()
            .any(|e| (e._pad & 0x8000_0000) != 0)
    }

    /// Returns `true` when every entry in `player_csr.idx` carries a valid room tag bit.
    #[inline]
    pub fn all_csr_have_room_tags(&self) -> bool {
        self.player_csr()
            .iter()
            .all(|e| (e._pad & 0x8000_0000) != 0)
    }

    /// Returns `true` when `csr_integrity.bin` cryptographically verifies the full
    /// `player_hands.zst` payload (or every compressed block after fallback hash verification).
    #[inline]
    pub fn has_full_zst_integrity(&self) -> Result<bool> {
        self.ensure_csr_integrity()?;
        Ok(self.full_zst_integrity_verified.get().copied().unwrap_or(false))
    }

    #[inline]
    fn verify_player_block_hash(&self, block_idx: usize, recs: &[PlayerHandRec]) -> Result<()> {
        let Some(Some(hashes)) = self.player_block_hashes.get() else {
            return Ok(());
        };
        let expected = hashes.get(block_idx).copied().ok_or_else(|| StorageError::Corrupt {
            path: self.dir.join("csr_integrity.bin"),
            detail: format!(
                "segment {} missing block hash for block {block_idx} (n_hashes={})",
                self.header.segment_id,
                hashes.len()
            ),
        })?;
        let actual = xxhash_rust::xxh3::xxh3_64(bytemuck::cast_slice(recs));
        if actual != expected {
            return Err(StorageError::Corrupt {
                path: self.dir.join("player_hands.zst"),
                detail: format!(
                    "segment {} player block {block_idx} content hash mismatch (got 0x{actual:016x}, expected 0x{expected:016x})",
                    self.header.segment_id
                ),
            });
        }
        Ok(())
    }

    /// Lazily validates `player_csr.idx` once per `SegmentReader`: strictly ascending `player_id != 0`,
    /// non-zero `count`, contiguous `offset == running`, and exact sum `== header.n_player_hands`.
    /// Verifies optional `csr_integrity.bin` (`PDCSR001`, `PDCSR002`, or `PDCSR003` with whole-stream + per-block hashes) once per segment.
    /// Returns `Ok(true)` if present and valid, `Ok(false)` if genuinely absent (`NotFound` on legacy segments),
    /// or `Err(StorageError::Corrupt)` if corrupted or mismatched against `player_csr.idx` / `header.n_player_hands`.
    pub fn ensure_csr_integrity(&self) -> Result<bool> {
        let res = self.csr_integrity_validated.get_or_init(|| {
            let path = self.dir.join("csr_integrity.bin");
            let bytes = match fs::read(&path) {
                Ok(b) => b,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    let _ = self.player_block_hashes.set(None);
                    let _ = self.full_zst_integrity_verified.set(false);
                    return Ok(false);
                }
                Err(e) => {
                    return Err(format!(
                        "segment {} csr_integrity.bin read error: {e}",
                        self.header.segment_id
                    ));
                }
            };
            if bytes.len() < 8 {
                return Err(format!(
                    "segment {} csr_integrity.bin invalid len {} (too short)",
                    self.header.segment_id,
                    bytes.len()
                ));
            }
            let magic = &bytes[0..8];
            let csr_bytes = self.player_csr_mmap.as_bytes();
            let actual_hash = xxhash_rust::xxh3::xxh3_64(csr_bytes);
            if magic == CSR_INTEGRITY_MAGIC.as_slice() {
                if bytes.len() != CSR_INTEGRITY_LEN {
                    return Err(format!(
                        "segment {} csr_integrity.bin invalid len {} (expected {CSR_INTEGRITY_LEN})",
                        self.header.segment_id,
                        bytes.len()
                    ));
                }
                let stored_hash = u64::from_le_bytes(bytes[8..16].try_into().unwrap());
                let stored_n_ph = u64::from_le_bytes(bytes[16..24].try_into().unwrap());
                let stored_csr_len = u64::from_le_bytes(bytes[24..32].try_into().unwrap());
                if stored_n_ph != self.header.n_player_hands {
                    return Err(format!(
                        "segment {} csr_integrity.bin n_player_hands {stored_n_ph} != header {}",
                        self.header.segment_id, self.header.n_player_hands
                    ));
                }
                if stored_csr_len != csr_bytes.len() as u64 {
                    return Err(format!(
                        "segment {} csr_integrity.bin csr_len {stored_csr_len} != actual {}",
                        self.header.segment_id,
                        csr_bytes.len()
                    ));
                }
                if stored_hash != actual_hash {
                    return Err(format!(
                        "segment {} csr_integrity.bin hash mismatch (player_csr.idx corrupted)",
                        self.header.segment_id
                    ));
                }
                if self.has_payload_binding() {
                    return Err(format!(
                        "segment {} legacy PDCSR001 cannot satisfy PDBIND02 payload block binding",
                        self.header.segment_id
                    ));
                }
                let _ = self.player_block_hashes.set(None);
                let _ = self.full_zst_integrity_verified.set(false);
                return Ok(true);
            }
            let is_v3 = magic == CSR_INTEGRITY_MAGIC_V3.as_slice();
            if !is_v3 && magic != CSR_INTEGRITY_MAGIC_V2.as_slice() {
                return Err(format!(
                    "segment {} csr_integrity.bin bad magic",
                    self.header.segment_id
                ));
            }
            let hdr_len = if is_v3 {
                CSR_INTEGRITY_V3_HEADER_LEN
            } else {
                CSR_INTEGRITY_V2_HEADER_LEN
            };
            if bytes.len() < hdr_len {
                return Err(format!(
                    "segment {} csr_integrity.bin invalid len {} < {hdr_len}",
                    self.header.segment_id,
                    bytes.len()
                ));
            }
            let stored_hash = u64::from_le_bytes(bytes[8..16].try_into().unwrap());
            let stored_n_ph = u64::from_le_bytes(bytes[16..24].try_into().unwrap());
            let stored_csr_len = u64::from_le_bytes(bytes[24..32].try_into().unwrap());
            let stored_n_blocks_u64 = u64::from_le_bytes(bytes[32..40].try_into().unwrap());
            let stored_blocks_idx_hash = u64::from_le_bytes(bytes[40..48].try_into().unwrap());
            let stored_zst_hash = if is_v3 {
                Some(u64::from_le_bytes(bytes[48..56].try_into().unwrap()))
            } else {
                None
            };
            if stored_n_ph != self.header.n_player_hands {
                return Err(format!(
                    "segment {} csr_integrity.bin n_player_hands {stored_n_ph} != header {}",
                    self.header.segment_id, self.header.n_player_hands
                ));
            }
            if stored_csr_len != csr_bytes.len() as u64 {
                return Err(format!(
                    "segment {} csr_integrity.bin csr_len {stored_csr_len} != actual {}",
                    self.header.segment_id,
                    csr_bytes.len()
                ));
            }
            if stored_hash != actual_hash {
                return Err(format!(
                    "segment {} csr_integrity.bin hash mismatch (player_csr.idx corrupted)",
                    self.header.segment_id
                ));
            }
            let Ok(n_blocks) = usize::try_from(stored_n_blocks_u64) else {
                return Err(format!(
                    "segment {} csr_integrity.bin n_blocks overflow {stored_n_blocks_u64}",
                    self.header.segment_id
                ));
            };
            let Some(expected_len) = n_blocks.checked_mul(8).and_then(|b| hdr_len.checked_add(b)) else {
                return Err(format!(
                    "segment {} csr_integrity.bin len overflow",
                    self.header.segment_id
                ));
            };
            if bytes.len() != expected_len {
                return Err(format!(
                    "segment {} csr_integrity.bin invalid len {} (expected {expected_len})",
                    self.header.segment_id,
                    bytes.len()
                ));
            }
            let mut hashes = Vec::with_capacity(n_blocks);
            for chunk in bytes[hdr_len..].chunks_exact(8) {
                hashes.push(u64::from_le_bytes(chunk.try_into().unwrap()));
            }
            match &self.payload {
                SegmentPayload::V2 {
                    player_hands_zst_file,
                    player_hands_zst_len,
                    player_blocks_mmap,
                    ..
                } => {
                    let blocks: &[PlayerBlockEntry] =
                        bytemuck::cast_slice(player_blocks_mmap.as_bytes());
                    if blocks.len() != n_blocks {
                        return Err(format!(
                            "segment {} csr_integrity.bin block count {n_blocks} != player_blocks.idx {}",
                            self.header.segment_id,
                            blocks.len()
                        ));
                    }
                    let hashes_arc: Arc<[u64]> = Arc::from(hashes);
                    if let Some(sb) = self.segment_binding {
                        if (sb.flags & SEGMENT_BINDING_FLAG_HAS_PAYLOAD_HASHES) != 0
                            && compute_player_blocks_digest(&hashes_arc) != sb.player_blocks_digest
                        {
                            return Err(format!(
                                "segment {} segment_binding.bin player_blocks_digest mismatch against csr_integrity.bin",
                                self.header.segment_id
                            ));
                        }
                    }
                    let _ = self.player_block_hashes.set(Some(Arc::clone(&hashes_arc)));
                    let actual_blocks_idx_hash =
                        xxhash_rust::xxh3::xxh3_64(player_blocks_mmap.as_bytes());
                    let zst_mismatch = if let Some(exp_zst) = stored_zst_hash {
                        let actual_zst = hash_file_xxh3(
                            player_hands_zst_file,
                            *player_hands_zst_len,
                            &self.dir,
                            "player_hands.zst",
                        )
                        .map_err(|e| format!("{e}"))?;
                        actual_zst != exp_zst
                    } else {
                        false
                    };
                    if actual_blocks_idx_hash != stored_blocks_idx_hash || zst_mismatch {
                        let empty_hash = xxhash_rust::xxh3::xxh3_64(&[]);
                        let mut tmp_buf = Vec::new();
                        for (b_idx, block) in blocks.iter().enumerate() {
                            if block.rec_count == 0 {
                                if hashes_arc[b_idx] != empty_hash {
                                    return Err(format!(
                                        "segment {} player block {b_idx} has 0 player-hand rows (empty hash mismatch)",
                                        self.header.segment_id
                                    ));
                                }
                                continue;
                            }
                            self.decompress_player_block_into(b_idx, &mut tmp_buf)
                                .map_err(|e| format!("{e}"))?;
                        }
                        let _ = self.full_zst_integrity_verified.set(true);
                    } else {
                        let _ = self.full_zst_integrity_verified.set(is_v3);
                    }
                }
                SegmentPayload::V1 { .. } => {
                    if n_blocks != 0 {
                        return Err(format!(
                            "segment {} v1 csr_integrity.bin unexpected v2/v3 block count {n_blocks}",
                            self.header.segment_id
                        ));
                    }
                    let _ = self.player_block_hashes.set(None);
                    let _ = self.full_zst_integrity_verified.set(false);
                }
            }
            Ok(true)
        });
        match res {
            Ok(v) => Ok(*v),
            Err(detail) => Err(StorageError::Corrupt {
                path: self.dir.join("csr_integrity.bin"),
                detail: detail.clone(),
            }),
        }
    }

    pub fn ensure_csr_valid(&self) -> Result<()> {
        let _ = self.ensure_csr_integrity()?;
        self.ensure_csr_index_valid()
    }

    /// Validates `player_csr.idx` structure and `segment_binding.csr_semantic_hash` without hashing `player_hands.zst`.
    pub fn ensure_csr_index_valid(&self) -> Result<()> {
        let res = self.csr_validated.get_or_init(|| {
            let bytes = self.player_csr_mmap.as_bytes();
            if bytes.len() % std::mem::size_of::<PlayerCsrEntry>() != 0 {
                return Err(format!(
                    "segment {} player_csr.idx misaligned byte len {}",
                    self.header.segment_id,
                    bytes.len()
                ));
            }
            let Ok(entries) = bytemuck::try_cast_slice::<u8, PlayerCsrEntry>(bytes) else {
                return Err(format!(
                    "segment {} player_csr.idx cast failure",
                    self.header.segment_id
                ));
            };
            let mut prev_pid = 0u64;
            let mut running = 0u64;
            for (i, e) in entries.iter().enumerate() {
                if e.player_id == 0 {
                    return Err(format!(
                        "segment {} player_csr.idx entry {i} has player_id=0",
                        self.header.segment_id
                    ));
                }
                if e.player_id <= prev_pid {
                    return Err(format!(
                        "segment {} player_csr.idx entry {i} out of order ({} after {prev_pid})",
                        self.header.segment_id, e.player_id
                    ));
                }
                if e.count == 0 {
                    return Err(format!(
                        "segment {} player_csr.idx entry {i} (pid={}) has count=0",
                        self.header.segment_id, e.player_id
                    ));
                }
                if e.offset != running {
                    return Err(format!(
                        "segment {} player_csr.idx entry {i} (pid={}) offset {} != expected {running}",
                        self.header.segment_id, e.player_id, e.offset
                    ));
                }
                prev_pid = e.player_id;
                running = match running.checked_add(e.count as u64) {
                    Some(v) => v,
                    None => {
                        return Err(format!(
                            "segment {} player_csr.idx count overflow",
                            self.header.segment_id
                        ));
                    }
                };
            }
            if running != self.header.n_player_hands {
                return Err(format!(
                    "segment {} player_csr.idx total count {running} != header n_player_hands {}",
                    self.header.segment_id, self.header.n_player_hands
                ));
            }
            if let Some(sb) = self.segment_binding {
                let actual_csr = compute_csr_semantic_hash(entries);
                if actual_csr != sb.csr_semantic_hash {
                    return Err(format!(
                        "segment {} segment_binding.bin csr_semantic_hash mismatch",
                        self.header.segment_id
                    ));
                }
            }
            Ok(())
        });
        if let Err(detail) = res {
            return Err(StorageError::Corrupt {
                path: self.dir.join("player_csr.idx"),
                detail: detail.clone(),
            });
        }
        Ok(())
    }

    fn read_player_hand_rec_ephemeral_at(
        &self,
        pos: usize,
        blk_cache: &mut Option<(usize, Vec<PlayerHandRec>)>,
    ) -> Result<PlayerHandRec> {
        match &self.payload {
            SegmentPayload::V1 {
                player_hands_mmap, ..
            } => {
                let all: &[PlayerHandRec] = bytemuck::cast_slice(player_hands_mmap.as_bytes());
                all.get(pos).copied().ok_or_else(|| StorageError::Corrupt {
                    path: self.dir.join("player_hands.bin"),
                    detail: format!(
                        "segment {} v1 player_hands pos {pos} out of bounds ({})",
                        self.header.segment_id,
                        all.len()
                    ),
                })
            }
            SegmentPayload::V2 {
                player_slice_slots,
                all_player_hands_slot,
                ..
            } => {
                if let Some(all) = all_player_hands_slot.get() {
                    return all.get(pos).copied().ok_or_else(|| StorageError::Corrupt {
                        path: self.dir.join("player_hands.zst"),
                        detail: format!(
                            "segment {} cached player_hands pos {pos} out of bounds ({})",
                            self.header.segment_id,
                            all.len()
                        ),
                    });
                }
                let b = pos / PLAYER_BLOCK_RECS;
                let rel = pos % PLAYER_BLOCK_RECS;
                if let Some(existing) = player_slice_slots.get(b).and_then(|s| s.get()) {
                    return existing.get(rel).copied().ok_or_else(|| StorageError::Corrupt {
                        path: self.dir.join("player_hands.zst"),
                        detail: format!(
                            "segment {} cached player block {b} truncated at rel {rel}",
                            self.header.segment_id
                        ),
                    });
                }
                let need_load = blk_cache.as_ref().is_none_or(|(cb, _)| *cb != b);
                if need_load {
                    let mut buf = blk_cache.take().map(|(_, v)| v).unwrap_or_default();
                    let n = self.decompress_player_block_into(b, &mut buf)?;
                    buf.truncate(n);
                    *blk_cache = Some((b, buf));
                }
                blk_cache
                    .as_ref()
                    .and_then(|(_, buf)| buf.get(rel).copied())
                    .ok_or_else(|| StorageError::Corrupt {
                        path: self.dir.join("player_hands.zst"),
                        detail: format!(
                            "segment {} player block {b} missing rel {rel}",
                            self.header.segment_id
                        ),
                    })
            }
        }
    }

    fn verify_legacy_csr_entry_boundaries(
        &self,
        entry: &PlayerCsrEntry,
        blk_cache: &mut Option<(usize, Vec<PlayerHandRec>)>,
    ) -> Result<()> {
        let n_ph = self.header.n_player_hands as usize;
        let start = entry.offset as usize;
        let end = start.checked_add(entry.count as usize).ok_or_else(|| {
            StorageError::Corrupt {
                path: self.dir.join("player_csr.idx"),
                detail: format!(
                    "segment {} CSR range overflow for player {}",
                    self.header.segment_id, entry.player_id
                ),
            }
        })?;
        if end > n_ph || entry.count == 0 {
            return Err(StorageError::Corrupt {
                path: self.dir.join("player_csr.idx"),
                detail: format!(
                    "segment {} invalid CSR range {start}..{end} (n_ph={n_ph})",
                    self.header.segment_id
                ),
            });
        }
        if start > 0 {
            let prev_rec = self.read_player_hand_rec_ephemeral_at(start - 1, blk_cache)?;
            if prev_rec.player_id == entry.player_id {
                return Err(StorageError::Corrupt {
                    path: self.dir.join("player_csr.idx"),
                    detail: format!(
                        "segment {} legacy CSR boundary error: rec[{}] also has player_id={} before offset {start}",
                        self.header.segment_id,
                        start - 1,
                        entry.player_id
                    ),
                });
            }
        }
        if end < n_ph {
            let next_rec = self.read_player_hand_rec_ephemeral_at(end, blk_cache)?;
            if next_rec.player_id == entry.player_id {
                return Err(StorageError::Corrupt {
                    path: self.dir.join("player_csr.idx"),
                    detail: format!(
                        "segment {} legacy CSR boundary error: rec[{end}] also has player_id={} after end",
                        self.header.segment_id, entry.player_id
                    ),
                });
            }
        }
        Ok(())
    }

    fn verify_legacy_csr_entry_endpoints_and_bounds(
        &self,
        entry: &PlayerCsrEntry,
        blk_cache: &mut Option<(usize, Vec<PlayerHandRec>)>,
    ) -> Result<()> {
        self.verify_legacy_csr_entry_endpoints_with(entry, |pos| {
            self.read_player_hand_rec_ephemeral_at(pos, blk_cache)
        })
    }

    pub fn read_player_block_cached<'a>(
        &'a self,
        block_idx: usize,
        block_cache: &'a mut HashMap<(u32, usize), Vec<PlayerHandRec>>,
    ) -> Result<&'a [PlayerHandRec]> {
        const MAX_CACHED_BLOCKS: usize = 96;
        match &self.payload {
            SegmentPayload::V1 { .. } => {
                let start = block_idx.saturating_mul(PLAYER_BLOCK_RECS);
                let all = self.player_hands();
                let end = start.saturating_add(PLAYER_BLOCK_RECS).min(all.len());
                Ok(all.get(start..end).unwrap_or(&[]))
            }
            SegmentPayload::V2 {
                player_slice_slots,
                all_player_hands_slot,
                ..
            } => {
                if let Some(all) = all_player_hands_slot.get() {
                    let start = block_idx.saturating_mul(PLAYER_BLOCK_RECS);
                    let end = start.saturating_add(PLAYER_BLOCK_RECS).min(all.len());
                    return Ok(all.get(start..end).unwrap_or(&[]));
                }
                if let Some(existing) = player_slice_slots.get(block_idx).and_then(|s| s.get()) {
                    return Ok(existing);
                }
                let key = (self.header.segment_id, block_idx);
                if !block_cache.contains_key(&key) {
                    if block_cache.len() >= MAX_CACHED_BLOCKS {
                        block_cache.clear();
                    }
                    let blk = self.decompress_player_block_raw(block_idx)?;
                    block_cache.insert(key, blk);
                }
                Ok(block_cache.get(&key).map(|v| v.as_slice()).unwrap_or(&[]))
            }
        }
    }

    #[inline]
    fn read_player_hand_rec_cached_at(
        &self,
        pos: usize,
        block_cache: &mut HashMap<(u32, usize), Vec<PlayerHandRec>>,
    ) -> Result<PlayerHandRec> {
        let b = pos / PLAYER_BLOCK_RECS;
        let rel = pos % PLAYER_BLOCK_RECS;
        let blk = self.read_player_block_cached(b, block_cache)?;
        blk.get(rel).copied().ok_or_else(|| StorageError::Corrupt {
            path: self.dir.join("player_hands.zst"),
            detail: format!(
                "segment {} player block {b} missing rel {rel}",
                self.header.segment_id
            ),
        })
    }

    #[inline]
    fn is_legacy_peer_pid_validated(&self, pid: u64) -> bool {
        self.validated_legacy_peer_pids
            .read()
            .is_ok_and(|g| g.contains(&pid))
    }

    #[inline]
    pub fn mark_legacy_peer_pid_validated(&self, pid: u64) {
        if let Ok(mut g) = self.validated_legacy_peer_pids.write() {
            if g.len() >= 65_536 {
                g.clear();
            }
            g.insert(pid);
        }
    }

    fn verify_legacy_csr_entry_endpoints_with<F>(
        &self,
        entry: &PlayerCsrEntry,
        mut read_at: F,
    ) -> Result<()>
    where
        F: FnMut(usize) -> Result<PlayerHandRec>,
    {
        let n_ph = self.header.n_player_hands as usize;
        let start = entry.offset as usize;
        let end = start.checked_add(entry.count as usize).ok_or_else(|| {
            StorageError::Corrupt {
                path: self.dir.join("player_csr.idx"),
                detail: format!(
                    "segment {} CSR range overflow for player {}",
                    self.header.segment_id, entry.player_id
                ),
            }
        })?;
        if end > n_ph || entry.count == 0 {
            return Err(StorageError::Corrupt {
                path: self.dir.join("player_csr.idx"),
                detail: format!(
                    "segment {} invalid CSR range {start}..{end} (n_ph={n_ph})",
                    self.header.segment_id
                ),
            });
        }
        if start > 0 {
            let prev_rec = read_at(start - 1)?;
            if prev_rec.player_id == entry.player_id {
                return Err(StorageError::Corrupt {
                    path: self.dir.join("player_csr.idx"),
                    detail: format!(
                        "segment {} legacy CSR boundary error: rec[{}] also has player_id={} before offset {start}",
                        self.header.segment_id,
                        start - 1,
                        entry.player_id
                    ),
                });
            }
        }
        let first_rec = read_at(start)?;
        if first_rec.player_id != entry.player_id {
            return Err(StorageError::Corrupt {
                path: self.dir.join("player_csr.idx"),
                detail: format!(
                    "segment {} legacy CSR mismatch at rec[{start}]: got {} expected {}",
                    self.header.segment_id, first_rec.player_id, entry.player_id
                ),
            });
        }
        if end - 1 > start {
            let last_rec = read_at(end - 1)?;
            if last_rec.player_id != entry.player_id {
                return Err(StorageError::Corrupt {
                    path: self.dir.join("player_csr.idx"),
                    detail: format!(
                        "segment {} legacy CSR mismatch at rec[{}]: got {} expected {}",
                        self.header.segment_id,
                        end - 1,
                        last_rec.player_id,
                        entry.player_id
                    ),
                });
            }
        }
        if end < n_ph {
            let next_rec = read_at(end)?;
            if next_rec.player_id == entry.player_id {
                return Err(StorageError::Corrupt {
                    path: self.dir.join("player_csr.idx"),
                    detail: format!(
                        "segment {} legacy CSR boundary error: rec[{end}] also has player_id={} after end",
                        self.header.segment_id, entry.player_id
                    ),
                });
            }
        }
        Ok(())
    }

    fn verify_legacy_csr_bracket_spotcheck(
        &self,
        entries: &[PlayerCsrEntry],
        ins_idx: usize,
    ) -> Result<()> {
        if entries.is_empty() {
            return Ok(());
        }
        let lo = ins_idx.saturating_sub(1);
        let hi = ins_idx.min(entries.len() - 1);
        let mut blk_cache = None;
        for k in lo..=hi {
            self.verify_legacy_csr_entry_endpoints_and_bounds(&entries[k], &mut blk_cache)?;
        }
        Ok(())
    }

    /// Validated O(log P) lookup on `player_csr.idx`:
    /// - verifies `csr_integrity.bin` digest if present (`OnceLock`-cached per segment);
    /// - small segments (`<= 170` players, <= 1 4KB page): runs full `ensure_csr_valid` once;
    /// - large segments (`> 170` players): Bloom-first pruning + O(log P) binary-search node & neighbor validation;
    /// - legacy segments without `csr_integrity.bin`: validates endpoint & bracket boundaries on disk regardless
    ///   of player count and caches verified `player_id`s per segment (`legacy_csr_checked_pids`).
    #[inline]
    pub fn checked_player_csr_entry(&self, player_id: u64) -> Result<Option<PlayerCsrEntry>> {
        self.checked_player_csr_entry_inner(player_id, None)
    }

    /// Scan-optimized variant of [`Self::checked_player_csr_entry`]: runs all CSR header/order/bounds
    /// checks and absent-PID Bloom bracket spotchecks, deferring found-PID endpoint block I/O to
    /// the caller's immediate boundary-verified full-slice scan.
    #[inline]
    pub fn checked_player_csr_entry_for_scan(
        &self,
        player_id: u64,
    ) -> Result<Option<PlayerCsrEntry>> {
        self.checked_csr_entry_with_fn(player_id, false, true, None)
    }

    #[inline]
    pub fn checked_player_csr_entry_with_cache(
        &self,
        player_id: u64,
        block_cache: &mut HashMap<(u32, usize), Vec<PlayerHandRec>>,
    ) -> Result<Option<PlayerCsrEntry>> {
        self.checked_player_csr_entry_inner(player_id, Some(block_cache))
    }

    fn checked_player_csr_entry_inner(
        &self,
        player_id: u64,
        mut ext_cache: Option<&mut HashMap<(u32, usize), Vec<PlayerHandRec>>>,
    ) -> Result<Option<PlayerCsrEntry>> {
        if let Some(cache) = ext_cache.as_deref_mut() {
            let mut reader = |pos: usize| self.read_player_hand_rec_cached_at(pos, cache);
            self.checked_csr_entry_with_fn(player_id, false, false, Some(&mut reader))
        } else {
            self.checked_csr_entry_with_fn(player_id, false, false, None)
        }
    }

    fn checked_csr_entry_with_fn(
        &self,
        player_id: u64,
        skip_global_cache: bool,
        defer_found_endpoint_io: bool,
        mut ext_read: Option<&mut dyn FnMut(usize) -> Result<PlayerHandRec>>,
    ) -> Result<Option<PlayerCsrEntry>> {
        let has_integ = self.ensure_csr_integrity()?;
        let bytes = self.player_csr_mmap.as_bytes();
        if bytes.len() % std::mem::size_of::<PlayerCsrEntry>() != 0 {
            return Err(StorageError::Corrupt {
                path: self.dir.join("player_csr.idx"),
                detail: format!(
                    "segment {} player_csr.idx misaligned byte len {}",
                    self.header.segment_id,
                    bytes.len()
                ),
            });
        }
        let entries: &[PlayerCsrEntry] =
            bytemuck::try_cast_slice(bytes).map_err(|_| StorageError::Corrupt {
                path: self.dir.join("player_csr.idx"),
                detail: format!(
                    "segment {} player_csr.idx cast failure",
                    self.header.segment_id
                ),
            })?;
        let n_ph = self.header.n_player_hands;
        if entries.is_empty() != (n_ph == 0) {
            return Err(StorageError::Corrupt {
                path: self.dir.join("player_csr.idx"),
                detail: format!(
                    "segment {} player_csr.idx empty={} vs header n_player_hands={n_ph}",
                    self.header.segment_id,
                    entries.is_empty()
                ),
            });
        }
        if entries.is_empty() {
            return Ok(None);
        }
        let already_legacy_checked = || -> bool {
            self.all_players_stream_validated
                .get()
                .is_some_and(|r| r.is_ok())
                || (!skip_global_cache
                    && self
                        .legacy_csr_checked_pids
                        .read()
                        .is_ok_and(|g| g.contains(&player_id)))
        };
        if entries.len() <= 170 {
            self.ensure_csr_valid()?;
            return match entries.binary_search_by_key(&player_id, |e| e.player_id) {
                Ok(idx) => {
                    let e = entries[idx];
                    if !has_integ && !defer_found_endpoint_io && !already_legacy_checked() {
                        if let Some(read_fn) = ext_read.as_deref_mut() {
                            self.verify_legacy_csr_entry_endpoints_with(&e, |pos| read_fn(pos))?;
                        } else {
                            let mut blk_cache = None;
                            self.verify_legacy_csr_entry_endpoints_and_bounds(&e, &mut blk_cache)?;
                        }
                        if !skip_global_cache {
                            if let Ok(mut g) = self.legacy_csr_checked_pids.write() {
                                if g.len() >= 8192 {
                                    g.clear();
                                }
                                g.insert(player_id);
                            }
                        }
                    }
                    Ok(Some(e))
                }
                Err(lo) => {
                    if !has_integ && self.header.bloom_may_contain(player_id) && !already_legacy_checked() {
                        self.verify_legacy_csr_bracket_spotcheck(entries, lo)?;
                        if !skip_global_cache {
                            if let Ok(mut g) = self.legacy_csr_checked_pids.write() {
                                if g.len() >= 8192 {
                                    g.clear();
                                }
                                g.insert(player_id);
                            }
                        }
                    }
                    Ok(None)
                }
            };
        }
        if !self.header.bloom_may_contain(player_id) {
            return Ok(None);
        }

        let csr_path = || self.dir.join("player_csr.idx");
        let seg_id = self.header.segment_id;
        let validate_entry = |e: &PlayerCsrEntry, idx: usize| -> Result<u64> {
            if e.player_id == 0 {
                return Err(StorageError::Corrupt {
                    path: csr_path(),
                    detail: format!("segment {seg_id} player_csr.idx entry {idx} has player_id=0"),
                });
            }
            if e.count == 0 {
                return Err(StorageError::Corrupt {
                    path: csr_path(),
                    detail: format!(
                        "segment {seg_id} player_csr.idx entry {idx} (pid={}) has count=0",
                        e.player_id
                    ),
                });
            }
            let Some(end) = e.offset.checked_add(e.count as u64) else {
                return Err(StorageError::Corrupt {
                    path: csr_path(),
                    detail: format!("segment {seg_id} player_csr.idx offset overflow at entry {idx}"),
                });
            };
            if end > n_ph {
                return Err(StorageError::Corrupt {
                    path: csr_path(),
                    detail: format!(
                        "segment {seg_id} player_csr.idx entry {idx} (pid={}) range {}..{end} exceeds n_player_hands {n_ph}",
                        e.player_id, e.offset
                    ),
                });
            }
            Ok(end)
        };

        let first_end = validate_entry(&entries[0], 0)?;
        if entries[0].offset != 0 {
            return Err(StorageError::Corrupt {
                path: csr_path(),
                detail: format!(
                    "segment {seg_id} player_csr.idx entry 0 offset {} != 0",
                    entries[0].offset
                ),
            });
        }
        let last_idx = entries.len() - 1;
        let last_end = validate_entry(&entries[last_idx], last_idx)?;
        if last_end != n_ph {
            return Err(StorageError::Corrupt {
                path: csr_path(),
                detail: format!(
                    "segment {seg_id} player_csr.idx last entry end {last_end} != header n_player_hands {n_ph}"
                ),
            });
        }
        if entries[0].player_id >= entries[last_idx].player_id || first_end > entries[last_idx].offset
        {
            return Err(StorageError::Corrupt {
                path: csr_path(),
                detail: format!("segment {seg_id} player_csr.idx endpoints out of order or overlapping"),
            });
        }

        let mut lo = 0usize;
        let mut hi = entries.len();
        let mut found: Option<usize> = None;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let mid_e = &entries[mid];
            let mid_end = validate_entry(mid_e, mid)?;
            if lo > 0 {
                let prev_b = &entries[lo - 1];
                if mid_e.player_id <= prev_b.player_id
                    || prev_b
                        .offset
                        .checked_add(prev_b.count as u64)
                        .is_none_or(|pe| pe > mid_e.offset)
                {
                    return Err(StorageError::Corrupt {
                        path: csr_path(),
                        detail: format!(
                            "segment {seg_id} player_csr.idx out of order or overlapping vs left bound at entry {mid}"
                        ),
                    });
                }
            }
            if hi < entries.len() {
                let next_b = &entries[hi];
                if mid_e.player_id >= next_b.player_id || mid_end > next_b.offset {
                    return Err(StorageError::Corrupt {
                        path: csr_path(),
                        detail: format!(
                            "segment {seg_id} player_csr.idx out of order or overlapping vs right bound at entry {mid}"
                        ),
                    });
                }
            }
            match mid_e.player_id.cmp(&player_id) {
                std::cmp::Ordering::Less => lo = mid + 1,
                std::cmp::Ordering::Greater => hi = mid,
                std::cmp::Ordering::Equal => {
                    found = Some(mid);
                    break;
                }
            }
        }

        let anchor = found.unwrap_or_else(|| lo.min(last_idx));
        let w_start = anchor.saturating_sub(1);
        let w_end = (anchor + 1).min(last_idx);
        for k in w_start..=w_end {
            validate_entry(&entries[k], k)?;
        }
        for k in w_start..w_end {
            let cur = &entries[k];
            let nxt = &entries[k + 1];
            let cur_end = cur.offset.checked_add(cur.count as u64);
            if cur.player_id >= nxt.player_id || cur_end != Some(nxt.offset) {
                return Err(StorageError::Corrupt {
                    path: csr_path(),
                    detail: format!(
                        "segment {seg_id} player_csr.idx discontinuity/order error between entries {k} and {}",
                        k + 1
                    ),
                });
            }
        }

        if !has_integ && !already_legacy_checked() {
            if let Some(idx) = found {
                if !defer_found_endpoint_io {
                    if let Some(read_fn) = ext_read.as_deref_mut() {
                        self.verify_legacy_csr_entry_endpoints_with(&entries[idx], |pos| read_fn(pos))?;
                    } else {
                        let mut blk_cache = None;
                        self.verify_legacy_csr_entry_endpoints_and_bounds(&entries[idx], &mut blk_cache)?;
                    }
                    if !skip_global_cache {
                        if let Ok(mut g) = self.legacy_csr_checked_pids.write() {
                            if g.len() >= 8192 {
                                g.clear();
                            }
                            g.insert(player_id);
                        }
                    }
                }
            } else {
                self.verify_legacy_csr_bracket_spotcheck(entries, lo)?;
                if !skip_global_cache {
                    if let Ok(mut g) = self.legacy_csr_checked_pids.write() {
                        if g.len() >= 8192 {
                            g.clear();
                        }
                        g.insert(player_id);
                    }
                }
            }
        }

        Ok(found.map(|i| entries[i]))
    }

    /// For legacy segments lacking `csr_integrity.bin`, verifies every `player_csr.idx` entry's
    /// start/end boundaries against compressed `player_hands` records in a single sequential pass
    /// (`OnceLock`-cached per segment; instant no-op when `csr_integrity.bin` is present).
    pub fn ensure_legacy_csr_endpoints_valid(&self) -> Result<()> {
        if self.ensure_csr_integrity()? {
            return Ok(());
        }
        self.ensure_csr_valid()?;
        let res = self.legacy_csr_endpoints_validated.get_or_init(|| {
            let mut blk_cache = None;
            for entry in self.player_csr() {
                if let Err(err) =
                    self.verify_legacy_csr_entry_endpoints_and_bounds(entry, &mut blk_cache)
                {
                    return Err(err.to_string());
                }
            }
            Ok(())
        });
        if let Err(detail) = res {
            return Err(StorageError::Corrupt {
                path: self.dir.join("player_csr.idx"),
                detail: detail.clone(),
            });
        }
        Ok(())
    }

    /// Streams all `PlayerHandRec` rows in bounded RAM once per segment (`OnceLock`-cached),
    /// validating CSR alignment, `hand_uid`, seat bounds/uniqueness, per-hand player counts,
    /// and bijective `hand_players.idx` references.
    pub fn ensure_all_player_hands_valid_streaming(&self) -> Result<()> {
        self.ensure_csr_valid()?;
        let Some((hp_offsets, hp_positions)) = self.checked_hand_players_index()? else {
            return self.ensure_no_hp_fallback_valid();
        };
        let res = self.all_players_stream_validated.get_or_init(|| {
            let hands = self.hands();
            let csr = self.player_csr();
            let n_ph = self.header.n_player_hands as usize;
            let mut pos_owner = vec![u32::MAX; n_ph];
            for (h_i, hand) in hands.iter().enumerate() {
                let start = hp_offsets.get(h_i).copied().unwrap_or(u64::MAX) as usize;
                let end = hp_offsets.get(h_i + 1).copied().unwrap_or(u64::MAX) as usize;
                if start > end
                    || end > hp_positions.len()
                    || (end - start) != (hand.n_players as usize)
                {
                    return Err(format!(
                        "segment {} corrupt hand_players.idx slice {start}..{end} (len={}) for hand {h_i} (n_players={})",
                        self.header.segment_id,
                        hp_positions.len(),
                        hand.n_players
                    ));
                }
                for &pos_u32 in &hp_positions[start..end] {
                    let pos = pos_u32 as usize;
                    let Some(slot) = pos_owner.get_mut(pos) else {
                        return Err(format!(
                            "segment {} hand_players.idx pos {pos} out of bounds ({n_ph}) for hand {h_i}",
                            self.header.segment_id
                        ));
                    };
                    if *slot != u32::MAX {
                        return Err(format!(
                            "segment {} hand_players.idx duplicate pos {pos} referenced by hands {} and {h_i}",
                            self.header.segment_id, *slot
                        ));
                    }
                    *slot = h_i as u32;
                }
            }

            let mut per_hand: Vec<(u32, u32, u8)> = vec![(0, 0, 0); hands.len()];
            let mut csr_idx = 0usize;
            let mut csr_rem = csr.first().map_or(0usize, |e| e.count as usize);
            let mut seen_hands_for_pid = FastHandDupTracker::new();
            let mut total_recs = 0usize;
            let mut fail_msg: Option<String> = None;
            let mut ph_hasher = self.segment_binding.and_then(|sb| {
                if (sb.flags & SEGMENT_BINDING_FLAG_HAS_PAYLOAD_HASHES) != 0 {
                    let mut h = xxhash_rust::xxh3::Xxh3::new();
                    h.update(&self.header.n_player_hands.to_le_bytes());
                    Some((h, sb.player_hands_logical_hash))
                } else {
                    None
                }
            });

            let scan_res = self.try_for_each_all_player_hands(|rec| {
                if fail_msg.is_some() {
                    return;
                }
                if let Some((ref mut h, _)) = ph_hasher {
                    h.update(bytemuck::bytes_of(&rec));
                }
                while csr_idx < csr.len() && csr_rem == 0 {
                    csr_idx += 1;
                    seen_hands_for_pid.clear();
                    if csr_idx < csr.len() {
                        csr_rem = csr[csr_idx].count as usize;
                    }
                }
                let Some(csr_entry) = csr.get(csr_idx) else {
                    fail_msg = Some(format!(
                        "segment {} player_hands rec past end of CSR (pos {total_recs})",
                        self.header.segment_id
                    ));
                    return;
                };
                if rec.player_id != csr_entry.player_id || rec.player_id == 0 {
                    fail_msg = Some(format!(
                        "segment {} CSR PID mismatch at pos {total_recs}: got {} expected {}",
                        self.header.segment_id, rec.player_id, csr_entry.player_id
                    ));
                    return;
                }
                csr_rem -= 1;

                let h_i = rec.hand_local_idx as usize;
                let Some(hand) = hands.get(h_i) else {
                    fail_msg = Some(format!(
                        "segment {} PlayerHandRec hand_local_idx {} out of bounds (n_hands={})",
                        self.header.segment_id, rec.hand_local_idx, hands.len()
                    ));
                    return;
                };
                if rec.hand_uid != hand.hand_uid {
                    fail_msg = Some(format!(
                        "segment {} PlayerHandRec hand_uid mismatch in hand {h_i}: got {} expected {}",
                        self.header.segment_id, rec.hand_uid, hand.hand_uid
                    ));
                    return;
                }
                if (csr_entry._pad & 0x8000_0000) != 0
                    && hand.room_id != (csr_entry._pad & 0xFF) as u8
                {
                    fail_msg = Some(format!(
                        "segment {} CSR room tag mismatch in hand {h_i} for player_id {}: expected room {}, hand.room_id={}",
                        self.header.segment_id, rec.player_id, csr_entry._pad & 0xFF, hand.room_id
                    ));
                    return;
                }
                if !seen_hands_for_pid.insert(FastHandDupTracker::key(rec.hand_local_idx, rec.seat_idx)) {
                    fail_msg = Some(format!(
                        "segment {} duplicate seat_idx {} for player_id {} in hand {h_i}",
                        self.header.segment_id, rec.seat_idx, rec.player_id
                    ));
                    return;
                }
                let max_sn = max_valid_seat_no(hand);
                if rec.seat_idx >= hand.n_players
                    || rec.seat_idx >= 32
                    || rec.seat_no == 0
                    || rec.seat_no > max_sn
                    || rec.seat_no >= 32
                {
                    fail_msg = Some(format!(
                        "segment {} invalid seat in hand {h_i} (seat_idx={}, seat_no={}, n_players={}, max_sn={max_sn})",
                        self.header.segment_id, rec.seat_idx, rec.seat_no, hand.n_players
                    ));
                    return;
                }
                if pos_owner.get(total_recs).copied() != Some(rec.hand_local_idx) {
                    fail_msg = Some(format!(
                        "segment {} hand_players.idx owner mismatch at pos {total_recs} for hand {h_i}",
                        self.header.segment_id
                    ));
                    return;
                }
                let hp_slot = hp_offsets[h_i] as usize + rec.seat_idx as usize;
                if hp_positions.get(hp_slot).copied() != Some(total_recs as u32) {
                    fail_msg = Some(format!(
                        "segment {} hand_players.idx seat_idx/pos mismatch in hand {h_i} seat_idx {} (expected pos {total_recs})",
                        self.header.segment_id, rec.seat_idx
                    ));
                    return;
                }
                let (ref mut seen_idxs, ref mut seen_nos, ref mut cnt) = per_hand[h_i];
                let idx_bit = 1u32 << (rec.seat_idx as u32);
                if (*seen_idxs & idx_bit) != 0 {
                    fail_msg = Some(format!(
                        "segment {} duplicate seat_idx {} in hand {h_i}",
                        self.header.segment_id, rec.seat_idx
                    ));
                    return;
                }
                *seen_idxs |= idx_bit;
                let no_bit = 1u32 << (rec.seat_no as u32);
                if (*seen_nos & no_bit) != 0 {
                    fail_msg = Some(format!(
                        "segment {} duplicate seat_no {} in hand {h_i}",
                        self.header.segment_id, rec.seat_no
                    ));
                    return;
                }
                *seen_nos |= no_bit;
                *cnt = cnt.saturating_add(1);
                total_recs += 1;
            });
            if let Err(e) = scan_res {
                return Err(format!(
                    "segment {} player_hands decode error: {e}",
                    self.header.segment_id
                ));
            }
            if let Some(msg) = fail_msg {
                return Err(msg);
            }
            if total_recs != n_ph {
                return Err(format!(
                    "segment {} total player_hands {total_recs} != header {}",
                    self.header.segment_id, self.header.n_player_hands
                ));
            }
            for (h_i, (hand, &(_, _, cnt))) in hands.iter().zip(per_hand.iter()).enumerate() {
                if cnt != hand.n_players {
                    return Err(format!(
                        "segment {} player count {cnt} != hand.n_players {} for hand {h_i}",
                        self.header.segment_id, hand.n_players
                    ));
                }
            }
            if let Some((h, expected_ph_hash)) = ph_hasher {
                let actual_ph_hash = h.digest();
                if actual_ph_hash != expected_ph_hash {
                    return Err(format!(
                        "segment {} segment_binding.bin player_hands_logical_hash mismatch (got 0x{actual_ph_hash:016x}, expected 0x{expected_ph_hash:016x})",
                        self.header.segment_id
                    ));
                }
            }
            Ok(())
        });
        if let Err(detail) = res {
            return Err(StorageError::Corrupt {
                path: self.dir.clone(),
                detail: detail.clone(),
            });
        }
        Ok(())
    }

    /// Validates all hands containing `player_id` and all seated peers using `hand_players.idx`
    /// and a caller-supplied `block_cache`. Returns `Ok(false)` when `hand_players.idx` is absent.
    pub(crate) fn validate_pid_hands_with_room_check<F>(
        &self,
        player_id: u64,
        block_cache: &mut HashMap<(u32, usize), Vec<PlayerHandRec>>,
        mut check_room: F,
    ) -> Result<bool>
    where
        F: FnMut(u64, u8) -> bool,
    {
        let has_integ = self.ensure_csr_integrity()?;
        let Some(entry) = self.checked_player_csr_entry_with_cache(player_id, block_cache)? else {
            return Ok(true);
        };
        if entry.count == 0 {
            return Ok(true);
        }
        let hp_view = self.checked_hand_players_ephemeral()?;
        let Some((hp_offsets, hp_positions)) = hp_view.as_slices(self.header.n_hands as usize) else {
            return Ok(false);
        };
        let hands = self.hands();
        let n_ph = self.header.n_player_hands as usize;
        let seg_id = self.header.segment_id;
        let start = entry.offset as usize;
        let end = start.checked_add(entry.count as usize).ok_or_else(|| StorageError::Corrupt {
            path: self.dir.join("player_csr.idx"),
            detail: format!("segment {seg_id} CSR range overflow for player {player_id}"),
        })?;
        if end > n_ph {
            return Err(StorageError::Corrupt {
                path: self.dir.join("player_csr.idx"),
                detail: format!(
                    "segment {seg_id} CSR range {start}..{end} exceeds n_player_hands={n_ph} for player {player_id}"
                ),
            });
        }
        let mut seen_hands = FastHandDupTracker::new();
        for rec_pos in start..end {
            let rec = match &self.payload {
                SegmentPayload::V1 { .. } => {
                    self.player_hands().get(rec_pos).copied().ok_or_else(|| {
                        StorageError::Corrupt {
                            path: self.dir.join("player_hands.bin"),
                            detail: format!(
                                "segment {seg_id} v1 player_hands pos {rec_pos} out of bounds"
                            ),
                        }
                    })?
                }
                SegmentPayload::V2 { .. } => {
                    self.read_player_hand_rec_cached_at(rec_pos, block_cache)?
                }
            };
            if rec.player_id != player_id || rec.player_id == 0 {
                return Err(StorageError::Corrupt {
                    path: self.dir.clone(),
                    detail: format!(
                        "segment {seg_id} CSR player_id mismatch at pos {rec_pos}: got {} expected {player_id}",
                        rec.player_id
                    ),
                });
            }
            let h_i = rec.hand_local_idx as usize;
            let Some(hand) = hands.get(h_i) else {
                return Err(StorageError::Corrupt {
                    path: self.dir.clone(),
                    detail: format!(
                        "segment {seg_id} PlayerHandRec at pos {rec_pos} out-of-bounds hand_local_idx {} (n_hands={})",
                        rec.hand_local_idx,
                        hands.len()
                    ),
                });
            };
            if rec.hand_uid != hand.hand_uid {
                return Err(StorageError::Corrupt {
                    path: self.dir.clone(),
                    detail: format!(
                        "segment {seg_id} PlayerHandRec at pos {rec_pos} UID mismatch: rec.hand_uid={} vs hand.hand_uid={}",
                        rec.hand_uid, hand.hand_uid
                    ),
                });
            }
            if !seen_hands.insert(FastHandDupTracker::key(rec.hand_local_idx, rec.seat_idx)) {
                return Err(StorageError::Corrupt {
                    path: self.dir.clone(),
                    detail: format!(
                        "segment {seg_id} duplicate seat_idx {} for player_id {player_id} in hand {h_i}",
                        rec.seat_idx
                    ),
                });
            }
            if !check_room(player_id, hand.room_id) {
                return Err(StorageError::Corrupt {
                    path: self.dir.clone(),
                    detail: format!(
                        "segment {seg_id} cross-room player_id {player_id} in hand {h_i} (hand.room_id={})",
                        hand.room_id
                    ),
                });
            }
            let p_start = hp_offsets.get(h_i).copied().unwrap_or(u64::MAX) as usize;
            let p_end = hp_offsets.get(h_i + 1).copied().unwrap_or(u64::MAX) as usize;
            if p_start > p_end
                || p_end > hp_positions.len()
                || (p_end - p_start) != (hand.n_players as usize)
            {
                return Err(StorageError::Corrupt {
                    path: self.dir.clone(),
                    detail: format!(
                        "segment {seg_id} corrupt hand_players.idx slice {p_start}..{p_end} for hand {h_i} (n_players={})",
                        hand.n_players
                    ),
                });
            }
            let max_sn = max_valid_seat_no(hand);
            if rec.seat_idx >= hand.n_players
                || rec.seat_idx >= 32
                || rec.seat_no == 0
                || rec.seat_no > max_sn
                || rec.seat_no >= 32
                || hp_positions[p_start + rec.seat_idx as usize] != rec_pos as u32
            {
                return Err(StorageError::Corrupt {
                    path: self.dir.clone(),
                    detail: format!(
                        "segment {seg_id} PlayerHandRec invalid seat/index at pos {rec_pos} for hand {h_i}"
                    ),
                });
            }
            let mut seen_seat_idxs = 0u32;
            let mut seen_seat_nos = 0u32;
            let mut seen_pids = [0u64; 32];
            let mut seen_pid_cnt = 0usize;
            for &peer_pos_u32 in &hp_positions[p_start..p_end] {
                let peer_pos = peer_pos_u32 as usize;
                let peer = match &self.payload {
                    SegmentPayload::V1 { .. } => {
                        self.player_hands().get(peer_pos).copied().ok_or_else(|| {
                            StorageError::Corrupt {
                                path: self.dir.clone(),
                                detail: format!(
                                    "segment {seg_id} v1 peer pos {peer_pos} out of bounds for hand {h_i}"
                                ),
                            }
                        })?
                    }
                    SegmentPayload::V2 { .. } => {
                        self.read_player_hand_rec_cached_at(peer_pos, block_cache)?
                    }
                };
                validate_segment_player_rec(
                    &self.dir,
                    seg_id,
                    hand,
                    rec.hand_local_idx,
                    &peer,
                    &mut seen_seat_idxs,
                    &mut seen_seat_nos,
                    &mut seen_pids,
                    &mut seen_pid_cnt,
                )?;
                if !check_room(peer.player_id, hand.room_id) {
                    return Err(StorageError::Corrupt {
                        path: self.dir.clone(),
                        detail: format!(
                            "segment {seg_id} cross-room peer player_id {} in hand {h_i} (hand.room_id={})",
                            peer.player_id, hand.room_id
                        ),
                    });
                }
                if !has_integ {
                    self.validate_legacy_csr_for_rec_pos_with_cache(
                        peer_pos as u64,
                        peer.player_id,
                        block_cache,
                    )?;
                }
            }
        }
        Ok(true)
    }

    #[inline]
    pub fn validate_legacy_csr_for_rec_pos_with_cache(
        &self,
        pos: u64,
        player_id: u64,
        block_cache: &mut HashMap<(u32, usize), Vec<PlayerHandRec>>,
    ) -> Result<()> {
        let Some(entry) = self.checked_player_csr_entry_with_cache(player_id, block_cache)? else {
            return Err(StorageError::Corrupt {
                path: self.dir.join("player_csr.idx"),
                detail: format!(
                    "segment {} legacy CSR missing entry for seated player_id={player_id} at pos {pos}",
                    self.header.segment_id
                ),
            });
        };
        let end = entry.offset.saturating_add(entry.count as u64);
        if pos < entry.offset || pos >= end {
            return Err(StorageError::Corrupt {
                path: self.dir.join("player_csr.idx"),
                detail: format!(
                    "segment {} legacy CSR range {}..{end} for player_id={player_id} does not cover pos {pos}",
                    self.header.segment_id, entry.offset
                ),
            });
        }
        Ok(())
    }

    #[inline]
    fn validate_legacy_csr_for_rec_pos(&self, pos: u64, player_id: u64) -> Result<()> {
        let Some(entry) = self.checked_player_csr_entry(player_id)? else {
            return Err(StorageError::Corrupt {
                path: self.dir.join("player_csr.idx"),
                detail: format!(
                    "segment {} legacy CSR missing entry for seated player_id={player_id} at pos {pos}",
                    self.header.segment_id
                ),
            });
        };
        let end = entry.offset.saturating_add(entry.count as u64);
        if pos < entry.offset || pos >= end {
            return Err(StorageError::Corrupt {
                path: self.dir.join("player_csr.idx"),
                detail: format!(
                    "segment {} legacy CSR range {}..{end} for player_id={player_id} does not cover pos {pos}",
                    self.header.segment_id, entry.offset
                ),
            });
        }
        Ok(())
    }

    /// Validates all `PlayerHandRec` rows once when `hand_players.idx` is absent on disk.
    pub fn ensure_no_hp_fallback_valid(&self) -> Result<()> {
        self.ensure_csr_valid()?;
        let res = self.no_hp_fallback_validated.get_or_init(|| {
            let hands = self.hands();
            let csr = self.player_csr();
            let mut per_hand: Vec<(u32, u32, u8)> = vec![(0, 0, 0); hands.len()];
            let mut csr_idx = 0usize;
            let mut csr_rem = csr.first().map_or(0usize, |e| e.count as usize);
            let mut seen_hands_for_pid: std::collections::HashSet<(u32, u8)> =
                std::collections::HashSet::new();
            let mut total_recs = 0usize;
            let mut fail_msg: Option<String> = None;
            let mut ph_hasher = self.segment_binding.and_then(|sb| {
                if (sb.flags & SEGMENT_BINDING_FLAG_HAS_PAYLOAD_HASHES) != 0 {
                    let mut h = xxhash_rust::xxh3::Xxh3::new();
                    h.update(&self.header.n_player_hands.to_le_bytes());
                    Some((h, sb.player_hands_logical_hash))
                } else {
                    None
                }
            });

            let scan_res = self.try_for_each_all_player_hands(|rec| {
                if fail_msg.is_some() {
                    return;
                }
                if let Some((ref mut h, _)) = ph_hasher {
                    h.update(bytemuck::bytes_of(&rec));
                }
                while csr_idx < csr.len() && csr_rem == 0 {
                    csr_idx += 1;
                    seen_hands_for_pid.clear();
                    if csr_idx < csr.len() {
                        csr_rem = csr[csr_idx].count as usize;
                    }
                }
                let Some(csr_entry) = csr.get(csr_idx) else {
                    fail_msg = Some(format!(
                        "segment {} fallback rec past end of CSR (pos {total_recs})",
                        self.header.segment_id
                    ));
                    return;
                };
                if rec.player_id != csr_entry.player_id || rec.player_id == 0 {
                    fail_msg = Some(format!(
                        "segment {} fallback CSR PID mismatch at pos {total_recs}: got {} expected {}",
                        self.header.segment_id, rec.player_id, csr_entry.player_id
                    ));
                    return;
                }
                csr_rem -= 1;
                total_recs += 1;

                let h_i = rec.hand_local_idx as usize;
                let Some(hand) = hands.get(h_i) else {
                    fail_msg = Some(format!(
                        "segment {} fallback hand_local_idx {} out of bounds (n_hands={})",
                        self.header.segment_id, rec.hand_local_idx, hands.len()
                    ));
                    return;
                };
                if rec.hand_uid != hand.hand_uid {
                    fail_msg = Some(format!(
                        "segment {} fallback hand_uid mismatch in hand {h_i}: got {} expected {}",
                        self.header.segment_id, rec.hand_uid, hand.hand_uid
                    ));
                    return;
                }
                if (csr_entry._pad & 0x8000_0000) != 0
                    && hand.room_id != (csr_entry._pad & 0xFF) as u8
                {
                    fail_msg = Some(format!(
                        "segment {} fallback CSR room tag mismatch in hand {h_i} for player_id {}: expected room {}, hand.room_id={}",
                        self.header.segment_id, rec.player_id, csr_entry._pad & 0xFF, hand.room_id
                    ));
                    return;
                }
                if !seen_hands_for_pid.insert((rec.hand_local_idx, rec.seat_idx)) {
                    fail_msg = Some(format!(
                        "segment {} fallback duplicate seat_idx {} for player_id {} in hand {h_i}",
                        self.header.segment_id, rec.seat_idx, rec.player_id
                    ));
                    return;
                }
                let max_sn = max_valid_seat_no(hand);
                if rec.seat_idx >= hand.n_players
                    || rec.seat_idx >= 32
                    || rec.seat_no == 0
                    || rec.seat_no > max_sn
                    || rec.seat_no >= 32
                {
                    fail_msg = Some(format!(
                        "segment {} fallback invalid seat in hand {h_i} (seat_idx={}, seat_no={}, n_players={}, max_sn={})",
                        self.header.segment_id, rec.seat_idx, rec.seat_no, hand.n_players, max_sn
                    ));
                    return;
                }
                let (ref mut seen_idxs, ref mut seen_nos, ref mut cnt) = per_hand[h_i];
                let idx_bit = 1u32 << (rec.seat_idx as u32);
                if (*seen_idxs & idx_bit) != 0 {
                    fail_msg = Some(format!(
                        "segment {} fallback duplicate seat_idx {} in hand {h_i}",
                        self.header.segment_id, rec.seat_idx
                    ));
                    return;
                }
                *seen_idxs |= idx_bit;
                let no_bit = 1u32 << (rec.seat_no as u32);
                if (*seen_nos & no_bit) != 0 {
                    fail_msg = Some(format!(
                        "segment {} fallback duplicate seat_no {} in hand {h_i}",
                        self.header.segment_id, rec.seat_no
                    ));
                    return;
                }
                *seen_nos |= no_bit;
                *cnt = cnt.saturating_add(1);
            });
            if let Err(e) = scan_res {
                return Err(format!(
                    "segment {} fallback player_hands decode error: {e}",
                    self.header.segment_id
                ));
            }
            if let Some(msg) = fail_msg {
                return Err(msg);
            }
            if total_recs as u64 != self.header.n_player_hands {
                return Err(format!(
                    "segment {} fallback total player_hands {total_recs} != header {}",
                    self.header.segment_id, self.header.n_player_hands
                ));
            }
            for (h_i, (hand, &(_, _, cnt))) in hands.iter().zip(per_hand.iter()).enumerate() {
                if cnt != hand.n_players {
                    return Err(format!(
                        "segment {} fallback player count {cnt} != hand.n_players {} for hand {h_i}",
                        self.header.segment_id, hand.n_players
                    ));
                }
            }
            if let Some((h, expected_ph_hash)) = ph_hasher {
                let actual_ph_hash = h.digest();
                if actual_ph_hash != expected_ph_hash {
                    return Err(format!(
                        "segment {} fallback segment_binding.bin player_hands_logical_hash mismatch (got 0x{actual_ph_hash:016x}, expected 0x{expected_ph_hash:016x})",
                        self.header.segment_id
                    ));
                }
            }
            Ok(())
        });
        if let Err(detail) = res {
            return Err(StorageError::Corrupt {
                path: self.dir.clone(),
                detail: detail.clone(),
            });
        }
        Ok(())
    }

    #[inline]
    fn peek_loaded_player_rec<'a>(
        &'a self,
        pos: usize,
        window: Option<&LoadedPlayerWindow<'a>>,
    ) -> Option<&'a PlayerHandRec> {
        if let Some(w) = window {
            if pos >= w.base_pos {
                let rel = pos - w.base_pos;
                if rel < w.recs.len() {
                    return Some(&w.recs[rel]);
                }
            }
            if !w.prev_recs.is_empty() && pos >= w.prev_base {
                let rel = pos - w.prev_base;
                if rel < w.prev_recs.len() {
                    return Some(&w.prev_recs[rel]);
                }
            }
        }
        match &self.payload {
            SegmentPayload::V1 {
                player_hands_mmap, ..
            } => {
                let all: &[PlayerHandRec] = bytemuck::cast_slice(player_hands_mmap.as_bytes());
                all.get(pos)
            }
            SegmentPayload::V2 {
                player_slice_slots,
                all_player_hands_slot,
                ..
            } => {
                if let Some(all) = all_player_hands_slot.get() {
                    return all.get(pos);
                }
                let b = pos / PLAYER_BLOCK_RECS;
                let rel = pos % PLAYER_BLOCK_RECS;
                player_slice_slots.get(b)?.get()?.get(rel)
            }
        }
    }

    #[inline]
    fn validate_csr_rec(
        &self,
        rec: &PlayerHandRec,
        rec_pos: usize,
        expected_pid: u64,
        hands: &[HandRec],
        hp_idx: Option<(&[u64], &[u32])>,
    ) -> Result<()> {
        self.validate_csr_rec_with_window(rec, rec_pos, expected_pid, hands, hp_idx, None)
    }

    #[inline]
    fn validate_csr_rec_with_window(
        &self,
        rec: &PlayerHandRec,
        rec_pos: usize,
        expected_pid: u64,
        hands: &[HandRec],
        hp_idx: Option<(&[u64], &[u32])>,
        window: Option<&LoadedPlayerWindow<'_>>,
    ) -> Result<()> {
        if rec.player_id != expected_pid || rec.player_id == 0 {
            return Err(StorageError::Corrupt {
                path: self.dir.clone(),
                detail: format!(
                    "segment {} CSR player_id mismatch at pos {rec_pos}: got {} expected {expected_pid} (hand_local_idx={})",
                    self.header.segment_id, rec.player_id, rec.hand_local_idx
                ),
            });
        }
        let h_i = rec.hand_local_idx as usize;
        let Some(hand) = hands.get(h_i) else {
            return Err(StorageError::Corrupt {
                path: self.dir.clone(),
                detail: format!(
                    "segment {} PlayerHandRec at pos {rec_pos} has out-of-bounds hand_local_idx {} (n_hands={})",
                    self.header.segment_id, rec.hand_local_idx, hands.len()
                ),
            });
        };
        if rec.hand_uid != hand.hand_uid {
            return Err(StorageError::Corrupt {
                path: self.dir.clone(),
                detail: format!(
                    "segment {} PlayerHandRec at pos {rec_pos} UID mismatch: rec.hand_uid={} vs hand.hand_uid={} (hand_local_idx={h_i})",
                    self.header.segment_id, rec.hand_uid, hand.hand_uid
                ),
            });
        }
        let max_sn = max_valid_seat_no(hand);
        if rec.seat_idx >= hand.n_players
            || rec.seat_idx >= 32
            || rec.seat_no == 0
            || rec.seat_no > max_sn
            || rec.seat_no >= 32
        {
            return Err(StorageError::Corrupt {
                path: self.dir.clone(),
                detail: format!(
                    "segment {} PlayerHandRec at pos {rec_pos} invalid seat (seat_idx={}, seat_no={}, n_players={}, max_sn={})",
                    self.header.segment_id, rec.seat_idx, rec.seat_no, hand.n_players, max_sn
                ),
            });
        }
        if let Some((hp_offsets, hp_positions)) = hp_idx {
            let p_start = hp_offsets.get(h_i).copied().unwrap_or(u64::MAX) as usize;
            let p_end = hp_offsets.get(h_i + 1).copied().unwrap_or(u64::MAX) as usize;
            if p_start > p_end
                || p_end > hp_positions.len()
                || (p_end - p_start) != (hand.n_players as usize)
            {
                return Err(StorageError::Corrupt {
                    path: self.dir.clone(),
                    detail: format!(
                        "segment {} corrupt hand_players.idx slice {p_start}..{p_end} for hand {h_i} (n_players={})",
                        self.header.segment_id, hand.n_players
                    ),
                });
            }
            if hp_positions[p_start + rec.seat_idx as usize] != rec_pos as u32 {
                return Err(StorageError::Corrupt {
                    path: self.dir.clone(),
                    detail: format!(
                        "segment {} hand_players.idx seat_idx/pos mismatch for hand {h_i} seat_idx {} (expected pos {}, got {rec_pos})",
                        self.header.segment_id, rec.seat_idx, hp_positions[p_start + rec.seat_idx as usize]
                    ),
                });
            }
            // Zero-I/O same-block / already-loaded peer seat & player uniqueness check.
            let mut seen_seat_idxs: u32 = 1u32 << (rec.seat_idx as u32);
            let mut seen_seat_nos: u32 = 1u32 << (rec.seat_no as u32);
            let mut seen_pids = [0u64; 32];
            seen_pids[0] = rec.player_id;
            let mut seen_pid_cnt = 1usize;
            for &peer_pos_u32 in &hp_positions[p_start..p_end] {
                let peer_pos = peer_pos_u32 as usize;
                if peer_pos == rec_pos {
                    continue;
                }
                let Some(peer) = self.peek_loaded_player_rec(peer_pos, window) else {
                    continue;
                };
                validate_segment_player_rec(
                    &self.dir,
                    self.header.segment_id,
                    hand,
                    rec.hand_local_idx,
                    peer,
                    &mut seen_seat_idxs,
                    &mut seen_seat_nos,
                    &mut seen_pids,
                    &mut seen_pid_cnt,
                )?;
            }
        }
        Ok(())
    }

    fn check_legacy_boundary_in_slice(
        &self,
        blk_base: usize,
        blk_recs: &[PlayerHandRec],
        start: usize,
        end: usize,
        expected_pid: u64,
        adj_cache: &mut Option<(usize, Vec<PlayerHandRec>)>,
    ) -> Result<()> {
        let n_ph = self.header.n_player_hands as usize;
        let blk_end = blk_base + blk_recs.len();
        if start > 0 && start >= blk_base && start <= blk_end {
            let prev_pos = start - 1;
            let prev_pid = if prev_pos >= blk_base {
                blk_recs[prev_pos - blk_base].player_id
            } else {
                self.read_player_hand_rec_ephemeral_at(prev_pos, adj_cache)?.player_id
            };
            if prev_pid == expected_pid {
                return Err(StorageError::Corrupt {
                    path: self.dir.join("player_csr.idx"),
                    detail: format!(
                        "segment {} legacy CSR boundary error: rec[{prev_pos}] also has player_id={expected_pid} before offset {start}",
                        self.header.segment_id
                    ),
                });
            }
        }
        if end < n_ph && end >= blk_base && end <= blk_end {
            let next_pid = if end < blk_end {
                blk_recs[end - blk_base].player_id
            } else {
                self.read_player_hand_rec_ephemeral_at(end, adj_cache)?.player_id
            };
            if next_pid == expected_pid {
                return Err(StorageError::Corrupt {
                    path: self.dir.join("player_csr.idx"),
                    detail: format!(
                        "segment {} legacy CSR boundary error: rec[{end}] also has player_id={expected_pid} after end",
                        self.header.segment_id
                    ),
                });
            }
        }
        Ok(())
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
        if let Ok(mut rc) = self.raw_cache.lock() {
            rc.clear();
        }
        if matches!(self.payload, SegmentPayload::V2 { .. }) {
            remove_segment_from_global_cache(self.reader_id);
        }
        if let SegmentPayload::V2 {
            event_slice_slots,
            player_slice_slots,
            player_span_slots,
            all_events_slot,
            all_player_hands_slot,
            ..
        } = &mut self.payload
        {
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

    /// Checked wrapper for legacy `hand_events` callers that validates `events_binding_verified` once per segment.
    #[inline]
    pub fn try_hand_events_v1(&self, hand: &HandRec) -> Result<&[EventV2Rec]> {
        self.ensure_events_binding_valid()?;
        Ok(self.hand_events(hand))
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
        self.ensure_events_binding_valid()?;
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
        self.ensure_events_binding_valid()?;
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
        let Some(entry) = self.checked_player_csr_entry_for_scan(player_id)? else {
            return Ok(Vec::new());
        };
        let count = entry.count as usize;
        if count == 0 {
            return Ok(Vec::new());
        }
        let start = entry.offset as usize;
        let end = start.saturating_add(count);
        let n_ph = self.header.n_player_hands as usize;
        if end > n_ph {
            return Err(StorageError::Corrupt {
                path: self.dir.join("player_csr.idx"),
                detail: format!(
                    "CSR slice {start}..{end} for player_id={player_id} exceeds segment n_player_hands={n_ph}"
                ),
            });
        }
        let already_peer_validated = self.is_legacy_peer_pid_validated(player_id);
        let hp_view = if already_peer_validated {
            HandPlayersView::Absent
        } else {
            self.checked_hand_players_ephemeral()?
        };
        let hp_idx = hp_view.as_slices(self.header.n_hands as usize);
        if !already_peer_validated && hp_idx.is_none() {
            self.ensure_no_hp_fallback_valid()?;
        }
            let hands = self.hands();
            let all_stream_ok = self
                .all_players_stream_validated
                .get()
                .is_some_and(|r| r.is_ok());
            let has_full_integ = self.has_full_zst_integrity()?;
            if !has_full_integ && !all_stream_ok {
                if let Some((hp_offsets, hp_positions)) = hp_idx {
                    if !self.is_legacy_peer_pid_validated(player_id) {
                        return self.read_ranges_with_peer_validation_streaming(
                            &[(start, end, player_id, None, None)],
                            count,
                            hands,
                            hp_offsets,
                            hp_positions,
                            0,
                            None,
                            true,
                            |_, _| true,
                            |_, _, _| true,
                        );
                    }
                }
            }
            let skip_legacy_boundary =
                has_full_integ || all_stream_ok || self.is_legacy_peer_pid_validated(player_id);

            let out = match &self.payload {
                SegmentPayload::V1 {
                    player_hands_mmap, ..
                } => {
                    let all: &[PlayerHandRec] = bytemuck::cast_slice(player_hands_mmap.as_bytes());
                    if end > all.len() {
                        return Err(StorageError::Corrupt {
                            path: self.dir.join("player_hands.bin"),
                            detail: format!(
                                "CSR slice {start}..{end} for player_id={player_id} exceeds player_hands.bin len {}",
                                all.len()
                            ),
                        });
                    }
                    if !skip_legacy_boundary {
                        self.check_legacy_boundary_in_slice(0, all, start, end, player_id, &mut None)?;
                    }
                    let mut out = Vec::with_capacity(count);
                    for (i, &rec) in all[start..end].iter().enumerate() {
                        self.validate_csr_rec(&rec, start + i, player_id, hands, hp_idx)?;
                        out.push(rec);
                    }
                    out
                }
                SegmentPayload::V2 {
                    player_slice_slots, ..
                } => {
                    let first_block = start / PLAYER_BLOCK_RECS;
                    let last_block = (end - 1) / PLAYER_BLOCK_RECS;
                    if last_block >= player_slice_slots.len() {
                        return Err(StorageError::Corrupt {
                            path: self.dir.join("player_csr.idx"),
                            detail: format!(
                                "CSR block range {first_block}..={last_block} exceeds V2 slot count {} for player_id={player_id}",
                                player_slice_slots.len()
                            ),
                        });
                    }
                    let mut out = Vec::with_capacity(count);
                    let mut blk_buf: Vec<PlayerHandRec> = Vec::new();
                    let mut adj_cache: Option<(usize, Vec<PlayerHandRec>)> = None;
                    for b in first_block..=last_block {
                        let blk_start = b * PLAYER_BLOCK_RECS;
                        let take_from = start.saturating_sub(blk_start);
                        let take_to = (end - blk_start).min(PLAYER_BLOCK_RECS);
                        if let Some(existing) = player_slice_slots.get(b).and_then(|s| s.get()) {
                            if take_to > existing.len() || take_from > take_to {
                                return Err(StorageError::Corrupt {
                                    path: self.dir.join("player_hands.zst"),
                                    detail: format!(
                                        "truncated cached player block {b} (len={}, need {take_from}..{take_to})",
                                        existing.len()
                                    ),
                                });
                            }
                            if !skip_legacy_boundary {
                                self.check_legacy_boundary_in_slice(
                                    blk_start,
                                    existing,
                                    start,
                                    end,
                                    player_id,
                                    &mut adj_cache,
                                )?;
                            }
                            let window = LoadedPlayerWindow {
                                base_pos: blk_start,
                                recs: existing,
                                prev_base: 0,
                                prev_recs: &[],
                            };
                            for (rel_off, &rec) in existing[take_from..take_to].iter().enumerate() {
                                self.validate_csr_rec_with_window(
                                    &rec,
                                    blk_start + take_from + rel_off,
                                    player_id,
                                    hands,
                                    hp_idx,
                                    Some(&window),
                                )?;
                                out.push(rec);
                            }
                        } else {
                            let n = self.decompress_player_block_into(b, &mut blk_buf)?;
                            if take_to > n || take_from > take_to {
                                return Err(StorageError::Corrupt {
                                    path: self.dir.join("player_hands.zst"),
                                    detail: format!(
                                        "truncated player block {b} (len={n}, need {take_from}..{take_to})"
                                    ),
                                });
                            }
                            if !skip_legacy_boundary {
                                self.check_legacy_boundary_in_slice(
                                    blk_start,
                                    &blk_buf[..n],
                                    start,
                                    end,
                                    player_id,
                                    &mut adj_cache,
                                )?;
                            }
                            let window = LoadedPlayerWindow {
                                base_pos: blk_start,
                                recs: &blk_buf[..n],
                                prev_base: 0,
                                prev_recs: &[],
                            };
                            for (rel_off, &rec) in blk_buf[take_from..take_to].iter().enumerate() {
                                self.validate_csr_rec_with_window(
                                    &rec,
                                    blk_start + take_from + rel_off,
                                    player_id,
                                    hands,
                                    hp_idx,
                                    Some(&window),
                                )?;
                                out.push(rec);
                            }
                        }
                    }
                    out
                }
            };
            if out.len() != count {
                return Err(StorageError::Corrupt {
                    path: self.dir.join("player_csr.idx"),
                    detail: format!(
                        "truncated slice for player_id={player_id} (expected {count}, got {})",
                        out.len()
                    ),
                });
            }
            Ok(out)
    }

    /// Reads `player_id`'s `PlayerHandRec` slice directly from `block_cache` (populating missing
    /// blocks via [`read_player_block_cached`]) without re-running full-segment validation when
    /// Pass 0 has already verified `player_id` and its seated peers.
    pub fn read_player_hands_from_cache(
        &self,
        player_id: u64,
        block_cache: &mut HashMap<(u32, usize), Vec<PlayerHandRec>>,
    ) -> Result<Vec<PlayerHandRec>> {
        let Some(entry) = self.checked_player_csr_entry_with_cache(player_id, block_cache)? else {
            return Ok(Vec::new());
        };
        let count = entry.count as usize;
        if count == 0 {
            return Ok(Vec::new());
        }
        let start = entry.offset as usize;
        let end = start.saturating_add(count);
        let n_ph = self.header.n_player_hands as usize;
        if end > n_ph {
            return Err(StorageError::Corrupt {
                path: self.dir.join("player_csr.idx"),
                detail: format!(
                    "CSR slice {start}..{end} for player_id={player_id} exceeds segment n_player_hands={n_ph}"
                ),
            });
        }
        let mut out = Vec::with_capacity(count);
        let first_b = start / PLAYER_BLOCK_RECS;
        let last_b = (end - 1) / PLAYER_BLOCK_RECS;
        for b in first_b..=last_b {
            let blk_start = b * PLAYER_BLOCK_RECS;
            let take_from = start.saturating_sub(blk_start);
            let take_to = (end - blk_start).min(PLAYER_BLOCK_RECS);
            let blk = self.read_player_block_cached(b, block_cache)?;
            if take_to > blk.len() || take_from > take_to {
                return Err(StorageError::Corrupt {
                    path: self.dir.join("player_hands.zst"),
                    detail: format!(
                        "truncated player block {b} (len={}, need {take_from}..{take_to})",
                        blk.len()
                    ),
                });
            }
            out.extend_from_slice(&blk[take_from..take_to]);
        }
        Ok(out)
    }

    #[allow(clippy::too_many_arguments)]
    fn read_ranges_with_peer_validation_streaming<R, F>(
        &self,
        ranges: &[(usize, usize, u64, Option<i64>, Option<i64>)],
        out_cap: usize,
        hands: &[HandRec],
        hp_offsets: &[u64],
        hp_positions: &[u32],
        req_pf_flags: u64,
        cancel: Option<&AtomicBool>,
        skip_already_validated_pids: bool,
        check_room: R,
        accept: F,
    ) -> Result<Vec<PlayerHandRec>>
    where
        R: Fn(u64, u8) -> bool,
        F: Fn(&PlayerHandRec, Option<i64>, Option<i64>) -> bool,
    {
        self.ensure_csr_valid()?;
        let seg_id = self.header.segment_id;
        let entries = self.player_csr();

        #[inline]
        fn check_csr_pos_matches_pid(
            entries: &[PlayerCsrEntry],
            cursor: &mut usize,
            pos: usize,
            pid: u64,
            dir: &Path,
            seg_id: u32,
        ) -> Result<()> {
            if *cursor < entries.len() {
                let cur_end = (entries[*cursor].offset as usize)
                    .saturating_add(entries[*cursor].count as usize);
                if cur_end <= pos {
                    let mut steps = 0usize;
                    while *cursor < entries.len() && steps < 16 {
                        let e_end = (entries[*cursor].offset as usize)
                            .saturating_add(entries[*cursor].count as usize);
                        if e_end > pos {
                            break;
                        }
                        *cursor += 1;
                        steps += 1;
                    }
                    if steps == 16 && *cursor < entries.len() {
                        *cursor += entries[*cursor..].partition_point(|e| {
                            (e.offset as usize).saturating_add(e.count as usize) <= pos
                        });
                    }
                }
            }
            let Some(pe) = entries.get(*cursor) else {
                return Err(StorageError::Corrupt {
                    path: dir.join("player_csr.idx"),
                    detail: format!(
                        "segment {seg_id} legacy CSR missing entry for seated player_id={pid} at pos {pos}"
                    ),
                });
            };
            let lo = pe.offset as usize;
            let hi = lo.saturating_add(pe.count as usize);
            if pe.player_id != pid || pos < lo || pos >= hi {
                return Err(StorageError::Corrupt {
                    path: dir.join("player_csr.idx"),
                    detail: format!(
                        "segment {seg_id} legacy CSR mismatch for seated player_id={pid} at pos {pos} (slot {lo}..{hi} pid={})",
                        pe.player_id
                    ),
                });
            }
            Ok(())
        }

        let flat_slice: Option<&[PlayerHandRec]> = match &self.payload {
            SegmentPayload::V1 { .. } => Some(self.player_hands()),
            SegmentPayload::V2 {
                all_player_hands_slot,
                ..
            } => all_player_hands_slot.get().map(|b| &**b),
        };
        if let Some(all) = flat_slice {
            let mut out = Vec::with_capacity(out_cap);
            let mut seen_hands = FastHandDupTracker::new();
            for &(start, end, expected_pid, min_ts, max_ts) in ranges {
                if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                    return Err(StorageError::Cancelled);
                }
                let validate_pid = !skip_already_validated_pids
                    || !self.is_legacy_peer_pid_validated(expected_pid);
                if validate_pid {
                    if end > all.len() {
                        return Err(StorageError::Corrupt {
                            path: self.dir.clone(),
                            detail: format!(
                                "segment {seg_id} CSR slice {start}..{end} out of bounds (len={})",
                                all.len()
                            ),
                        });
                    }
                    self.check_legacy_boundary_in_slice(0, all, start, end, expected_pid, &mut None)?;
                    seen_hands.clear();
                }
                for (rel, &rec) in all[start..end].iter().enumerate() {
                    let abs_pos = start + rel;
                    if validate_pid {
                        if rec.player_id != expected_pid || rec.player_id == 0 {
                            return Err(StorageError::Corrupt {
                                path: self.dir.clone(),
                                detail: format!(
                                    "segment {seg_id} CSR player_id mismatch at pos {abs_pos}: got {} expected {expected_pid} (hand_local_idx={})",
                                    rec.player_id, rec.hand_local_idx
                                ),
                            });
                        }
                        let h_i = rec.hand_local_idx as usize;
                        let Some(hand) = hands.get(h_i) else {
                            return Err(StorageError::Corrupt {
                                path: self.dir.clone(),
                                detail: format!(
                                    "segment {seg_id} PlayerHandRec at pos {abs_pos} has out-of-bounds hand_local_idx {} (n_hands={})",
                                    rec.hand_local_idx,
                                    hands.len()
                                ),
                            });
                        };
                        if rec.hand_uid != hand.hand_uid {
                            return Err(StorageError::Corrupt {
                                path: self.dir.clone(),
                                detail: format!(
                                    "segment {seg_id} PlayerHandRec at pos {abs_pos} UID mismatch: rec.hand_uid={} vs hand.hand_uid={} (hand_local_idx={h_i})",
                                    rec.hand_uid, hand.hand_uid
                                ),
                            });
                        }
                        if !seen_hands.insert(FastHandDupTracker::key(rec.hand_local_idx, rec.seat_idx)) {
                            return Err(StorageError::Corrupt {
                                path: self.dir.clone(),
                                detail: format!(
                                    "segment {seg_id} duplicate seat_idx {} for player_id {expected_pid} in hand {h_i}",
                                    rec.seat_idx
                                ),
                            });
                        }
                        let max_sn = max_valid_seat_no(hand);
                        if rec.seat_idx >= hand.n_players
                            || rec.seat_idx >= 32
                            || rec.seat_no == 0
                            || rec.seat_no > max_sn
                            || rec.seat_no >= 32
                        {
                            return Err(StorageError::Corrupt {
                                path: self.dir.clone(),
                                detail: format!(
                                    "segment {seg_id} PlayerHandRec at pos {abs_pos} invalid seat (seat_idx={}, seat_no={}, n_players={}, max_sn={max_sn})",
                                    rec.seat_idx, rec.seat_no, hand.n_players
                                ),
                            });
                        }
                        if !check_room(rec.player_id, hand.room_id) {
                            return Err(StorageError::Corrupt {
                                path: self.dir.clone(),
                                detail: format!(
                                    "segment {seg_id} cross-room player_id {} in hand {h_i} (hand.room_id={})",
                                    rec.player_id, hand.room_id
                                ),
                            });
                        }
                        let p_start = hp_offsets.get(h_i).copied().unwrap_or(u64::MAX) as usize;
                        let p_end = hp_offsets.get(h_i + 1).copied().unwrap_or(u64::MAX) as usize;
                        if p_start > p_end
                            || p_end > hp_positions.len()
                            || (p_end - p_start) != (hand.n_players as usize)
                        {
                            return Err(StorageError::Corrupt {
                                path: self.dir.clone(),
                                detail: format!(
                                    "segment {seg_id} corrupt hand_players.idx slice {p_start}..{p_end} for hand {h_i} (n_players={})",
                                    hand.n_players
                                ),
                            });
                        }
                        if hp_positions[p_start + rec.seat_idx as usize] != abs_pos as u32 {
                            return Err(StorageError::Corrupt {
                                path: self.dir.clone(),
                                detail: format!(
                                    "segment {seg_id} hand_players.idx seat_idx/pos mismatch for hand {h_i} seat_idx {} (expected pos {}, got {abs_pos})",
                                    rec.seat_idx, hp_positions[p_start + rec.seat_idx as usize]
                                ),
                            });
                        }
                        let mut seen_seat_idxs = 1u32 << (rec.seat_idx as u32);
                        let mut seen_seat_nos = 1u32 << (rec.seat_no as u32);
                        let mut seen_pids = [0u64; 32];
                        seen_pids[0] = rec.player_id;
                        let mut seen_pid_cnt = 1usize;
                        for (hp_slot, &peer_pos_u32) in hp_positions[p_start..p_end].iter().enumerate() {
                            if hp_slot == rec.seat_idx as usize {
                                continue;
                            }
                            let peer_pos = peer_pos_u32 as usize;
                            let Some(&peer) = all.get(peer_pos) else {
                                return Err(StorageError::Corrupt {
                                    path: self.dir.join("hand_players.idx"),
                                    detail: format!(
                                        "segment {seg_id} peer pos {peer_pos} out of bounds (len={})",
                                        all.len()
                                    ),
                                });
                            };
                            validate_segment_player_rec(
                                &self.dir,
                                seg_id,
                                hand,
                                rec.hand_local_idx,
                                &peer,
                                &mut seen_seat_idxs,
                                &mut seen_seat_nos,
                                &mut seen_pids,
                                &mut seen_pid_cnt,
                            )?;
                            if !check_room(peer.player_id, hand.room_id) {
                                return Err(StorageError::Corrupt {
                                    path: self.dir.clone(),
                                    detail: format!(
                                        "segment {seg_id} cross-room peer player_id {} in hand {h_i} (hand.room_id={})",
                                        peer.player_id, hand.room_id
                                    ),
                                });
                            }
                            let mut csr_idx = entries.partition_point(|e| {
                                (e.offset as usize).saturating_add(e.count as usize) <= peer_pos
                            });
                            check_csr_pos_matches_pid(
                                entries,
                                &mut csr_idx,
                                peer_pos,
                                peer.player_id,
                                &self.dir,
                                seg_id,
                            )?;
                        }
                    }
                    if (rec.preflop_flags & req_pf_flags) == req_pf_flags
                        && accept(&rec, min_ts, max_ts)
                    {
                        out.push(rec);
                    }
                }
            }
            if skip_already_validated_pids {
                for &(_, _, expected_pid, _, _) in ranges {
                    self.mark_legacy_peer_pid_validated(expected_pid);
                }
            }
            return Ok(out);
        }

        let SegmentPayload::V2 {
            player_hands_zst_file,
            player_hands_zst_len,
            player_blocks_mmap,
            player_slice_slots,
            ..
        } = &self.payload
        else {
            unreachable!("V1 handled by flat_slice above");
        };

        struct HandPeerState {
            hand_local_idx: u32,
            seen_seat_idxs: u32,
            seen_seat_nos: u32,
            seen_pids: [u64; 32],
            seen_pid_cnt: usize,
        }

        let mut out = Vec::with_capacity(out_cap);
        let mut hand_states: Vec<HandPeerState> = Vec::new();
        let mut deferred_peers: Vec<(u32, u32)> = Vec::new();
        let mut order: Vec<usize> = if ranges.len() > 1 {
            let mut idx: Vec<usize> = (0..ranges.len()).collect();
            idx.sort_unstable_by_key(|&i| ranges[i].0);
            idx
        } else {
            Vec::new()
        };
        let n_ranges = ranges.len();

        with_player_blk_buf(|own_buf| -> Result<()> {
            let mut cur_own_blk: Option<(usize, usize)> = None;
            let mut adj_cache: Option<(usize, Vec<PlayerHandRec>)> = None;
            let mut seen_hands = FastHandDupTracker::new();

            for pos_i in 0..n_ranges {
                if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                    return Err(StorageError::Cancelled);
                }
                let r_idx = if order.is_empty() { pos_i } else { order[pos_i] };
                let (start, end, expected_pid, min_ts, max_ts) = ranges[r_idx];
                let validate_pid = !skip_already_validated_pids
                    || !self.is_legacy_peer_pid_validated(expected_pid);
                if validate_pid {
                    seen_hands.clear();
                }
                let first_b = start / PLAYER_BLOCK_RECS;
                let last_b = (end - 1) / PLAYER_BLOCK_RECS;
                if last_b >= player_slice_slots.len() {
                    return Err(StorageError::Corrupt {
                        path: self.dir.join("player_csr.idx"),
                        detail: format!(
                            "segment {seg_id} CSR block range {first_b}..={last_b} exceeds V2 slot count {} for player_id={expected_pid}",
                            player_slice_slots.len()
                        ),
                    });
                }
                for b in first_b..=last_b {
                    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                        return Err(StorageError::Cancelled);
                    }
                    let blk_base = b * PLAYER_BLOCK_RECS;
                    let take_from = start.saturating_sub(blk_base);
                    let take_to = (end - blk_base).min(PLAYER_BLOCK_RECS);
                    let own_slice: &[PlayerHandRec] = if let Some(existing) =
                        player_slice_slots.get(b).and_then(|s| s.get())
                    {
                        existing
                    } else {
                        let n = match cur_own_blk {
                            Some((cb, cn)) if cb == b => cn,
                            _ => {
                                let n = self.decompress_player_block_into(b, own_buf)?;
                                cur_own_blk = Some((b, n));
                                n
                            }
                        };
                        &own_buf[..n]
                    };
                    if take_to > own_slice.len() || take_from > take_to {
                        return Err(StorageError::Corrupt {
                            path: self.dir.join("player_hands.zst"),
                            detail: format!(
                                "segment {seg_id} truncated player block {b} (len={}, need {take_from}..{take_to})",
                                own_slice.len()
                            ),
                        });
                    }
                    if validate_pid {
                        self.check_legacy_boundary_in_slice(
                            blk_base,
                            own_slice,
                            start,
                            end,
                            expected_pid,
                            &mut adj_cache,
                        )?;
                    }
                    for (rel_off, &rec) in own_slice[take_from..take_to].iter().enumerate() {
                        if validate_pid {
                            let abs_pos = blk_base + take_from + rel_off;
                            if rec.player_id != expected_pid || rec.player_id == 0 {
                                return Err(StorageError::Corrupt {
                                    path: self.dir.clone(),
                                    detail: format!(
                                        "segment {seg_id} CSR player_id mismatch at pos {abs_pos}: got {} expected {expected_pid} (hand_local_idx={})",
                                        rec.player_id, rec.hand_local_idx
                                    ),
                                });
                            }
                            let h_i = rec.hand_local_idx as usize;
                            let Some(hand) = hands.get(h_i) else {
                                return Err(StorageError::Corrupt {
                                    path: self.dir.clone(),
                                    detail: format!(
                                        "segment {seg_id} PlayerHandRec at pos {abs_pos} has out-of-bounds hand_local_idx {} (n_hands={})",
                                        rec.hand_local_idx,
                                        hands.len()
                                    ),
                                });
                            };
                            if rec.hand_uid != hand.hand_uid {
                                return Err(StorageError::Corrupt {
                                    path: self.dir.clone(),
                                    detail: format!(
                                        "segment {seg_id} PlayerHandRec at pos {abs_pos} UID mismatch: rec.hand_uid={} vs hand.hand_uid={} (hand_local_idx={h_i})",
                                        rec.hand_uid, hand.hand_uid
                                    ),
                                });
                            }
                            if !seen_hands.insert(FastHandDupTracker::key(rec.hand_local_idx, rec.seat_idx)) {
                                return Err(StorageError::Corrupt {
                                    path: self.dir.clone(),
                                    detail: format!(
                                        "segment {seg_id} duplicate seat_idx {} for player_id {expected_pid} in hand {h_i}",
                                        rec.seat_idx
                                    ),
                                });
                            }
                            let max_sn = max_valid_seat_no(hand);
                            if rec.seat_idx >= hand.n_players
                                || rec.seat_idx >= 32
                                || rec.seat_no == 0
                                || rec.seat_no > max_sn
                                || rec.seat_no >= 32
                            {
                                return Err(StorageError::Corrupt {
                                    path: self.dir.clone(),
                                    detail: format!(
                                        "segment {seg_id} PlayerHandRec at pos {abs_pos} invalid seat (seat_idx={}, seat_no={}, n_players={}, max_sn={max_sn})",
                                        rec.seat_idx, rec.seat_no, hand.n_players
                                    ),
                                });
                            }
                            if !check_room(rec.player_id, hand.room_id) {
                                return Err(StorageError::Corrupt {
                                    path: self.dir.clone(),
                                    detail: format!(
                                        "segment {seg_id} cross-room player_id {} in hand {h_i} (hand.room_id={})",
                                        rec.player_id, hand.room_id
                                    ),
                                });
                            }
                            let p_start = hp_offsets.get(h_i).copied().unwrap_or(u64::MAX) as usize;
                            let p_end = hp_offsets.get(h_i + 1).copied().unwrap_or(u64::MAX) as usize;
                            if p_start > p_end
                                || p_end > hp_positions.len()
                                || (p_end - p_start) != (hand.n_players as usize)
                            {
                                return Err(StorageError::Corrupt {
                                    path: self.dir.clone(),
                                    detail: format!(
                                        "segment {seg_id} corrupt hand_players.idx slice {p_start}..{p_end} for hand {h_i} (n_players={})",
                                        hand.n_players
                                    ),
                                });
                            }
                            if hp_positions[p_start + rec.seat_idx as usize] != abs_pos as u32 {
                                return Err(StorageError::Corrupt {
                                    path: self.dir.clone(),
                                    detail: format!(
                                        "segment {seg_id} hand_players.idx seat_idx/pos mismatch for hand {h_i} seat_idx {} (expected pos {}, got {abs_pos})",
                                        rec.seat_idx, hp_positions[p_start + rec.seat_idx as usize]
                                    ),
                                });
                            }
                            let mut seen_seat_idxs = 1u32 << (rec.seat_idx as u32);
                            let mut seen_seat_nos = 1u32 << (rec.seat_no as u32);
                            let mut seen_pids = [0u64; 32];
                            seen_pids[0] = rec.player_id;
                            let mut seen_pid_cnt = 1usize;
                            let mut deferred_slot: Option<u32> = None;
                            let own_end = blk_base + own_slice.len();
                            for (hp_slot, &peer_pos_u32) in hp_positions[p_start..p_end].iter().enumerate() {
                                if hp_slot == rec.seat_idx as usize {
                                    continue;
                                }
                                let peer_pos = peer_pos_u32 as usize;
                                if peer_pos >= blk_base && peer_pos < own_end {
                                    let peer = own_slice[peer_pos - blk_base];
                                    validate_segment_player_rec(
                                        &self.dir,
                                        seg_id,
                                        hand,
                                        rec.hand_local_idx,
                                        &peer,
                                        &mut seen_seat_idxs,
                                        &mut seen_seat_nos,
                                        &mut seen_pids,
                                        &mut seen_pid_cnt,
                                    )?;
                                    if !check_room(peer.player_id, hand.room_id) {
                                        return Err(StorageError::Corrupt {
                                            path: self.dir.clone(),
                                            detail: format!(
                                                "segment {seg_id} cross-room peer player_id {} in hand {h_i} (hand.room_id={})",
                                                peer.player_id, hand.room_id
                                            ),
                                        });
                                    }
                                    let mut csr_idx = entries.partition_point(|e| {
                                        (e.offset as usize).saturating_add(e.count as usize) <= peer_pos
                                    });
                                    check_csr_pos_matches_pid(
                                        entries,
                                        &mut csr_idx,
                                        peer_pos,
                                        peer.player_id,
                                        &self.dir,
                                        seg_id,
                                    )?;
                                } else {
                                    let slot = *deferred_slot.get_or_insert_with(|| {
                                        hand_states.len() as u32
                                    });
                                    deferred_peers.push((peer_pos_u32, slot));
                                }
                            }
                            if deferred_slot.is_some() {
                                hand_states.push(HandPeerState {
                                    hand_local_idx: rec.hand_local_idx,
                                    seen_seat_idxs,
                                    seen_seat_nos,
                                    seen_pids,
                                    seen_pid_cnt,
                                });
                            }
                        }
                        if (rec.preflop_flags & req_pf_flags) == req_pf_flags
                            && accept(&rec, min_ts, max_ts)
                        {
                            out.push(rec);
                        }
                    }
                }
            }
            order.clear();
            Ok(())
        })?;

        if !deferred_peers.is_empty() {
            deferred_peers.sort_unstable_by_key(|&(pos, _)| pos);
            let blocks: &[PlayerBlockEntry] = bytemuck::cast_slice(player_blocks_mmap.as_bytes());
            let mut peer_groups: Vec<(usize, usize, usize)> = Vec::new();
            let mut g_start = 0usize;
            while g_start < deferred_peers.len() {
                let first_pos = deferred_peers[g_start].0 as usize;
                let b = first_pos / PLAYER_BLOCK_RECS;
                if b >= player_slice_slots.len() || b >= blocks.len() {
                    return Err(StorageError::Corrupt {
                        path: self.dir.join("hand_players.idx"),
                        detail: format!(
                            "segment {seg_id} peer pos {first_pos} block {b} out of bounds ({}/{})",
                            player_slice_slots.len(),
                            blocks.len()
                        ),
                    });
                }
                let mut g_end = g_start + 1;
                while g_end < deferred_peers.len()
                    && (deferred_peers[g_end].0 as usize) / PLAYER_BLOCK_RECS == b
                {
                    g_end += 1;
                }
                peer_groups.push((b, g_start, g_end));
                g_start = g_end;
            }

            let mut csr_cursor = 0usize;
            let mut validate_peer_group =
                |b: usize, peer_slice: &[PlayerHandRec], group: &[(u32, u32)]| -> Result<()> {
                    let blk_base = b * PLAYER_BLOCK_RECS;
                    for &(peer_pos_u32, hand_slot) in group {
                        let peer_pos = peer_pos_u32 as usize;
                        let rel = peer_pos - blk_base;
                        let Some(&peer) = peer_slice.get(rel) else {
                            return Err(StorageError::Corrupt {
                                path: self.dir.join("player_hands.zst"),
                                detail: format!(
                                    "segment {seg_id} peer pos {peer_pos} out of bounds in block {b} (len={})",
                                    peer_slice.len()
                                ),
                            });
                        };
                        check_csr_pos_matches_pid(
                            entries,
                            &mut csr_cursor,
                            peer_pos,
                            peer.player_id,
                            &self.dir,
                            seg_id,
                        )?;
                        let st = &mut hand_states[hand_slot as usize];
                        let h_i = st.hand_local_idx as usize;
                        let hand = &hands[h_i];
                        validate_segment_player_rec(
                            &self.dir,
                            seg_id,
                            hand,
                            st.hand_local_idx,
                            &peer,
                            &mut st.seen_seat_idxs,
                            &mut st.seen_seat_nos,
                            &mut st.seen_pids,
                            &mut st.seen_pid_cnt,
                        )?;
                        if !check_room(peer.player_id, hand.room_id) {
                            return Err(StorageError::Corrupt {
                                path: self.dir.clone(),
                                detail: format!(
                                    "segment {seg_id} cross-room peer player_id {} in hand {h_i} (hand.room_id={})",
                                    peer.player_id, hand.room_id
                                ),
                            });
                        }
                    }
                    Ok(())
                };

            with_player_blk_buf(|peer_buf| -> Result<()> {
                let mut pi = 0usize;
                while pi < peer_groups.len() {
                    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                        return Err(StorageError::Cancelled);
                    }
                    let (b0, gs0, ge0) = peer_groups[pi];
                    if let Some(existing) = player_slice_slots.get(b0).and_then(|s| s.get()) {
                        validate_peer_group(b0, existing, &deferred_peers[gs0..ge0])?;
                        pi += 1;
                        continue;
                    }
                    if blocks[b0].compressed_len > 0 && blocks[b0].rec_count > 0 {
                        let span_start = blocks[b0].block_offset;
                        let mut span_end = span_start.saturating_add(blocks[b0].compressed_len as u64);
                        let mut run_end = pi + 1;
                        while run_end < peer_groups.len() {
                            let nb = peer_groups[run_end].0;
                            if player_slice_slots.get(nb).and_then(|s| s.get()).is_some() {
                                break;
                            }
                            let ne = &blocks[nb];
                            if ne.compressed_len == 0
                                || ne.rec_count == 0
                                || ne.block_offset != span_end
                            {
                                break;
                            }
                            let next_end = span_end.saturating_add(ne.compressed_len as u64);
                            if next_end.saturating_sub(span_start) > 1024 * 1024 {
                                break;
                            }
                            span_end = next_end;
                            run_end += 1;
                        }
                        if run_end - pi >= 2 {
                            let span_len_u32 = u32::try_from(span_end - span_start).unwrap_or(u32::MAX);
                            with_compressed_block(
                                player_hands_zst_file,
                                *player_hands_zst_len,
                                span_start,
                                span_len_u32,
                                &self.dir,
                                "player_hands.zst",
                                |span_bytes| -> Result<()> {
                                    for &(b, g_start, g_end) in &peer_groups[pi..run_end] {
                                        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                                            return Err(StorageError::Cancelled);
                                        }
                                        let be = &blocks[b];
                                        let rel_off = (be.block_offset - span_start) as usize;
                                        let clen = be.compressed_len as usize;
                                        let n = decompress_pod_block_into::<PlayerHandRec>(
                                            &span_bytes[rel_off..rel_off + clen],
                                            be.rec_count as usize,
                                            &self.dir,
                                            "player_hands.zst",
                                            peer_buf,
                                        )?;
                                        self.verify_player_block_hash(b, &peer_buf[..n])?;
                                        validate_peer_group(b, &peer_buf[..n], &deferred_peers[g_start..g_end])?;
                                    }
                                    Ok(())
                                },
                            )?;
                            pi = run_end;
                            continue;
                        }
                    }
                    let n = self.decompress_player_block_into(b0, peer_buf)?;
                    validate_peer_group(b0, &peer_buf[..n], &deferred_peers[gs0..ge0])?;
                    pi += 1;
                }
                Ok(())
            })?;
        }

        if skip_already_validated_pids {
            for &(_, _, expected_pid, _, _) in ranges {
                self.mark_legacy_peer_pid_validated(expected_pid);
            }
        }
        Ok(out)
    }

    /// Reads `PlayerHandRec` for `members` while verifying target + seated-peer records and checking
    /// each record's `player_id -> room_id == hand.room_id` against `check_room`.
    pub fn read_multi_player_hands_with_peer_room_check<R, F>(
        &self,
        members: &[(u64, Option<i64>, Option<i64>)],
        req_pf_flags: u64,
        _parallel_blocks: bool,
        cancel: Option<&AtomicBool>,
        check_room: R,
        accept: F,
    ) -> Result<Vec<PlayerHandRec>>
    where
        R: Fn(u64, u8) -> bool,
        F: Fn(&PlayerHandRec, Option<i64>, Option<i64>) -> bool + Sync,
    {
        if members.is_empty() {
            return Ok(Vec::new());
        }
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err(StorageError::Cancelled);
        }
        let n_ph = self.header.n_player_hands as usize;
        let mut ranges: Vec<(usize, usize, u64, Option<i64>, Option<i64>)> =
            Vec::with_capacity(members.len());
        let mut est_total = 0usize;
        for &(pid, min_ts, max_ts) in members {
            let Some(entry) = self.checked_player_csr_entry_for_scan(pid)? else {
                continue;
            };
            let count = entry.count as usize;
            if count == 0 {
                continue;
            }
            let start = entry.offset as usize;
            let end = start.saturating_add(count);
            if end > n_ph {
                return Err(StorageError::Corrupt {
                    path: self.dir.clone(),
                    detail: format!(
                        "segment {} CSR range {start}..{end} exceeds n_player_hands={n_ph} for player {pid}",
                        self.header.segment_id
                    ),
                });
            }
            ranges.push((start, end, pid, min_ts, max_ts));
            est_total = est_total.saturating_add(count);
        }
        if ranges.is_empty() {
            return Ok(Vec::new());
        }
        let hp_view = self.checked_hand_players_ephemeral()?;
        let hp_idx = hp_view.as_slices(self.header.n_hands as usize);
        let hands = self.hands();
        if let Some((hp_offsets, hp_positions)) = hp_idx {
            let cap = if req_pf_flags == 0 {
                est_total
            } else {
                (est_total / 4).max(64)
            };
            return self.read_ranges_with_peer_validation_streaming(
                &ranges,
                cap,
                hands,
                hp_offsets,
                hp_positions,
                req_pf_flags,
                cancel,
                false,
                check_room,
                accept,
            );
        }
        self.ensure_no_hp_fallback_valid()?;
        self.read_multi_player_hands_ephemeral_cancellable(
            members,
            req_pf_flags,
            _parallel_blocks,
            cancel,
            accept,
        )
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
        let mut ranges: Vec<(usize, usize, u64, Option<i64>, Option<i64>)> =
            Vec::with_capacity(members.len());
        let mut est_total = 0usize;
        for &(pid, min_ts, max_ts) in members {
            let Some(entry) = self.checked_player_csr_entry_for_scan(pid)? else {
                continue;
            };
            let count = entry.count as usize;
            if count == 0 {
                continue;
            }
            let start = entry.offset as usize;
            let end = start.saturating_add(count);
            if end > n_ph {
                return Err(StorageError::Corrupt {
                    path: self.dir.clone(),
                    detail: format!(
                        "segment {} CSR range {start}..{end} exceeds n_player_hands={n_ph} for player {pid}",
                        self.header.segment_id
                    ),
                });
            }
            ranges.push((start, end, pid, min_ts, max_ts));
            est_total = est_total.saturating_add(count);
        }
        if ranges.is_empty() {
            return Ok(Vec::new());
        }
        let all_pids_peer_validated = ranges
            .iter()
            .all(|&(_, _, pid, _, _)| self.is_legacy_peer_pid_validated(pid));
        let hp_view = if all_pids_peer_validated {
            HandPlayersView::Absent
        } else {
            self.checked_hand_players_ephemeral()?
        };
        let hp_idx = hp_view.as_slices(self.header.n_hands as usize);
        if !all_pids_peer_validated && hp_idx.is_none() {
            self.ensure_no_hp_fallback_valid()?;
        }
            let hands = self.hands();
            let all_stream_ok = self
                .all_players_stream_validated
                .get()
                .is_some_and(|r| r.is_ok());
            let has_full_integ = self.has_full_zst_integrity()?;
            if !has_full_integ && !all_stream_ok {
                if let Some((hp_offsets, hp_positions)) = hp_idx {
                    if ranges
                        .iter()
                        .any(|&(_, _, pid, _, _)| !self.is_legacy_peer_pid_validated(pid))
                    {
                        let cap = if req_pf_flags == 0 {
                            est_total
                        } else {
                            (est_total / 4).max(64)
                        };
                        return self.read_ranges_with_peer_validation_streaming(
                            &ranges,
                            cap,
                            hands,
                            hp_offsets,
                            hp_positions,
                            req_pf_flags,
                            cancel,
                            true,
                            |_, _| true,
                            accept,
                        );
                    }
                }
            }
            let skip_legacy_boundary = has_full_integ
                || all_stream_ok
                || ranges
                    .iter()
                    .all(|&(_, _, pid, _, _)| self.is_legacy_peer_pid_validated(pid));

            match &self.payload {
                SegmentPayload::V1 {
                    player_hands_mmap, ..
                } => {
                    let all: &[PlayerHandRec] = bytemuck::cast_slice(player_hands_mmap.as_bytes());
                    let mut out = Vec::with_capacity(if req_pf_flags == 0 { est_total } else { (est_total / 4).max(64) });
                    for (start, end, expected_pid, min_ts, max_ts) in ranges {
                        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                            return Err(StorageError::Cancelled);
                        }
                        let slice = all.get(start..end).ok_or_else(|| StorageError::Corrupt {
                            path: self.dir.clone(),
                            detail: format!(
                                "segment {} v1 CSR slice {start}..{end} out of bounds (len={})",
                                self.header.segment_id,
                                all.len()
                            ),
                        })?;
                        if !skip_legacy_boundary {
                            self.check_legacy_boundary_in_slice(0, all, start, end, expected_pid, &mut None)?;
                        }
                        for (rel_off, &rec) in slice.iter().enumerate() {
                            self.validate_csr_rec(&rec, start + rel_off, expected_pid, hands, hp_idx)?;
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
                        for (start, end, expected_pid, min_ts, max_ts) in ranges {
                            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                                return Err(StorageError::Cancelled);
                            }
                            let slice = all.get(start..end).ok_or_else(|| StorageError::Corrupt {
                                path: self.dir.clone(),
                                detail: format!(
                                    "segment {} cached CSR slice {start}..{end} out of bounds (len={})",
                                    self.header.segment_id,
                                    all.len()
                                ),
                            })?;
                            if !skip_legacy_boundary {
                                self.check_legacy_boundary_in_slice(0, all, start, end, expected_pid, &mut None)?;
                            }
                            for (rel_off, &rec) in slice.iter().enumerate() {
                                self.validate_csr_rec(&rec, start + rel_off, expected_pid, hands, hp_idx)?;
                                if (rec.preflop_flags & req_pf_flags) == req_pf_flags
                                    && accept(&rec, min_ts, max_ts)
                                {
                                    out.push(rec);
                                }
                            }
                        }
                        return Ok(out);
                    }

                    // Split CSR ranges into per-block `(block_idx, rel_start, rel_end, range_start, range_end, expected_pid, min_ts, max_ts)` slices
                    let mut slices: Vec<(usize, u16, u16, usize, usize, u64, Option<i64>, Option<i64>)> =
                        Vec::with_capacity(ranges.len() + 16);
                    for (start, end, expected_pid, min_ts, max_ts) in ranges {
                        let first_b = start / PLAYER_BLOCK_RECS;
                        let last_b = (end - 1) / PLAYER_BLOCK_RECS;
                        for b in first_b..=last_b {
                            let blk_start = b * PLAYER_BLOCK_RECS;
                            let take_from = start.saturating_sub(blk_start) as u16;
                            let take_to = (end - blk_start).min(PLAYER_BLOCK_RECS) as u16;
                            if take_from < take_to {
                                slices.push((b, take_from, take_to, start, end, expected_pid, min_ts, max_ts));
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
                                    let blk_base = b * PLAYER_BLOCK_RECS;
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
                                        let window = LoadedPlayerWindow {
                                            base_pos: blk_base,
                                            recs: slice_ref,
                                            prev_base: 0,
                                            prev_recs: &[],
                                        };
                                        let mut adj_cache = None;
                                        for &(_, from, to, r_start, r_end, expected_pid, min_ts, max_ts) in &slices[gs..ge] {
                                            let t = to as usize;
                                            let f = from as usize;
                                            if t > slice_ref.len() {
                                                return Err(StorageError::Corrupt {
                                                    path: self.dir.clone(),
                                                    detail: format!(
                                                        "segment {} player block {b} truncated for CSR slice {f}..{t} (len={})",
                                                        self.header.segment_id, slice_ref.len()
                                                    ),
                                                });
                                            }
                                            if !skip_legacy_boundary {
                                                self.check_legacy_boundary_in_slice(
                                                    blk_base,
                                                    slice_ref,
                                                    r_start,
                                                    r_end,
                                                    expected_pid,
                                                    &mut adj_cache,
                                                )?;
                                            }
                                            if f < t {
                                                for (rel_off, &rec) in slice_ref[f..t].iter().enumerate() {
                                                    self.validate_csr_rec_with_window(
                                                        &rec,
                                                        blk_base + f + rel_off,
                                                        expected_pid,
                                                        hands,
                                                        hp_idx,
                                                        Some(&window),
                                                    )?;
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
                            let mut adj_cache = None;
                            let mut prev_blk_buf: Vec<PlayerHandRec> = Vec::new();
                            let mut prev_blk_idx: Option<usize> = None;
                            for (b, gs, ge) in groups {
                                if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                                    return Err(StorageError::Cancelled);
                                }
                                let blk_base = b * PLAYER_BLOCK_RECS;
                                let slice_ref: &[PlayerHandRec] = if let Some(existing) =
                                    player_slice_slots.get(b).and_then(|s| s.get())
                                {
                                    existing
                                } else {
                                    let n = self.decompress_player_block_into(b, blk_buf)?;
                                    &blk_buf[..n]
                                };
                                {
                                    let (prev_base, prev_recs): (usize, &[PlayerHandRec]) =
                                        if prev_blk_idx == Some(b.saturating_sub(1)) && b > 0 {
                                            ((b - 1) * PLAYER_BLOCK_RECS, prev_blk_buf.as_slice())
                                        } else {
                                            (0, &[])
                                        };
                                    let window = LoadedPlayerWindow {
                                        base_pos: blk_base,
                                        recs: slice_ref,
                                        prev_base,
                                        prev_recs,
                                    };
                                    for &(_, from, to, r_start, r_end, expected_pid, min_ts, max_ts) in &slices[gs..ge] {
                                        let t = to as usize;
                                        let f = from as usize;
                                        if t > slice_ref.len() {
                                            return Err(StorageError::Corrupt {
                                                path: self.dir.clone(),
                                                detail: format!(
                                                    "segment {} player block {b} truncated for CSR slice {f}..{t} (len={})",
                                                    self.header.segment_id, slice_ref.len()
                                                ),
                                            });
                                        }
                                        if !skip_legacy_boundary {
                                            self.check_legacy_boundary_in_slice(
                                                blk_base,
                                                slice_ref,
                                                r_start,
                                                r_end,
                                                expected_pid,
                                                &mut adj_cache,
                                            )?;
                                        }
                                        if f < t {
                                            for (rel_off, &rec) in slice_ref[f..t].iter().enumerate() {
                                                self.validate_csr_rec_with_window(
                                                    &rec,
                                                    blk_base + f + rel_off,
                                                    expected_pid,
                                                    hands,
                                                    hp_idx,
                                                    Some(&window),
                                                )?;
                                                if (rec.preflop_flags & req_pf_flags) == req_pf_flags
                                                    && accept(&rec, min_ts, max_ts)
                                                {
                                                    out.push(rec);
                                                }
                                            }
                                        }
                                    }
                                }
                                prev_blk_buf.clear();
                                prev_blk_buf.extend_from_slice(slice_ref);
                                prev_blk_idx = Some(b);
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
        let _ = self.visit_player_hand_recs(player_id, false, |rec| {
            f(rec);
            Ok(true)
        });
    }

    /// Checked, early-stoppable streaming callback over `PlayerHandRec` for `player_id`.
    /// Stops immediately when `f` returns `Ok(false)` and propagates any block decompression errors.
    pub fn try_for_each_player_hand_rec_while<F>(&self, player_id: u64, f: F) -> Result<()>
    where
        F: FnMut(PlayerHandRec) -> Result<bool>,
    {
        self.visit_player_hand_recs(player_id, true, f)
    }

    fn visit_player_hand_recs<F>(&self, player_id: u64, strict: bool, mut f: F) -> Result<()>
    where
        F: FnMut(PlayerHandRec) -> Result<bool>,
    {
        let entry = if strict {
            let Some(e) = self.checked_player_csr_entry(player_id)? else {
                return Ok(());
            };
            e
        } else {
            let Some(e) = self.player_csr_entry(player_id) else {
                return Ok(());
            };
            e
        };
        let count = entry.count as usize;
        if count == 0 {
            return Ok(());
        }
        let has_integ = if strict {
            self.ensure_csr_integrity()?
        } else {
            true
        };
        let _hp_view;
        let hp_idx = if strict {
            _hp_view = self.checked_hand_players_ephemeral()?;
            let idx = _hp_view.as_slices(self.header.n_hands as usize);
            if idx.is_none() {
                self.ensure_no_hp_fallback_valid()?;
            }
            idx
        } else {
            None
        };
        let hands = if strict { self.hands() } else { &[] };
        let start = entry.offset as usize;
        let end = start.saturating_add(count);

        match &self.payload {
            SegmentPayload::V1 { .. } => {
                let slice = self.player_hands_slice(player_id);
                if strict && slice.len() != count {
                    return Err(StorageError::Corrupt {
                        path: self.dir.join("player_csr.idx"),
                        detail: format!(
                            "truncated V1 slice for player_id={player_id} (expected {count}, got {})",
                            slice.len()
                        ),
                    });
                }
                if strict && !has_integ {
                    self.check_legacy_boundary_in_slice(
                        0,
                        self.player_hands(),
                        start,
                        end,
                        player_id,
                        &mut None,
                    )?;
                }
                for (rel_idx, &rec) in slice.iter().enumerate() {
                    if strict {
                        self.validate_csr_rec(&rec, start + rel_idx, player_id, hands, hp_idx)?;
                    }
                    if !f(rec)? {
                        return Ok(());
                    }
                }
            }
            SegmentPayload::V2 {
                player_slice_slots,
                player_span_slots,
                ..
            } => {
                if end > self.header.n_player_hands as usize {
                    if strict {
                        return Err(StorageError::Corrupt {
                            path: self.dir.clone(),
                            detail: format!(
                                "player CSR span out of bounds ({}..{} > {})",
                                start, end, self.header.n_player_hands
                            ),
                        });
                    }
                    return Ok(());
                }
                let first_block = start / PLAYER_BLOCK_RECS;
                let last_block = (end - 1) / PLAYER_BLOCK_RECS;
                if first_block < last_block {
                    if let Some(span) = player_span_slots.get(first_block).and_then(|s| s.get()) {
                        if strict && span.len() != count {
                            return Err(StorageError::Corrupt {
                                path: self.dir.join("player_csr.idx"),
                                detail: format!(
                                    "truncated cached span for player_id={player_id} (expected {count}, got {})",
                                    span.len()
                                ),
                            });
                        }
                        if strict && !has_integ {
                            let mut adj_cache = None;
                            self.verify_legacy_csr_entry_boundaries(&entry, &mut adj_cache)?;
                        }
                        for (rel_idx, &rec) in span.iter().enumerate() {
                            if strict {
                                self.validate_csr_rec(&rec, start + rel_idx, player_id, hands, hp_idx)?;
                            }
                            if !f(rec)? {
                                return Ok(());
                            }
                        }
                        return Ok(());
                    }
                }
                let mut adj_cache = None;
                for b in first_block..=last_block {
                    let blk_start = b * PLAYER_BLOCK_RECS;
                    let rel_start = start.saturating_sub(blk_start);
                    let blk_end = ((b + 1) * PLAYER_BLOCK_RECS).min(end);
                    let rel_end = blk_end - blk_start;

                    if let Some(existing) = player_slice_slots.get(b).and_then(|s| s.get()) {
                        if strict && rel_end > existing.len() {
                            return Err(StorageError::Corrupt {
                                path: self.dir.clone(),
                                detail: format!(
                                    "player block {} shorter than expected ({} < {})",
                                    b,
                                    existing.len(),
                                    rel_end
                                ),
                            });
                        }
                        if strict && !has_integ {
                            self.check_legacy_boundary_in_slice(
                                blk_start,
                                existing,
                                start,
                                end,
                                player_id,
                                &mut adj_cache,
                            )?;
                        }
                        let sub = existing.get(rel_start..rel_end).unwrap_or(&[]);
                        let window = LoadedPlayerWindow {
                            base_pos: blk_start,
                            recs: existing,
                            prev_base: 0,
                            prev_recs: &[],
                        };
                        for (idx_in_slice, &rec) in sub.iter().enumerate() {
                            if strict {
                                self.validate_csr_rec_with_window(
                                    &rec,
                                    blk_start + rel_start + idx_in_slice,
                                    player_id,
                                    hands,
                                    hp_idx,
                                    Some(&window),
                                )?;
                            }
                            if !f(rec)? {
                                return Ok(());
                            }
                        }
                        continue;
                    }
                    let keep_going = with_player_blk_buf(|blk_buf| -> Result<bool> {
                        let n = match self.decompress_player_block_into(b, blk_buf) {
                            Ok(n) => n,
                            Err(e) => {
                                if strict {
                                    return Err(e);
                                }
                                return Ok(true);
                            }
                        };
                        if strict && rel_end > n {
                            return Err(StorageError::Corrupt {
                                path: self.dir.clone(),
                                detail: format!("player block {} truncated ({} < {})", b, n, rel_end),
                            });
                        }
                        if strict && !has_integ {
                            self.check_legacy_boundary_in_slice(
                                blk_start,
                                &blk_buf[..n],
                                start,
                                end,
                                player_id,
                                &mut adj_cache,
                            )?;
                        }
                        let sub = blk_buf[..n].get(rel_start..rel_end).unwrap_or(&[]);
                        let window = LoadedPlayerWindow {
                            base_pos: blk_start,
                            recs: &blk_buf[..n],
                            prev_base: 0,
                            prev_recs: &[],
                        };
                        for (idx_in_slice, &rec) in sub.iter().enumerate() {
                            if strict {
                                self.validate_csr_rec_with_window(
                                    &rec,
                                    blk_start + rel_start + idx_in_slice,
                                    player_id,
                                    hands,
                                    hp_idx,
                                    Some(&window),
                                )?;
                            }
                            if !f(rec)? {
                                return Ok(false);
                            }
                        }
                        Ok(true)
                    })?;
                    if !keep_going {
                        return Ok(());
                    }
                }
            }
        }
        Ok(())
    }

    /// Checked variant of [`for_each_all_player_hands`] that propagates any block decompression
    /// error instead of silently returning incomplete records.
    pub fn try_for_each_all_player_hands<F>(&self, mut f: F) -> Result<()>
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
                    with_player_blk_buf(|blk_buf| -> Result<()> {
                        let n = self.decompress_player_block_into(b, blk_buf)?;
                        for &rec in &blk_buf[..n] {
                            f(rec);
                        }
                        Ok(())
                    })?;
                }
            }
        }
        Ok(())
    }

    /// Bounded-RAM sequential scan over every `PlayerHandRec` in this segment (4,096 records at a time on v2).
    pub fn for_each_all_player_hands<F>(&self, f: F)
    where
        F: FnMut(PlayerHandRec),
    {
        let _ = self.try_for_each_all_player_hands(f);
    }

    /// Bounded-RAM fetch of all `PlayerHandRec` for `player_id` in this segment.
    pub fn read_player_hands(&self, player_id: u64) -> Result<Vec<PlayerHandRec>> {
        let Some(entry) = self.checked_player_csr_entry(player_id)? else {
            return Ok(Vec::new());
        };
        let mut out = Vec::with_capacity(entry.count as usize);
        self.try_for_each_player_hand_rec_while(player_id, |rec| {
            out.push(rec);
            Ok(true)
        })?;
        Ok(out)
    }

    /// Checked bounded fallback scan when `hand_players.idx` is genuinely absent (`NotFound` on legacy v1 segments).
    fn collect_hand_players_fallback(&self, hand: &HandRec, local_idx: u32) -> Result<Vec<PlayerHandRec>> {
        self.ensure_csr_integrity()?;
        self.ensure_no_hp_fallback_valid()?;
        let mut out = Vec::with_capacity(hand.n_players as usize);
        let mut seen_seat_idxs = 0u32;
        let mut seen_seat_nos = 0u32;
        let mut seen_player_ids = [0u64; 32];
        let mut seen_player_count = 0usize;
        let mut err: Option<StorageError> = None;
        self.try_for_each_all_player_hands(|rec| {
            if err.is_some() {
                return;
            }
            if rec.hand_local_idx == local_idx {
                if let Err(e) = validate_segment_player_rec(
                    &self.dir,
                    self.header.segment_id,
                    hand,
                    local_idx,
                    &rec,
                    &mut seen_seat_idxs,
                    &mut seen_seat_nos,
                    &mut seen_player_ids,
                    &mut seen_player_count,
                ) {
                    err = Some(e);
                    return;
                }
                out.push(rec);
            }
        })?;
        if let Some(e) = err {
            return Err(e);
        }
        if out.len() != hand.n_players as usize {
            return Err(StorageError::Corrupt {
                path: self.dir.clone(),
                detail: format!(
                    "segment {} player_hands count {} != hand.n_players {} for hand {local_idx}",
                    self.header.segment_id,
                    out.len(),
                    hand.n_players
                ),
            });
        }
        out.sort_unstable_by_key(|r| r.seat_idx);
        Ok(out)
    }

    /// Checked ephemeral variant of [`try_hand_players`] that propagates corrupt player block errors
    /// and never populates segment-wide slice/LRU caches.
    pub fn try_hand_players_ephemeral(&self, local_idx: u32) -> Result<Vec<PlayerHandRec>> {
        let mut scratch = HashMap::new();
        self.try_hand_players_ephemeral_cached(local_idx, &mut scratch)
    }

    /// Ephemeral variant of [`hand_players`] that NEVER populates per-segment caches/OnceLocks.
    /// Used by dedup card-merge checks during large multi-million-hand imports so old segments
    /// retain zero decompressed `player_hands` RAM.
    pub fn hand_players_ephemeral(&self, local_idx: u32) -> Vec<PlayerHandRec> {
        self.try_hand_players_ephemeral(local_idx).unwrap_or_default()
    }

    /// Checked bounded chunk-local cached variant of [`try_hand_players_ephemeral`].
    #[inline]
    pub fn try_hand_players_cached(
        &self,
        local_idx: u32,
        block_cache: &mut HashMap<(u32, usize), Vec<PlayerHandRec>>,
    ) -> Result<Vec<PlayerHandRec>> {
        self.try_hand_players_ephemeral_cached(local_idx, block_cache)
    }

    /// Checked bounded chunk-local cached variant of [`try_hand_players_ephemeral`].
    pub fn try_hand_players_ephemeral_cached(
        &self,
        local_idx: u32,
        block_cache: &mut HashMap<(u32, usize), Vec<PlayerHandRec>>,
    ) -> Result<Vec<PlayerHandRec>> {
        self.try_hand_players_ephemeral_cached_inner(local_idx, block_cache, true)
    }

    /// Checked variant skipping redundant per-record legacy CSR validation when Pass 0 has
    /// already verified the queried player's blocks/peers in this segment.
    pub fn try_hand_players_ephemeral_cached_trusted(
        &self,
        local_idx: u32,
        block_cache: &mut HashMap<(u32, usize), Vec<PlayerHandRec>>,
    ) -> Result<Vec<PlayerHandRec>> {
        self.try_hand_players_ephemeral_cached_inner(local_idx, block_cache, false)
    }

    fn try_hand_players_ephemeral_cached_inner(
        &self,
        local_idx: u32,
        block_cache: &mut HashMap<(u32, usize), Vec<PlayerHandRec>>,
        verify_legacy_csr: bool,
    ) -> Result<Vec<PlayerHandRec>> {
        const MAX_CACHED_BLOCKS: usize = 96;
        let has_integ = self.ensure_csr_integrity()?;
        if (local_idx as u64) >= self.header.n_hands {
            return Err(StorageError::InvalidIndex(format!(
                "local_idx {local_idx} out of range ({}) in segment {}",
                self.header.n_hands, self.header.segment_id
            )));
        }
        let hand = self.hands()[local_idx as usize];
        if let Some((offsets, positions)) = self.checked_hand_players_index()? {
            let idx = local_idx as usize;
            let start = offsets[idx] as usize;
            let end = offsets[idx + 1] as usize;
            if start > end || end > positions.len() {
                return Err(StorageError::Corrupt {
                    path: self.dir.clone(),
                    detail: format!(
                        "segment {} corrupt hand_players.idx slice {start}..{end} (len={}) for hand {local_idx}",
                        self.header.segment_id, positions.len()
                    ),
                });
            }
            if end - start != hand.n_players as usize {
                return Err(StorageError::Corrupt {
                    path: self.dir.clone(),
                    detail: format!(
                        "segment {} hand_players.idx count {} != hand.n_players {} for hand {local_idx}",
                        self.header.segment_id,
                        end - start,
                        hand.n_players
                    ),
                });
            }
            let mut out = Vec::with_capacity(end - start);
            let mut seen_seat_idxs: u32 = 0;
            let mut seen_seat_nos: u32 = 0;
            let mut seen_player_ids = [0u64; 32];
            let mut seen_player_count = 0usize;
            match &self.payload {
                SegmentPayload::V1 { .. } => {
                    let all = self.player_hands();
                    for &pos in &positions[start..end] {
                        let Some(&rec) = all.get(pos as usize) else {
                            return Err(StorageError::Corrupt {
                                path: self.dir.clone(),
                                detail: format!(
                                    "segment {} v1 player_hands pos {pos} out of bounds for hand {local_idx}",
                                    self.header.segment_id
                                ),
                            });
                        };
                        validate_segment_player_rec(
                            &self.dir,
                            self.header.segment_id,
                            &hand,
                            local_idx,
                            &rec,
                            &mut seen_seat_idxs,
                            &mut seen_seat_nos,
                            &mut seen_player_ids,
                            &mut seen_player_count,
                        )?;
                        if verify_legacy_csr && !has_integ {
                            self.validate_legacy_csr_for_rec_pos(pos as u64, rec.player_id)?;
                        }
                        out.push(rec);
                    }
                }
                SegmentPayload::V2 {
                    player_slice_slots, ..
                } => {
                    let seg_id = self.header.segment_id;
                    for &pos in &positions[start..end] {
                        let p = pos as usize;
                        let b = p / PLAYER_BLOCK_RECS;
                        let rel = p % PLAYER_BLOCK_RECS;
                        let rec = if let Some(existing) =
                            player_slice_slots.get(b).and_then(|s| s.get())
                        {
                            existing.get(rel).copied().ok_or_else(|| StorageError::Corrupt {
                                path: self.dir.clone(),
                                detail: format!(
                                    "segment {seg_id} player slice block {b} truncated at rel {rel}"
                                ),
                            })?
                        } else {
                            let key = (seg_id, b);
                            if !block_cache.contains_key(&key) {
                                if block_cache.len() >= MAX_CACHED_BLOCKS {
                                    block_cache.clear();
                                }
                                let blk = self.decompress_player_block_raw(b)?;
                                block_cache.insert(key, blk);
                            }
                            let blk = block_cache.get(&key).ok_or_else(|| StorageError::Corrupt {
                                path: self.dir.clone(),
                                detail: format!("segment {seg_id} missing player block {b}"),
                            })?;
                            blk.get(rel).copied().ok_or_else(|| StorageError::Corrupt {
                                path: self.dir.clone(),
                                detail: format!(
                                    "segment {seg_id} player block {b} truncated at rel {rel}"
                                ),
                            })?
                        };
                        validate_segment_player_rec(
                            &self.dir,
                            seg_id,
                            &hand,
                            local_idx,
                            &rec,
                            &mut seen_seat_idxs,
                            &mut seen_seat_nos,
                            &mut seen_player_ids,
                            &mut seen_player_count,
                        )?;
                        if verify_legacy_csr && !has_integ {
                            self.validate_legacy_csr_for_rec_pos_with_cache(
                                pos as u64,
                                rec.player_id,
                                block_cache,
                            )?;
                        }
                        out.push(rec);
                    }
                }
            }
            return Ok(out);
        }
        self.collect_hand_players_fallback(&hand, local_idx)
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
        self.try_hand_players_ephemeral_cached(local_idx, block_cache)
            .unwrap_or_default()
    }

    /// Checked fetch of all `PlayerHandRec` records belonging to `local_idx` in canonical `seat_idx` order.
    /// Propagates any corrupt/truncated block decompression error instead of silently returning incomplete seats.
    pub fn try_hand_players(&self, local_idx: u32) -> Result<Vec<PlayerHandRec>> {
        let has_integ = self.ensure_csr_integrity()?;
        if (local_idx as u64) >= self.header.n_hands {
            return Err(StorageError::InvalidIndex(format!(
                "local_idx {local_idx} out of range ({}) in segment {}",
                self.header.n_hands, self.header.segment_id
            )));
        }
        let hand = self.hands()[local_idx as usize];
        if let Some((offsets, positions)) = self.checked_hand_players_index()? {
            let idx = local_idx as usize;
            let start = offsets[idx] as usize;
            let end = offsets[idx + 1] as usize;
            if start > end || end > positions.len() {
                return Err(StorageError::Corrupt {
                    path: self.dir.clone(),
                    detail: format!(
                        "segment {} corrupt hand_players.idx slice {start}..{end} (len={}) for hand {local_idx}",
                        self.header.segment_id, positions.len()
                    ),
                });
            }
            if end - start != hand.n_players as usize {
                return Err(StorageError::Corrupt {
                    path: self.dir.clone(),
                    detail: format!(
                        "segment {} hand_players.idx count {} != hand.n_players {} for hand {local_idx}",
                        self.header.segment_id,
                        end - start,
                        hand.n_players
                    ),
                });
            }
            let mut out = Vec::with_capacity(end - start);
            let mut seen_seat_idxs: u32 = 0;
            let mut seen_seat_nos: u32 = 0;
            let mut seen_player_ids = [0u64; 32];
            let mut seen_player_count = 0usize;
            match &self.payload {
                SegmentPayload::V1 { .. } => {
                    let all = self.player_hands();
                    for &pos in &positions[start..end] {
                        let Some(&rec) = all.get(pos as usize) else {
                            return Err(StorageError::Corrupt {
                                path: self.dir.clone(),
                                detail: format!(
                                    "segment {} v1 player_hands pos {pos} out of bounds for hand {local_idx}",
                                    self.header.segment_id
                                ),
                            });
                        };
                        validate_segment_player_rec(
                            &self.dir,
                            self.header.segment_id,
                            &hand,
                            local_idx,
                            &rec,
                            &mut seen_seat_idxs,
                            &mut seen_seat_nos,
                            &mut seen_player_ids,
                            &mut seen_player_count,
                        )?;
                        if !has_integ {
                            self.validate_legacy_csr_for_rec_pos(pos as u64, rec.player_id)?;
                        }
                        out.push(rec);
                    }
                }
                SegmentPayload::V2 {
                    player_slice_slots, ..
                } => {
                    for &pos in &positions[start..end] {
                        let p = pos as usize;
                        let b = p / PLAYER_BLOCK_RECS;
                        let rel = p % PLAYER_BLOCK_RECS;
                        let rec = if let Some(existing) =
                            player_slice_slots.get(b).and_then(|s| s.get())
                        {
                            existing.get(rel).copied().ok_or_else(|| StorageError::Corrupt {
                                path: self.dir.clone(),
                                detail: format!(
                                    "segment {} player slice block {b} truncated at rel {rel}",
                                    self.header.segment_id
                                ),
                            })?
                        } else {
                            let blk = self.load_player_block_cached(b)?;
                            blk.get(rel).copied().ok_or_else(|| StorageError::Corrupt {
                                path: self.dir.clone(),
                                detail: format!(
                                    "segment {} player block {b} truncated at rel {rel}",
                                    self.header.segment_id
                                ),
                            })?
                        };
                        validate_segment_player_rec(
                            &self.dir,
                            self.header.segment_id,
                            &hand,
                            local_idx,
                            &rec,
                            &mut seen_seat_idxs,
                            &mut seen_seat_nos,
                            &mut seen_player_ids,
                            &mut seen_player_count,
                        )?;
                        if !has_integ {
                            self.validate_legacy_csr_for_rec_pos(pos as u64, rec.player_id)?;
                        }
                        out.push(rec);
                    }
                }
            }
            return Ok(out);
        }
        // Fallback linear scan (bounded RAM on v2; propagates corrupt block errors)
        self.collect_hand_players_fallback(&hand, local_idx)
    }

    /// Fetch all `PlayerHandRec` records belonging to `local_idx` in canonical `seat_idx` order.
    /// Uses O(1) `hand_players.idx` + bounded 16-slot LRU block cache on v2 (zero full-segment decompression).
    pub fn hand_players(&self, local_idx: u32) -> Vec<PlayerHandRec> {
        self.try_hand_players(local_idx).unwrap_or_default()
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
        self.ensure_raw_binding_valid()?;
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
        self.ensure_raw_binding_valid()?;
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
        self.ensure_raw_binding_valid()?;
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

    /// Batch-read raw hand texts for `(out_slot_idx, local_idx)` pairs in this segment, sorting
    /// accesses by `raw_blocks.zst` block offset so each touched Zstd block is decoded AT MOST ONCE
    /// regardless of timestamp/UID ordering (eliminates 500x export read amplification).
    pub fn read_raw_hands_indexed_batch(
        &self,
        reqs: &[(usize, u32)],
        out: &mut [Option<Option<String>>],
    ) -> Result<()> {
        if reqs.is_empty() {
            return Ok(());
        }
        self.ensure_raw_binding_valid()?;
        if !self.has_raw_text {
            for &(out_idx, local_idx) in reqs {
                if (local_idx as u64) >= self.header.n_hands {
                    return Err(StorageError::InvalidIndex(format!(
                        "local_idx {local_idx} out of range ({}) in segment {}",
                        self.header.n_hands, self.header.segment_id
                    )));
                }
                if let Some(slot) = out.get_mut(out_idx) {
                    *slot = Some(None);
                }
            }
            return Ok(());
        }
        let idx = self.raw_index_checked()?;
        let mut by_block: Vec<(u64, usize, u32, RawIndexEntry)> = Vec::with_capacity(reqs.len());
        for &(out_idx, local_idx) in reqs {
            let entry = *idx.get(local_idx as usize).ok_or_else(|| {
                StorageError::InvalidIndex(format!(
                    "local_idx {local_idx} out of range ({}) in segment {}",
                    self.header.n_hands, self.header.segment_id
                ))
            })?;
            if entry.raw_len == 0 {
                if let Some(slot) = out.get_mut(out_idx) {
                    *slot = Some(Some(String::new()));
                }
            } else {
                by_block.push((entry.block_offset, out_idx, local_idx, entry));
            }
        }
        if by_block.is_empty() {
            return Ok(());
        }
        by_block.sort_unstable_by_key(|&(blk_off, _, local_idx, _)| (blk_off, local_idx));
        let mut cur_blk: Option<(u64, u32, u32, Vec<u8>)> = None;
        for (blk_off, out_idx, _, entry) in by_block {
            let need_load = !cur_blk.as_ref().is_some_and(|(o, clen, ulen, _)| {
                *o == blk_off
                    && *clen == entry.block_compressed_len
                    && *ulen == entry.block_uncompressed_len
            });
            if need_load {
                let buf = self.decompress_raw_block(&entry)?;
                cur_blk = Some((
                    blk_off,
                    entry.block_compressed_len,
                    entry.block_uncompressed_len,
                    buf,
                ));
            }
            let block_data = cur_blk.as_ref().unwrap().3.as_slice();
            let raw = slice_raw_text(block_data, &entry, &self.dir)?;
            if let Some(slot) = out.get_mut(out_idx) {
                *slot = Some(Some(raw));
            }
        }
        Ok(())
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
        if !matches!(self.payload, SegmentPayload::V2 { .. }) {
            return Ok(Arc::from(Vec::new()));
        }
        if let Ok(mut cache) = global_block_cache().lock() {
            if let Some(hit) = cache.get_events(self.reader_id, block_idx) {
                return Ok(hit);
            }
        }
        let decompressed: Arc<[EventV2Rec]> =
            Arc::from(self.decompress_event_block_raw(block_idx)?);
        if let Ok(mut cache) = global_block_cache().lock() {
            cache.insert_events(self.reader_id, block_idx, Arc::clone(&decompressed));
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
        )?;
        self.verify_player_block_hash(block_idx, dst)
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
        let n = decompress_pod_from_file_into::<PlayerHandRec>(
            player_hands_zst_file,
            *player_hands_zst_len,
            entry.block_offset,
            entry.compressed_len,
            entry.rec_count as usize,
            &self.dir,
            "player_hands.zst",
            buf,
        )?;
        self.verify_player_block_hash(block_idx, &buf[..n])?;
        Ok(n)
    }

    fn decompress_player_block_raw(&self, block_idx: usize) -> Result<Vec<PlayerHandRec>> {
        let mut out = Vec::new();
        let len = self.decompress_player_block_into(block_idx, &mut out)?;
        out.truncate(len);
        Ok(out)
    }

    fn load_player_block_cached(&self, block_idx: usize) -> Result<Arc<[PlayerHandRec]>> {
        if !matches!(self.payload, SegmentPayload::V2 { .. }) {
            return Ok(Arc::from(Vec::new()));
        }
        if let Ok(mut cache) = global_block_cache().lock() {
            if let Some(hit) = cache.get_players(self.reader_id, block_idx) {
                return Ok(hit);
            }
        }
        let decompressed: Arc<[PlayerHandRec]> =
            Arc::from(self.decompress_player_block_raw(block_idx)?);
        if let Ok(mut cache) = global_block_cache().lock() {
            cache.insert_players(self.reader_id, block_idx, Arc::clone(&decompressed));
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

    /// Validate one decompressed `PlayerHandRec` against its `HandRec` header and per-hand uniqueness invariants.
    pub fn validate_hand_player_rec(
        &self,
        hand: &HandRec,
        local_idx: u32,
        rec: &PlayerHandRec,
        seen_seat_idxs: &mut u32,
        seen_seat_nos: &mut u32,
        seen_player_ids: &mut [u64; 32],
        seen_player_count: &mut usize,
    ) -> Result<()> {
        validate_segment_player_rec(
            &self.dir,
            self.header.segment_id,
            hand,
            local_idx,
            rec,
            seen_seat_idxs,
            seen_seat_nos,
            seen_player_ids,
            seen_player_count,
        )
    }
}

impl Drop for SegmentReader {
    fn drop(&mut self) {
        if matches!(self.payload, SegmentPayload::V2 { .. }) {
            remove_segment_from_global_cache(self.reader_id);
        }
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

fn slice_raw_str<'a>(block_data: &'a [u8], entry: &RawIndexEntry, dir: &Path) -> Result<&'a str> {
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
    std::str::from_utf8(&block_data[start..end]).map_err(|e| StorageError::Corrupt {
        path: dir.join("raw_blocks.zst"),
        detail: format!("invalid UTF-8 in raw hand text: {e}"),
    })
}

fn slice_raw_text(block_data: &[u8], entry: &RawIndexEntry, dir: &Path) -> Result<String> {
    slice_raw_str(block_data, entry, dir).map(str::to_owned)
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

/// Maximum allowed physical `seat_no` across real rooms & H2N4 converters:
/// preserves sparse/empty-chair numbering (e.g. Seat 8 on 7-max or chairs 1..=10 on 6-max)
/// independently of lobby `table_max`, while rejecting invalid chair numbers (`> max(table_max, n_players, 10)` or `> 31`).
#[inline]
pub fn max_valid_seat_no(hand: &HandRec) -> u8 {
    hand.table_max.max(hand.n_players).max(10).min(31)
}

struct FastHandDupTracker {
    prev: Option<u64>,
    seen_ordered: Vec<u64>,
    fallback: Option<HashSet<u64>>,
}

impl FastHandDupTracker {
    #[inline]
    fn key(hand_local_idx: u32, seat_idx: u8) -> u64 {
        ((hand_local_idx as u64) << 8) | (seat_idx as u64)
    }

    #[inline]
    fn new() -> Self {
        Self {
            prev: None,
            seen_ordered: Vec::new(),
            fallback: None,
        }
    }

    #[inline]
    fn clear(&mut self) {
        self.prev = None;
        self.seen_ordered.clear();
        self.fallback = None;
    }

    #[inline]
    fn insert(&mut self, key: u64) -> bool {
        if let Some(ref mut set) = self.fallback {
            return set.insert(key);
        }
        match self.prev {
            None => {
                self.prev = Some(key);
                self.seen_ordered.push(key);
                true
            }
            Some(p) if key > p => {
                self.prev = Some(key);
                self.seen_ordered.push(key);
                true
            }
            Some(p) if key == p => false,
            Some(_) => {
                let mut set: HashSet<u64> = self.seen_ordered.iter().copied().collect();
                let ok = set.insert(key);
                self.fallback = Some(set);
                ok
            }
        }
    }
}

fn validate_segment_player_rec(
    seg_dir: &Path,
    seg_id: u32,
    hand: &HandRec,
    local_idx: u32,
    rec: &PlayerHandRec,
    seen_seat_idxs: &mut u32,
    seen_seat_nos: &mut u32,
    seen_player_ids: &mut [u64; 32],
    seen_player_count: &mut usize,
) -> Result<()> {
    if rec.hand_local_idx != local_idx || rec.hand_uid != hand.hand_uid {
        return Err(StorageError::Corrupt {
            path: seg_dir.to_path_buf(),
            detail: format!(
                "segment {seg_id} player record mismatch (idx={} vs {local_idx}, uid={} vs {})",
                rec.hand_local_idx, rec.hand_uid, hand.hand_uid
            ),
        });
    }
    if rec.player_id == 0 {
        return Err(StorageError::Corrupt {
            path: seg_dir.to_path_buf(),
            detail: format!("segment {seg_id} player_id=0 in hand {local_idx}"),
        });
    }
    if *seen_player_count >= 32 {
        return Err(StorageError::Corrupt {
            path: seg_dir.to_path_buf(),
            detail: format!("segment {seg_id} excessive player count in hand {local_idx}"),
        });
    }
    seen_player_ids[*seen_player_count] = rec.player_id;
    *seen_player_count += 1;

    if rec.seat_idx >= hand.n_players || rec.seat_idx >= 32 {
        return Err(StorageError::Corrupt {
            path: seg_dir.to_path_buf(),
            detail: format!(
                "segment {seg_id} invalid seat_idx {} for hand {local_idx} (n_players={})",
                rec.seat_idx, hand.n_players
            ),
        });
    }
    let idx_mask = 1u32 << (rec.seat_idx as u32);
    if (*seen_seat_idxs & idx_mask) != 0 {
        return Err(StorageError::Corrupt {
            path: seg_dir.to_path_buf(),
            detail: format!(
                "segment {seg_id} duplicate seat_idx {} in hand {local_idx}",
                rec.seat_idx
            ),
        });
    }
    *seen_seat_idxs |= idx_mask;

    let max_seat_no = max_valid_seat_no(hand);
    if rec.seat_no == 0 || rec.seat_no > max_seat_no || rec.seat_no >= 32 {
        return Err(StorageError::Corrupt {
            path: seg_dir.to_path_buf(),
            detail: format!(
                "segment {seg_id} invalid seat_no {} in hand {local_idx} (max={max_seat_no})",
                rec.seat_no
            ),
        });
    }
    let no_mask = 1u32 << (rec.seat_no as u32);
    if (*seen_seat_nos & no_mask) != 0 {
        return Err(StorageError::Corrupt {
            path: seg_dir.to_path_buf(),
            detail: format!(
                "segment {seg_id} duplicate seat_no {} in hand {local_idx}",
                rec.seat_no
            ),
        });
    }
    *seen_seat_nos |= no_mask;
    Ok(())
}

fn expected_hand_players_bytes(n_hands: usize, n_player_hands: usize) -> Option<usize> {
    let hdr = 24usize;
    let offsets = n_hands.checked_add(1)?.checked_mul(8)?;
    let positions = n_player_hands.checked_mul(4)?;
    hdr.checked_add(offsets)?.checked_add(positions)
}

fn validate_hand_players_bytes(bytes: &[u8], n_hands: usize, n_player_hands: usize) -> bool {
    let Some(expected) = expected_hand_players_bytes(n_hands, n_player_hands) else {
        return false;
    };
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
    let Ok(offsets) = bytemuck::try_cast_slice::<u8, u64>(&bytes[24..offsets_end]) else {
        return false;
    };
    if bytemuck::try_cast_slice::<u8, u32>(&bytes[offsets_end..]).is_err() {
        return false;
    }
    offsets.first().copied() == Some(0) && offsets.last().copied() == Some(n_player_hands as u64)
}

fn validate_hand_players_mmap(mm: &MmapFile, n_hands: usize, n_player_hands: usize) -> bool {
    validate_hand_players_bytes(mm.as_bytes(), n_hands, n_player_hands)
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

#[cfg(test)]
mod lru_cap_tests {
    use super::*;
    use bytemuck::Zeroable;

    fn mk_events_bytes(target_bytes: usize) -> Arc<[EventV2Rec]> {
        let n = target_bytes.div_ceil(std::mem::size_of::<EventV2Rec>());
        Arc::from(vec![EventV2Rec::zeroed(); n])
    }

    fn mk_players_bytes(target_bytes: usize) -> Arc<[PlayerHandRec]> {
        let n = target_bytes.div_ceil(std::mem::size_of::<PlayerHandRec>());
        Arc::from(vec![PlayerHandRec::zeroed(); n])
    }

    #[test]
    fn block_cache_enforces_combined_seg_cap_and_global_cross_segment_eviction() {
        let mut cache = BlockCache::new(
            GLOBAL_LRU_MAX_BYTES,
            BLOCK_LRU_MAX_BYTES_PER_SEG,
            BLOCK_LRU_SLOTS,
        );

        // 1) Per-kind 16-slot limit
        for b in 0..20 {
            cache.insert_events(1, b, mk_events_bytes(1024));
        }
        assert_eq!(cache.seg_usage.get(&1).unwrap().event_slots, BLOCK_LRU_SLOTS);
        assert!(cache.get_events(1, 0).is_none(), "oldest event block must evict");
        assert!(cache.get_events(1, 19).is_some());

        // 2) Combined event + player bytes per segment strictly <= 4 MiB (Astra repro)
        let seg2 = 2u64;
        for b in 0..6 {
            cache.insert_events(seg2, b, mk_events_bytes(700 * 1024));
            cache.insert_players(seg2, b, mk_players_bytes(700 * 1024));
            let s = cache.seg_usage.get(&seg2).unwrap();
            assert!(
                s.total_bytes <= BLOCK_LRU_MAX_BYTES_PER_SEG,
                "combined event+player bytes {} exceeded 4 MiB",
                s.total_bytes
            );
        }

        // 3) Global 128 MiB cap across 32 cold segments must evict oldest cold segments so #33 caches all 4 blocks cleanly
        cache.remove_segment(1);
        cache.remove_segment(seg2);
        assert_eq!(cache.total_bytes, 0);
        for rid in 10..=42u64 {
            for b in 0..4usize {
                cache.insert_events(rid, b, mk_events_bytes(1000 * 1024));
            }
            assert!(cache.total_bytes <= GLOBAL_LRU_MAX_BYTES);
        }
        // Now insert 4 blocks (4 MiB) for new segment 999 while cache is near 128 MiB: all 4 MUST cache!
        for b in 0..4usize {
            cache.insert_events(999, b, mk_events_bytes(950 * 1024));
        }
        assert!(cache.total_bytes <= GLOBAL_LRU_MAX_BYTES);
        for b in 0..4usize {
            assert!(
                cache.get_events(999, b).is_some(),
                "new segment block {b} was starved at full global cache"
            );
        }
        assert!(
            cache.get_events(10, 0).is_none(),
            "oldest cold segment 10 should have been evicted globally"
        );

        // 4) Segment removal releases bytes cleanly
        let before = cache.total_bytes;
        let seg999_bytes = cache.seg_usage.get(&999).unwrap().total_bytes;
        cache.remove_segment(999);
        assert_eq!(cache.total_bytes, before - seg999_bytes);
        assert!(!cache.seg_usage.contains_key(&999));

        // 5) Oversized single block > 4 MiB is skipped cleanly
        let before_huge = cache.total_bytes;
        cache.insert_events(500, 0, mk_events_bytes(5 * 1024 * 1024));
        assert!(cache.get_events(500, 0).is_none());
        assert_eq!(cache.total_bytes, before_huge);
    }
}
