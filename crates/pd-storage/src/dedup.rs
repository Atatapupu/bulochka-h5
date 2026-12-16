use crate::error::{atomic_write_file, Result, StorageError};
use bytemuck::{Pod, Zeroable};
use memmap2::Mmap;
use pd_model::{hand_flags, pf_flags, GameType, HandRec, PlayerHandRec};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::hash::{BuildHasherDefault, Hasher};
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use xxhash_rust::xxh3::Xxh3;

/// Identity hasher for pre-hashed `u64` keys (`dedup_key` is already XXH3-64).
/// Avoids SipHash overhead on 10M–100M dedup entries (~2.5x faster load & lookup).
#[derive(Default)]
struct IdentityU64Hasher(u64);

impl Hasher for IdentityU64Hasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = self.0.wrapping_mul(0x517cc1b727220a95).wrapping_add(b as u64);
        }
    }
    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.0 = i;
    }
}

type DedupHashMap = HashMap<u64, HandLocation, BuildHasherDefault<IdentityU64Hasher>>;

const DEDUP_SHARDS: usize = 16;

#[repr(align(64))]
struct AlignedDedupShard(RwLock<DedupHashMap>);

/// Route `dedup_key` by bits `[48..51]` so `hashbrown`'s low bucket-index bits and top-7 H2 tag bits stay uniform.
#[inline]
fn dedup_shard_idx(dedup_key: u64) -> usize {
    ((dedup_key >> 48) as usize) & (DEDUP_SHARDS - 1)
}

const DEDUP_MAGIC: [u8; 8] = *b"PDDBDED1";
const DEDUP_MASK_MAGIC: [u8; 8] = *b"PDDBMSK1";
const OVERLAY_MAGIC: [u8; 8] = *b"PDDBOVL1";
const EV_OVERLAY_MAGIC: [u8; 8] = *b"PDEVOV01";
const FILE_VERSION: u32 = 1;
const HEADER_LEN: usize = 16;

/// Persistent record in `dedup.idx` mapping `dedup_key -> (hand_uid, segment_id, local_idx)`.
#[repr(C)]
#[derive(Copy, Clone, Debug, Pod, Zeroable, Eq, PartialEq)]
pub struct DedupEntry {
    pub dedup_key: u64,
    pub hand_uid: u64,
    pub segment_id: u32,
    pub local_idx: u32,
}

const _: () = assert!(std::mem::size_of::<DedupEntry>() == 24);

/// Sentinel `exposed_mask` meaning "loaded from disk `dedup.idx` without yet inspecting segment hole cards".
pub const UNKNOWN_EXPOSED_MASK: u64 = 1u64 << 63;

/// Overflow marker emitted when a seat number >= 62 cannot be represented collision-free in `u64` bits `0..=61`.
/// Never stored into `HandLocation.exposed_mask`, forcing exact per-seat comparison in merge paths.
pub const OVERFLOW_EXPOSED_BIT: u64 = 1u64 << 62;

const DISK_UNKNOWN_EXPOSED_MASK_U16: u16 = 0x8000;
const DISK_EXPOSED_DIRECT_MASK: u64 = 0x3FFF;

/// Expected generation and content hashes for staged compaction replacement logs.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CompactionPendingHashes {
    pub generation: u64,
    pub dedup_idx_hash: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dedup_masks_hash: Option<String>,
    pub card_overlay_hash: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ev_overlay_hash: Option<String>,
}

/// Compute collision-free seat exposure bit for seats `0..=61`, or `OVERFLOW_EXPOSED_BIT` beyond.
#[inline]
pub fn seat_exposed_bit(seat_no: u8) -> u64 {
    if seat_no < 62 {
        1u64 << seat_no
    } else {
        OVERFLOW_EXPOSED_BIT
    }
}

/// Strip or convert overflow/unknown sentinel bits before storing `exposed_mask` in RAM.
#[inline]
pub fn normalize_exposed_mask(mask: u64) -> u64 {
    if (mask & (UNKNOWN_EXPOSED_MASK | OVERFLOW_EXPOSED_BIT)) != 0 {
        UNKNOWN_EXPOSED_MASK
    } else {
        mask
    }
}

/// Encode in-memory 64-bit `exposed_mask` into backward-compatible 2-byte disk `dedup_masks.bin`.
/// Seats `0..=13` round-trip directly; hands with seat >= 14 or unknown masks persist `0x8000`
/// so restarts always fall back to exact per-seat inspection rather than aliasing seats.
#[inline]
pub(crate) fn mask_to_disk_u16(mask: u64) -> u16 {
    if (mask & !DISK_EXPOSED_DIRECT_MASK) != 0 {
        DISK_UNKNOWN_EXPOSED_MASK_U16
    } else {
        mask as u16
    }
}

/// Decode 2-byte disk `dedup_masks.bin` entry into in-memory 64-bit `exposed_mask`.
/// Any entry with bit 14 (`0x4000`, previously aliased across seats >= 14) or bit 15 (`0x8000`)
/// expands to `UNKNOWN_EXPOSED_MASK` so exact inspection populates collision-free RAM bits.
#[inline]
pub(crate) fn mask_from_disk_u16(raw: u16) -> u64 {
    if (raw & 0xC000u16) != 0 {
        UNKNOWN_EXPOSED_MASK
    } else {
        raw as u64
    }
}

/// Minimum hole card count required to mark a seat as fully exposed in `exposed_mask`.
/// Requiring the full hand prevents 1-card showdowns (`shows [Ah]`) or partial PLO shows
/// from blocking later merges of complete Hero hole cards.
#[inline]
pub fn full_hole_card_count(game_type: u8) -> u8 {
    GameType::from_u8(game_type).hole_card_count().max(2)
}

/// Physical location of a stored canonical hand in `.pddb`.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct HandLocation {
    pub hand_uid: u64,
    pub segment_id: u32,
    pub local_idx: u32,
    /// Bitmask of seats `0..=61` known to already have FULL hole cards in base segment
    /// or overlays, or `UNKNOWN_EXPOSED_MASK` when not yet populated / out of mask range.
    pub exposed_mask: u64,
}

const _: () = assert!(std::mem::size_of::<HandLocation>() == 24);

/// Zero-copy read handle shared across parallel import workers to skip already-committed
/// live duplicates BEFORE canonicalize / All-in EV / enrich / DB write lock.
#[derive(Clone)]
pub struct DedupReadHandle {
    shards: Arc<[AlignedDedupShard; DEDUP_SHARDS]>,
    entry_count: Arc<AtomicU64>,
    /// When `true`, DB has zero tombstoned uploads, so every entry in `dedup.idx` is live.
    all_segments_live: bool,
    /// When `all_segments_live == false`, contains segment IDs guaranteed to hold zero tombstoned hands.
    guaranteed_live_segments: Arc<HashSet<u32>>,
    /// Memory-mapped `hands.bin` buffers per segment ID for O(1) cross-verification against `dedup.idx`.
    segment_hands: Arc<HashMap<u32, Arc<Mmap>>>,
    /// Optional set of live overlaid `hand_uid`s awaiting deferred `ev_overlay.log` backfill.
    ev_backfill_pending_uids: Option<Arc<HashSet<u64>>>,
}

impl DedupReadHandle {
    /// Returns `true` iff `dedup_key` is guaranteed to already exist as a live committed hand
    /// AND the target segment `HandRec` matches `(dedup_key, hand_uid)`
    /// AND `incoming_any_mask` exposes NO seat that isn't already fully stored in `.pddb`.
    #[inline]
    pub fn can_fast_skip_duplicate(&self, dedup_key: u64, incoming_any_mask: u64) -> bool {
        if self.entry_count.load(Ordering::Relaxed) == 0 {
            return false;
        }
        let Ok(map) = self.shards[dedup_shard_idx(dedup_key)].0.read() else {
            return false;
        };
        let Some(loc) = map.get(&dedup_key) else {
            return false;
        };
        if !self.all_segments_live && !self.guaranteed_live_segments.contains(&loc.segment_id) {
            return false;
        }
        let Some(mmap) = self.segment_hands.get(&loc.segment_id) else {
            return false;
        };
        let rec_size = std::mem::size_of::<HandRec>();
        let Some(start) = (loc.local_idx as usize).checked_mul(rec_size) else {
            return false;
        };
        let Some(bytes) = start
            .checked_add(rec_size)
            .and_then(|end| mmap.get(start..end))
        else {
            return false;
        };
        let seg_hand: HandRec = bytemuck::pod_read_unaligned(bytes);
        if seg_hand.dedup_key != dedup_key || seg_hand.hand_uid != loc.hand_uid {
            return false;
        }
        if self
            .ev_backfill_pending_uids
            .as_ref()
            .is_some_and(|s| s.contains(&loc.hand_uid))
        {
            return false;
        }
        incoming_any_mask == 0
            || ((incoming_any_mask & (UNKNOWN_EXPOSED_MASK | OVERFLOW_EXPOSED_BIT)) == 0
                && loc.exposed_mask != UNKNOWN_EXPOSED_MASK
                && (incoming_any_mask & !loc.exposed_mask) == 0)
    }
}

/// Non-destructive append-only record in `card_overlay.log` for shared-table revealed hole cards.
#[repr(C)]
#[derive(Copy, Clone, Debug, Pod, Zeroable, Eq, PartialEq)]
pub struct CardOverlayRec {
    pub hand_uid: u64,
    pub upload_id: u32,
    pub seat_no: u8,
    pub hole_len: u8,
    pub hole_cards: [u8; 6],
    pub _pad: [u8; 4],
}

const _: () = assert!(std::mem::size_of::<CardOverlayRec>() == 24);

pub const EV_OVERLAY_FLAG_HAS_ALLIN_EQUITY: u8 = 1 << 0;
pub const EV_OVERLAY_FLAG_CONFLICTING_POT: u8 = 1 << 1;
pub const EV_OVERLAY_FLAG_HAS_EXPOSED_CARDS: u8 = 1 << 2;
pub const EV_OVERLAY_FLAG_TOO_MANY_PLAYERS: u8 = 1 << 3;

#[inline]
pub(crate) fn ev_overlay_flags_from_u32(hf: u32) -> u8 {
    (u8::from((hf & hand_flags::HAS_ALLIN_EQUITY) != 0) * EV_OVERLAY_FLAG_HAS_ALLIN_EQUITY)
        | (u8::from((hf & hand_flags::ALLIN_EV_CONFLICTING_POT) != 0)
            * EV_OVERLAY_FLAG_CONFLICTING_POT)
        | (u8::from((hf & hand_flags::HAS_EXPOSED_CARDS) != 0) * EV_OVERLAY_FLAG_HAS_EXPOSED_CARDS)
        | (u8::from((hf & hand_flags::ALLIN_EV_TOO_MANY_PLAYERS) != 0)
            * EV_OVERLAY_FLAG_TOO_MANY_PLAYERS)
}

/// Non-destructive append-only record in `ev_overlay.log` storing recomputed All-in EV and
/// postflop hand classes whenever duplicate uploads merge newly exposed hole cards onto a hand.
#[repr(C)]
#[derive(Copy, Clone, Debug, Pod, Zeroable, Eq, PartialEq)]
pub struct EvOverlayRec {
    pub hand_uid: u64,
    pub ev_net_units: i64,
    pub upload_id: u32,
    pub seat_no: u8,
    pub flags: u8,
    pub flop_hand_class: u8,
    pub turn_hand_class: u8,
    pub river_hand_class: u8,
    pub _pad: [u8; 3],
    pub ev_seq: u32,
}

const _: () = assert!(std::mem::size_of::<EvOverlayRec>() == 32);

/// In-memory + persistent deduplication index (`dedup.idx`) and shared-table card/EV overlay logs.
///
/// Sharded 16-way on cache-line boundaries and loaded **lazily** on first write (`append_upload_chunk` /
/// `ensure_dedup_loaded`) so opening a 10M–100M-hand database for read/analytics starts in <100 ms with ~30 MB RAM.
/// Card/EV overlays live in flat sorted `Vec`s (`24 B/rec` & `32 B/rec`, zero per-record `Vec` allocations)
/// paired with `OverlayBloom` + O(|tombstoned|) per-upload stats maps.
pub struct DedupStore {
    dedup_path: PathBuf,
    masks_path: PathBuf,
    overlay_path: PathBuf,
    ev_overlay_path: PathBuf,
    dedup_loaded: bool,
    shards: Arc<[AlignedDedupShard; DEDUP_SHARDS]>,
    entry_count: Arc<AtomicU64>,
    overlays_base: Vec<CardOverlayRec>,
    overlays_tail: Vec<CardOverlayRec>,
    overlay_bloom: OverlayBloom,
    by_upload_stats: HashMap<u32, (u64, u64)>,
    total_overlay_count: u64,
    total_overlay_hash_sum: u64,
    ev_overlays_base: Vec<EvOverlayRec>,
    ev_overlays_tail: Vec<EvOverlayRec>,
    ev_overlay_bloom: OverlayBloom,
    by_upload_ev_stats: HashMap<u32, (u64, u64)>,
    total_ev_overlay_count: u64,
    total_ev_overlay_hash_sum: u64,
    next_ev_seq: u32,
}

/// Error returned by [`DedupStore::commit_ev_overlays_append`], distinguishing a clean
/// commit/storage failure (where `ev_overlay.log` was rewound) from a failed log rollback
/// (requiring recovery latch + reopen).
#[allow(dead_code)]
pub(crate) enum EvOverlayCommitError {
    Storage(StorageError),
    RollbackFailed {
        commit_err: Option<StorageError>,
        rollback_err: StorageError,
    },
}

impl DedupStore {
    pub fn open_or_create(
        dedup_path: PathBuf,
        overlay_path: PathBuf,
        read_only: bool,
    ) -> Result<Self> {
        Self::open_or_create_cancellable_with_limits(
            dedup_path,
            overlay_path,
            read_only,
            None,
            None,
            None,
        )
    }

    pub fn open_or_create_cancellable(
        dedup_path: PathBuf,
        overlay_path: PathBuf,
        read_only: bool,
        cancel: Option<&AtomicBool>,
    ) -> Result<Self> {
        Self::open_or_create_cancellable_with_limits(
            dedup_path,
            overlay_path,
            read_only,
            None,
            None,
            cancel,
        )
    }

    pub fn open_or_create_cancellable_with_limits(
        dedup_path: PathBuf,
        overlay_path: PathBuf,
        read_only: bool,
        committed_overlays: Option<u64>,
        committed_ev_overlays: Option<u64>,
        cancel: Option<&AtomicBool>,
    ) -> Result<Self> {
        let masks_path = dedup_path.with_file_name("dedup_masks.bin");
        let ev_overlay_path = overlay_path.with_file_name("ev_overlay.log");
        let shards = Arc::new(std::array::from_fn(|_| {
            AlignedDedupShard(RwLock::new(DedupHashMap::default()))
        }));
        let entry_count = Arc::new(AtomicU64::new(0));

        let dedup_loaded = if dedup_path.exists() {
            // Validate only the 16-byte header on open (O(1) syscall, zero RAM!)
            validate_log_header(&dedup_path, &DEDUP_MAGIC)?;
            let meta_len = fs::metadata(&dedup_path)?.len() as usize;
            meta_len <= HEADER_LEN
        } else {
            if !read_only {
                init_log_file(&dedup_path, &DEDUP_MAGIC)?;
                init_log_file(&masks_path, &DEDUP_MASK_MAGIC)?;
            }
            true
        };

        if let Some(exp_ov) = committed_overlays {
            if exp_ov > 0 {
                let on_disk = on_disk_pod_count(&overlay_path, std::mem::size_of::<CardOverlayRec>());
                if !overlay_path.exists() || on_disk < exp_ov {
                    return Err(StorageError::Corrupt {
                        path: overlay_path.clone(),
                        detail: format!(
                            "card_overlay.log truncated ({on_disk} < manifest overlay_committed_count {exp_ov})"
                        ),
                    });
                }
            }
            if !read_only && overlay_path.exists() {
                truncate_pod_log_to_committed(
                    &overlay_path,
                    std::mem::size_of::<CardOverlayRec>(),
                    exp_ov,
                )?;
            }
        }
        let mut overlays_base: Vec<CardOverlayRec> = if overlay_path.exists() {
            stream_pod_log_cancellable(&overlay_path, &OVERLAY_MAGIC, committed_overlays, cancel)?
        } else {
            if !read_only {
                init_log_file(&overlay_path, &OVERLAY_MAGIC)?;
            }
            Vec::new()
        };

        if !overlays_base.is_empty() {
            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                return Err(StorageError::Cancelled);
            }
            let already_sorted = overlays_base.windows(2).all(|w| {
                (w[0].hand_uid, w[0].seat_no, w[0].upload_id)
                    <= (w[1].hand_uid, w[1].seat_no, w[1].upload_id)
            });
            if !already_sorted {
                overlays_base.sort_unstable_by_key(|r| (r.hand_uid, r.seat_no, r.upload_id));
            }
        }
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err(StorageError::Cancelled);
        }

        if let Some(exp_ev) = committed_ev_overlays {
            if exp_ev > 0 {
                let on_disk = on_disk_pod_count(&ev_overlay_path, std::mem::size_of::<EvOverlayRec>());
                if !ev_overlay_path.exists() || on_disk < exp_ev {
                    return Err(StorageError::Corrupt {
                        path: ev_overlay_path.clone(),
                        detail: format!(
                            "ev_overlay.log truncated ({on_disk} < manifest ev_overlay_committed_count {exp_ev})"
                        ),
                    });
                }
            }
            if !read_only && ev_overlay_path.exists() {
                truncate_pod_log_to_committed(
                    &ev_overlay_path,
                    std::mem::size_of::<EvOverlayRec>(),
                    exp_ev,
                )?;
            }
        }
        let mut ev_overlays_base: Vec<EvOverlayRec> = if ev_overlay_path.exists() {
            stream_pod_log_cancellable(
                &ev_overlay_path,
                &EV_OVERLAY_MAGIC,
                committed_ev_overlays,
                cancel,
            )?
        } else {
            Vec::new()
        };
        if !ev_overlays_base.is_empty() {
            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                return Err(StorageError::Cancelled);
            }
            let already_sorted = ev_overlays_base.windows(2).all(|w| {
                (w[0].hand_uid, w[0].seat_no, w[0].ev_seq, w[0].upload_id)
                    <= (w[1].hand_uid, w[1].seat_no, w[1].ev_seq, w[1].upload_id)
            });
            if !already_sorted {
                ev_overlays_base
                    .sort_by_key(|r| (r.hand_uid, r.seat_no, r.ev_seq, r.upload_id));
            }
        }
        let max_ev_seq_seen = ev_overlays_base.iter().map(|r| r.ev_seq).max().unwrap_or(0);
        let next_ev_seq = (max_ev_seq_seen as u64)
            .max(ev_overlays_base.len() as u64)
            .saturating_add(1)
            .min(u32::MAX as u64) as u32;

        let (by_upload_stats, total_overlay_count, total_overlay_hash_sum, overlay_bloom) =
            build_overlay_indices(&overlays_base);
        let (by_upload_ev_stats, total_ev_overlay_count, total_ev_overlay_hash_sum, ev_overlay_bloom) =
            build_ev_overlay_indices(&ev_overlays_base);

        Ok(Self {
            dedup_path,
            masks_path,
            overlay_path,
            ev_overlay_path,
            dedup_loaded,
            shards,
            entry_count,
            overlays_base,
            overlays_tail: Vec::new(),
            overlay_bloom,
            by_upload_stats,
            total_overlay_count,
            total_overlay_hash_sum,
            ev_overlays_base,
            ev_overlays_tail: Vec::new(),
            ev_overlay_bloom,
            by_upload_ev_stats,
            total_ev_overlay_count,
            total_ev_overlay_hash_sum,
            next_ev_seq,
        })
    }

    #[inline]
    pub fn on_disk_overlay_count(&self) -> u64 {
        on_disk_pod_count(&self.overlay_path, std::mem::size_of::<CardOverlayRec>())
    }

    #[inline]
    pub fn on_disk_ev_overlay_count(&self) -> u64 {
        on_disk_pod_count(&self.ev_overlay_path, std::mem::size_of::<EvOverlayRec>())
    }

    #[inline]
    pub fn is_dedup_loaded(&self) -> bool {
        self.dedup_loaded
    }

    /// Number of complete committed `DedupEntry` records currently in `dedup.idx` on disk.
    pub fn on_disk_entry_count(&self) -> u64 {
        fs::metadata(&self.dedup_path)
            .map(|m| {
                m.len().saturating_sub(HEADER_LEN as u64)
                    / (std::mem::size_of::<DedupEntry>() as u64)
            })
            .unwrap_or(0)
    }

    /// Truncate uncommitted crash tails in `dedup.idx` and `dedup_masks.bin` back to `committed_count`.
    pub fn truncate_to_committed(&mut self, committed_count: u64) -> Result<()> {
        let target_dedup_len =
            (HEADER_LEN as u64).saturating_add(committed_count * std::mem::size_of::<DedupEntry>() as u64);
        if self.dedup_path.exists() {
            let cur = fs::metadata(&self.dedup_path)?.len();
            if cur > target_dedup_len {
                let f = OpenOptions::new().write(true).open(&self.dedup_path)?;
                f.set_len(target_dedup_len)?;
                f.sync_all()?;
                if committed_count == 0 {
                    for shard in self.shards.iter() {
                        if let Ok(mut map) = shard.0.write() {
                            map.clear();
                        }
                    }
                    self.entry_count.store(0, Ordering::Release);
                    self.dedup_loaded = true;
                } else {
                    self.entry_count.store(0, Ordering::Release);
                    self.dedup_loaded = false;
                }
            }
        }
        let target_mask_len = (HEADER_LEN as u64).saturating_add(committed_count * 2);
        if self.masks_path.exists() {
            let cur = fs::metadata(&self.masks_path)?.len();
            if cur > target_mask_len {
                let f = OpenOptions::new().write(true).open(&self.masks_path)?;
                f.set_len(target_mask_len)?;
                f.sync_all()?;
            }
        }
        Ok(())
    }

    /// Returns `true` when `dedup.idx` has records on disk and `dedup_masks.bin` is missing,
    /// corrupt, or shorter than `dedup.idx` (e.g. DBs created before v5.0.7 or after overlay rollback).
    pub fn masks_need_backfill(&self) -> bool {
        let dedup_cnt = self.on_disk_entry_count();
        if dedup_cnt == 0 {
            return false;
        }
        if !self.masks_path.exists() {
            return true;
        }
        let Ok(mut mf) = File::open(&self.masks_path) else {
            return true;
        };
        let Ok(mlen) = mf.metadata().map(|m| m.len()) else {
            return true;
        };
        if mlen < HEADER_LEN as u64 || (mlen - HEADER_LEN as u64) / 2 != dedup_cnt {
            return true;
        }
        let mut mhdr = [0u8; HEADER_LEN];
        if mf.read_exact(&mut mhdr).is_err() {
            return true;
        }
        &mhdr[0..8] != DEDUP_MASK_MAGIC.as_slice()
            || u32::from_le_bytes(mhdr[8..12].try_into().unwrap()) != FILE_VERSION
    }

    /// Rebuild `dedup_masks.bin` atomically by streaming `dedup.idx` and consulting `mask_for_loc(seg_id, local_idx)`,
    /// also updating the in-memory `by_dedup_key` masks if already loaded.
    pub fn backfill_masks_from_segments<F>(&mut self, mask_for_loc: F) -> Result<u64>
    where
        F: Fn(u32, u32) -> u64,
    {
        self.backfill_masks_from_segments_cancellable(None, mask_for_loc)
    }

    /// Cancellable variant of [`DedupStore::backfill_masks_from_segments`].
    pub fn backfill_masks_from_segments_cancellable<F>(
        &mut self,
        cancel: Option<&AtomicBool>,
        mask_for_loc: F,
    ) -> Result<u64>
    where
        F: Fn(u32, u32) -> u64,
    {
        if !self.dedup_path.exists() {
            return Ok(0);
        }
        let file = File::open(&self.dedup_path)?;
        let file_len = file.metadata()?.len() as usize;
        if file_len <= HEADER_LEN {
            init_log_file(&self.masks_path, &DEDUP_MASK_MAGIC)?;
            return Ok(0);
        }
        let mut reader = BufReader::with_capacity(256 * 1024, file);
        let mut hdr = [0u8; HEADER_LEN];
        reader.read_exact(&mut hdr)?;
        if &hdr[0..8] != DEDUP_MAGIC.as_slice() {
            return Err(StorageError::Corrupt {
                path: self.dedup_path.clone(),
                detail: "invalid log file magic".into(),
            });
        }
        let rec_size = std::mem::size_of::<DedupEntry>();
        let complete_count = (file_len - HEADER_LEN) / rec_size;

        let tmp_masks = self.masks_path.with_file_name("dedup_masks.bin.tmp");
        let out_file = File::create(&tmp_masks)?;
        let mut mw = BufWriter::with_capacity(256 * 1024, out_file);
        let mut mhdr = [0u8; HEADER_LEN];
        mhdr[0..8].copy_from_slice(&DEDUP_MASK_MAGIC);
        mhdr[8..12].copy_from_slice(&FILE_VERSION.to_le_bytes());
        mw.write_all(&mhdr)?;

        const BATCH_RECS: usize = 8192;
        let mut buf = vec![0u8; BATCH_RECS * rec_size];
        let mut mask_batch = Vec::<u16>::with_capacity(BATCH_RECS);
        let mut remaining_bytes = complete_count * rec_size;
        let mut shard_updates: [Vec<(u64, u32, u32, u64)>; DEDUP_SHARDS] =
            std::array::from_fn(|_| Vec::new());

        while remaining_bytes > 0 {
            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                drop(mw);
                let _ = fs::remove_file(&tmp_masks);
                return Err(StorageError::Cancelled);
            }
            let to_read = remaining_bytes.min(buf.len());
            reader.read_exact(&mut buf[..to_read])?;
            mask_batch.clear();
            if self.dedup_loaded {
                for v in &mut shard_updates {
                    v.clear();
                }
            }
            for chunk in buf[..to_read].chunks_exact(rec_size) {
                let e: DedupEntry = bytemuck::pod_read_unaligned(chunk);
                let raw_m = mask_for_loc(e.segment_id, e.local_idx);
                let m = normalize_exposed_mask(raw_m);
                mask_batch.push(mask_to_disk_u16(m));
                if self.dedup_loaded {
                    shard_updates[dedup_shard_idx(e.dedup_key)]
                        .push((e.dedup_key, e.segment_id, e.local_idx, m));
                }
            }
            if self.dedup_loaded {
                for (si, updates) in shard_updates.iter().enumerate() {
                    if updates.is_empty() {
                        continue;
                    }
                    let mut map = self.shards[si].0.write().unwrap_or_else(|e| e.into_inner());
                    for &(dkey, seg_id, local_idx, m) in updates {
                        if let Some(loc) = map.get_mut(&dkey) {
                            if loc.segment_id == seg_id && loc.local_idx == local_idx {
                                loc.exposed_mask = m;
                            }
                        }
                    }
                }
            }
            mw.write_all(bytemuck::cast_slice(&mask_batch))?;
            remaining_bytes -= to_read;
        }
        mw.flush()?;
        mw.get_ref().sync_all()?;
        drop(mw);
        fs::rename(&tmp_masks, &self.masks_path)?;
        Ok(complete_count as u64)
    }

    /// Create a zero-copy read handle shared across parallel import workers.
    pub fn read_handle(
        &self,
        all_segments_live: bool,
        guaranteed_live_segments: HashSet<u32>,
        segment_hands: HashMap<u32, Arc<Mmap>>,
        ev_backfill_pending_uids: Option<Arc<HashSet<u64>>>,
    ) -> DedupReadHandle {
        DedupReadHandle {
            shards: Arc::clone(&self.shards),
            entry_count: Arc::clone(&self.entry_count),
            all_segments_live,
            guaranteed_live_segments: Arc::new(guaranteed_live_segments),
            segment_hands: Arc::new(segment_hands),
            ev_backfill_pending_uids,
        }
    }

    /// Lazily stream `dedup.idx` into memory using a 256 KiB buffer and identity `u64` hashing
    /// (avoids the 2x peak RAM spike of `fs::read` + `Vec<DedupEntry>`).
    pub fn ensure_dedup_loaded(&mut self) -> Result<()> {
        self.ensure_dedup_loaded_cancellable(None)
    }

    /// Cancellable variant of [`DedupStore::ensure_dedup_loaded`].
    pub fn ensure_dedup_loaded_cancellable(&mut self, cancel: Option<&AtomicBool>) -> Result<()> {
        if self.dedup_loaded {
            return Ok(());
        }
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err(StorageError::Cancelled);
        }
        if !self.dedup_path.exists() {
            self.entry_count.store(0, Ordering::Release);
            self.dedup_loaded = true;
            return Ok(());
        }
        let file = File::open(&self.dedup_path)?;
        let file_len = file.metadata()?.len() as usize;
        if file_len == 0 {
            self.entry_count.store(0, Ordering::Release);
            self.dedup_loaded = true;
            return Ok(());
        }
        if file_len < HEADER_LEN {
            return Err(StorageError::Corrupt {
                path: self.dedup_path.clone(),
                detail: format!("file too small ({file_len} bytes)"),
            });
        }

        let mut reader = BufReader::with_capacity(256 * 1024, file);
        let mut hdr = [0u8; HEADER_LEN];
        reader.read_exact(&mut hdr)?;
        if &hdr[0..8] != DEDUP_MAGIC.as_slice() {
            return Err(StorageError::Corrupt {
                path: self.dedup_path.clone(),
                detail: "invalid log file magic".into(),
            });
        }
        let version = u32::from_le_bytes(hdr[8..12].try_into().unwrap());
        if version != FILE_VERSION {
            return Err(StorageError::UnsupportedVersion {
                path: self.dedup_path.clone(),
                found: version,
                expected: FILE_VERSION,
            });
        }

        let rec_size = std::mem::size_of::<DedupEntry>();
        let payload_len = file_len - HEADER_LEN;
        let complete_count = payload_len / rec_size;

        // Open optional sibling `dedup_masks.bin` (2 bytes/hand) for instant O(1) duplicate
        // skip across app restarts without touching compressed segment player blocks!
        let mut mask_reader: Option<BufReader<File>> = if self.masks_path.exists() {
            if let Ok(mf) = File::open(&self.masks_path) {
                let mlen = mf.metadata().map(|m| m.len() as usize).unwrap_or(0);
                if mlen >= HEADER_LEN && (mlen - HEADER_LEN) / 2 >= complete_count {
                    let mut br = BufReader::with_capacity(64 * 1024, mf);
                    let mut mhdr = [0u8; HEADER_LEN];
                    if br.read_exact(&mut mhdr).is_ok()
                        && &mhdr[0..8] == DEDUP_MASK_MAGIC.as_slice()
                        && u32::from_le_bytes(mhdr[8..12].try_into().unwrap()) == FILE_VERSION
                    {
                        Some(br)
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        };

        let per_shard_cap = (complete_count / DEDUP_SHARDS).saturating_add(64);
        for shard in self.shards.iter() {
            let mut map = shard.0.write().unwrap_or_else(|e| e.into_inner());
            map.clear();
            map.reserve(per_shard_cap);
        }

        // Stream 8192 records (192 KiB) at a time directly into shards (zero full-file copy).
        const BATCH_RECS: usize = 8192;
        let mut buf = vec![0u8; BATCH_RECS * rec_size];
        let mut mbuf = vec![0u8; BATCH_RECS * 2];
        let mut shard_batches: [Vec<(u64, HandLocation)>; DEDUP_SHARDS] =
            std::array::from_fn(|_| Vec::with_capacity(BATCH_RECS / DEDUP_SHARDS + 64));
        let mut remaining_bytes = complete_count * rec_size;
        while remaining_bytes > 0 {
            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                self.unload_dedup_index();
                return Err(StorageError::Cancelled);
            }
            let to_read = remaining_bytes.min(buf.len());
            reader.read_exact(&mut buf[..to_read])?;
            let batch_recs = to_read / rec_size;
            let has_masks = if let Some(ref mut mr) = mask_reader {
                mr.read_exact(&mut mbuf[..batch_recs * 2]).is_ok()
            } else {
                false
            };
            for v in &mut shard_batches {
                v.clear();
            }
            for (idx, chunk) in buf[..to_read].chunks_exact(rec_size).enumerate() {
                let e: DedupEntry = bytemuck::pod_read_unaligned(chunk);
                let exposed_mask = if has_masks {
                    mask_from_disk_u16(u16::from_le_bytes([mbuf[idx * 2], mbuf[idx * 2 + 1]]))
                } else {
                    UNKNOWN_EXPOSED_MASK
                };
                shard_batches[dedup_shard_idx(e.dedup_key)].push((
                    e.dedup_key,
                    HandLocation {
                        hand_uid: e.hand_uid,
                        segment_id: e.segment_id,
                        local_idx: e.local_idx,
                        exposed_mask,
                    },
                ));
            }
            for (si, entries) in shard_batches.iter().enumerate() {
                if entries.is_empty() {
                    continue;
                }
                let mut map = self.shards[si].0.write().unwrap_or_else(|e| e.into_inner());
                for &(k, loc) in entries {
                    map.insert(k, loc);
                }
            }
            remaining_bytes -= to_read;
        }
        self.entry_count.store(complete_count as u64, Ordering::Release);
        self.dedup_loaded = true;
        Ok(())
    }

    /// Release the in-memory `dedup.idx` hash table shards to reclaim RAM after bulk imports or compaction.
    pub fn unload_dedup_index(&mut self) {
        for shard in self.shards.iter() {
            if let Ok(mut map) = shard.0.write() {
                *map = DedupHashMap::default();
            }
        }
        self.entry_count.store(0, Ordering::Release);
        self.dedup_loaded = false;
    }

    #[inline]
    pub fn get_by_dedup_key(&self, dedup_key: u64) -> Option<HandLocation> {
        self.shards[dedup_shard_idx(dedup_key)]
            .0
            .read()
            .ok()
            .and_then(|m| m.get(&dedup_key).copied())
    }

    #[inline]
    pub fn set_exposed_mask(&mut self, dedup_key: u64, mask: u64) {
        let clean = normalize_exposed_mask(mask);
        if let Ok(mut map) = self.shards[dedup_shard_idx(dedup_key)].0.write() {
            if let Some(loc) = map.get_mut(&dedup_key) {
                loc.exposed_mask = clean;
            }
        }
    }

    /// Batch-update `exposed_mask` values per shard so chunk dedup never stalls unrelated shards.
    pub fn set_exposed_masks_batch(&mut self, updates: &[(u64, u64)]) {
        if updates.is_empty() {
            return;
        }
        let mut buckets: [Vec<(u64, u64)>; DEDUP_SHARDS] = std::array::from_fn(|_| Vec::new());
        for &(dedup_key, mask) in updates {
            buckets[dedup_shard_idx(dedup_key)].push((dedup_key, normalize_exposed_mask(mask)));
        }
        for (si, bucket) in buckets.iter().enumerate() {
            if bucket.is_empty() {
                continue;
            }
            if let Ok(mut map) = self.shards[si].0.write() {
                for &(dedup_key, clean_mask) in bucket {
                    if let Some(loc) = map.get_mut(&dedup_key) {
                        loc.exposed_mask = clean_mask;
                    }
                }
            }
        }
    }

    #[inline]
    pub fn has_overlays(&self) -> bool {
        self.total_overlay_count > 0 || self.total_ev_overlay_count > 0
    }

    #[inline]
    pub fn has_live_overlays(&self, tombstoned: &HashSet<u32>) -> bool {
        self.live_overlay_count(tombstoned) > 0 || self.live_ev_overlay_count(tombstoned) > 0
    }

    #[inline]
    pub fn has_ev_overlays(&self) -> bool {
        self.total_ev_overlay_count > 0
    }

    #[inline]
    pub fn has_live_ev_overlays(&self, tombstoned: &HashSet<u32>) -> bool {
        self.live_ev_overlay_count(tombstoned) > 0
    }

    #[inline]
    pub fn has_ev_overlays_for_upload(&self, upload_id: u32) -> bool {
        self.by_upload_ev_stats
            .get(&upload_id)
            .is_some_and(|&(cnt, _)| cnt > 0)
    }

    pub fn ev_overlays_for_upload(&self, upload_id: u32) -> Vec<EvOverlayRec> {
        if !self.has_ev_overlays_for_upload(upload_id) {
            return Vec::new();
        }
        self.ev_overlays_base
            .iter()
            .chain(self.ev_overlays_tail.iter())
            .filter(|r| r.upload_id == upload_id)
            .copied()
            .collect()
    }

    /// Return all unique `hand_uid` values touched by `upload_id` in either `card_overlay.log`
    /// or `ev_overlay.log`.
    pub fn overlay_hand_uids_for_upload(&self, upload_id: u32) -> HashSet<u64> {
        let mut uids = HashSet::new();
        if self.has_overlays_for_upload(upload_id) {
            for r in self.overlays_base.iter().chain(self.overlays_tail.iter()) {
                if r.upload_id == upload_id {
                    uids.insert(r.hand_uid);
                }
            }
        }
        if self.has_ev_overlays_for_upload(upload_id) {
            for r in self.ev_overlays_base.iter().chain(self.ev_overlays_tail.iter()) {
                if r.upload_id == upload_id {
                    uids.insert(r.hand_uid);
                }
            }
        }
        uids
    }

    /// Return `true` if `hand_uid` has any non-tombstoned record in `card_overlay.log`.
    pub fn has_live_card_overlay_for_hand(&self, hand_uid: u64, tombstoned: &HashSet<u32>) -> bool {
        if self.total_overlay_count == 0 || !self.overlay_bloom.might_contain(hand_uid) {
            return false;
        }
        for slice in [&self.overlays_base, &self.overlays_tail] {
            let start = slice.partition_point(|r| r.hand_uid < hand_uid);
            for rec in &slice[start..] {
                if rec.hand_uid != hand_uid {
                    break;
                }
                if !tombstoned.contains(&rec.upload_id) {
                    return true;
                }
            }
        }
        false
    }

    /// Highest non-tombstoned `upload_id` among `card_overlay.log` records for `hand_uid` (`0` if none).
    pub fn max_live_card_overlay_upload_id(&self, hand_uid: u64, tombstoned: &HashSet<u32>) -> u32 {
        if self.total_overlay_count == 0 || !self.overlay_bloom.might_contain(hand_uid) {
            return 0;
        }
        let mut best = 0u32;
        for slice in [&self.overlays_base, &self.overlays_tail] {
            let start = slice.partition_point(|r| r.hand_uid < hand_uid);
            for rec in &slice[start..] {
                if rec.hand_uid != hand_uid {
                    break;
                }
                if !tombstoned.contains(&rec.upload_id) {
                    best = best.max(rec.upload_id);
                }
            }
        }
        best
    }

    /// Return all unique `hand_uid`s that have a live `card_overlay.log` record without a live `ev_overlay.log` record.
    pub fn unbackfilled_card_overlay_hand_uids(&self, tombstoned: &HashSet<u32>) -> HashSet<u64> {
        let mut out = HashSet::new();
        let mut seen = HashSet::new();
        for rec in self.overlays_base.iter().chain(self.overlays_tail.iter()) {
            if !tombstoned.contains(&rec.upload_id) && seen.insert(rec.hand_uid) {
                if !self.has_live_ev_overlay_for_hand(rec.hand_uid, tombstoned) {
                    out.insert(rec.hand_uid);
                }
            }
        }
        out
    }

    /// Return `true` if `hand_uid` has any non-tombstoned record in `ev_overlay.log`.
    pub fn has_live_ev_overlay_for_hand(&self, hand_uid: u64, tombstoned: &HashSet<u32>) -> bool {
        if self.total_ev_overlay_count == 0 || !self.ev_overlay_bloom.might_contain(hand_uid) {
            return false;
        }
        for slice in [&self.ev_overlays_base, &self.ev_overlays_tail] {
            let start = slice.partition_point(|r| r.hand_uid < hand_uid);
            for rec in &slice[start..] {
                if rec.hand_uid != hand_uid {
                    break;
                }
                if !tombstoned.contains(&rec.upload_id) {
                    return true;
                }
            }
        }
        false
    }

    /// Collect all unique `hand_uid` values currently present in live (non-tombstoned) `card_overlay.log`.
    pub fn live_card_overlay_hand_uids(&self, tombstoned: &HashSet<u32>) -> Vec<u64> {
        let mut set = HashSet::new();
        for rec in self.overlays_base.iter().chain(self.overlays_tail.iter()) {
            if !tombstoned.contains(&rec.upload_id) {
                set.insert(rec.hand_uid);
            }
        }
        let mut out: Vec<u64> = set.into_iter().collect();
        out.sort_unstable();
        out
    }

    fn stamp_ev_seq(&self, ev_overlays: &[EvOverlayRec]) -> (Vec<EvOverlayRec>, u32) {
        let mut stamped = ev_overlays.to_vec();
        let mut seq = self.next_ev_seq.max(1);
        for rec in &mut stamped {
            if rec.ev_seq == 0 {
                rec.ev_seq = seq;
                seq = seq.saturating_add(1);
            } else {
                seq = seq.max(rec.ev_seq.saturating_add(1));
            }
        }
        (stamped, seq)
    }

    /// Append rollback/backfill EV overlay records to `ev_overlay.log` non-destructively, run
    /// `commit(new_ev_committed_count)` inside SQLite WAL, and rewind `ev_overlay.log` automatically
    /// if SQLite returns `Err` or `Ok(false)`.
    pub(crate) fn commit_ev_overlays_append(
        &mut self,
        ev_overlays: &[EvOverlayRec],
        expected_prev_cnt: Option<u64>,
        fail_rollback_for_test: bool,
        commit: impl FnOnce(u64) -> Result<bool>,
    ) -> std::result::Result<Option<u64>, EvOverlayCommitError> {
        let prev_cnt = self.on_disk_ev_overlay_count();
        if let Some(exp) = expected_prev_cnt {
            if prev_cnt != exp {
                return Err(EvOverlayCommitError::Storage(StorageError::Corrupt {
                    path: self.ev_overlay_path.clone(),
                    detail: format!(
                        "ev_overlay.log count mismatch before append: on_disk={prev_cnt}, expected={exp}"
                    ),
                }));
            }
        }
        let (stamped, next_seq) = if ev_overlays.is_empty() {
            (Vec::new(), self.next_ev_seq)
        } else {
            self.stamp_ev_seq(ev_overlays)
        };
        let new_cnt = prev_cnt + stamped.len() as u64;
        let has_appended = !stamped.is_empty();
        let mut logs = ChunkAppends::default();
        let res = (|| -> Result<bool> {
            if has_appended {
                append_pod_records(&mut logs, &self.ev_overlay_path, &EV_OVERLAY_MAGIC, &stamped)?;
            }
            commit(new_cnt)
        })();
        let do_rollback = |logs: ChunkAppends| -> Result<()> {
            if has_appended && fail_rollback_for_test {
                drop(logs);
                return Err(StorageError::Io(std::io::Error::other(
                    "injected ev_overlay log rollback failure",
                )));
            }
            logs.rollback()
        };
        match res {
            Ok(true) => {
                if has_appended {
                    self.next_ev_seq = next_seq;
                    self.index_ev_overlays(&stamped);
                }
                Ok(Some(new_cnt))
            }
            Ok(false) => match do_rollback(logs) {
                Ok(()) => Ok(None),
                Err(rb_err) => Err(EvOverlayCommitError::RollbackFailed {
                    commit_err: None,
                    rollback_err: rb_err,
                }),
            },
            Err(e) => match do_rollback(logs) {
                Ok(()) => Err(EvOverlayCommitError::Storage(e)),
                Err(rb_err) => Err(EvOverlayCommitError::RollbackFailed {
                    commit_err: Some(e),
                    rollback_err: rb_err,
                }),
            },
        }
    }

    /// Returns `true` if `upload_id` contributed any record in `card_overlay.log` (O(1)).
    #[inline]
    pub fn has_overlays_for_upload(&self, upload_id: u32) -> bool {
        self.by_upload_stats
            .get(&upload_id)
            .is_some_and(|&(cnt, _)| cnt > 0)
    }

    /// Delete stale `dedup_masks.bin` and unload in-memory dedup map.
    /// Prefer [`DedupStore::invalidate_masks_for_overlay_upload`] on upload rollback.
    pub fn invalidate_masks_file(&mut self) {
        let _ = fs::remove_file(&self.masks_path);
        self.unload_dedup_index();
    }

    /// Reset `exposed_mask` to `UNKNOWN_EXPOSED_MASK` ONLY for hands touched by `upload_id`
    /// overlays (both in `dedup_masks.bin` and in loaded RAM shards), preserving valid masks for
    /// all unaffected hands so rolling back a small upload never forces a full-DB Zstd backfill.
    pub fn invalidate_masks_for_overlay_upload(&mut self, upload_id: u32) -> Result<u64> {
        if !self.has_overlays_for_upload(upload_id) {
            return Ok(0);
        }
        let mut affected_uids: HashSet<u64> = HashSet::new();
        for rec in self.overlays_base.iter().chain(self.overlays_tail.iter()) {
            if rec.upload_id == upload_id {
                affected_uids.insert(rec.hand_uid);
            }
        }
        if affected_uids.is_empty() {
            return Ok(0);
        }

        let masks_aligned = self.masks_path.exists() && !self.masks_need_backfill();
        if !masks_aligned && !self.dedup_loaded {
            return Ok(0);
        }
        if !self.dedup_path.exists() {
            return Ok(0);
        }

        let dedup_file = File::open(&self.dedup_path)?;
        let dedup_len = dedup_file.metadata()?.len() as usize;
        let rec_size = std::mem::size_of::<DedupEntry>();
        if dedup_len < HEADER_LEN + rec_size {
            return Ok(0);
        }

        let complete_count = (dedup_len - HEADER_LEN) / rec_size;
        let mut reader = BufReader::with_capacity(256 * 1024, dedup_file);
        let mut hdr = [0u8; HEADER_LEN];
        reader.read_exact(&mut hdr)?;
        if &hdr[0..8] != DEDUP_MAGIC.as_slice() {
            return Err(StorageError::Corrupt {
                path: self.dedup_path.clone(),
                detail: "invalid log file magic".into(),
            });
        }

        let mut mask_file = if masks_aligned {
            Some(OpenOptions::new().read(true).write(true).open(&self.masks_path)?)
        } else {
            None
        };

        const BATCH_RECS: usize = 8192;
        let mut buf = vec![0u8; BATCH_RECS * rec_size];
        let mut remaining = complete_count * rec_size;
        let mut global_idx = 0u64;
        let mut updated_count = 0u64;
        let mut shard_updates: [Vec<u64>; DEDUP_SHARDS] = std::array::from_fn(|_| Vec::new());
        let unknown_bytes = DISK_UNKNOWN_EXPOSED_MASK_U16.to_le_bytes();

        while remaining > 0 {
            let to_read = remaining.min(buf.len());
            reader.read_exact(&mut buf[..to_read])?;
            if self.dedup_loaded {
                for v in &mut shard_updates {
                    v.clear();
                }
            }
            for (local_i, chunk) in buf[..to_read].chunks_exact(rec_size).enumerate() {
                let e: DedupEntry = bytemuck::pod_read_unaligned(chunk);
                if affected_uids.contains(&e.hand_uid) {
                    if let Some(ref mut mf) = mask_file {
                        let offset = (HEADER_LEN as u64) + (global_idx + local_i as u64) * 2;
                        mf.seek(SeekFrom::Start(offset))?;
                        mf.write_all(&unknown_bytes)?;
                    }
                    if self.dedup_loaded {
                        shard_updates[dedup_shard_idx(e.dedup_key)].push(e.dedup_key);
                    }
                    updated_count += 1;
                }
            }
            if self.dedup_loaded {
                for (si, keys) in shard_updates.iter().enumerate() {
                    if keys.is_empty() {
                        continue;
                    }
                    if let Ok(mut map) = self.shards[si].0.write() {
                        for &dk in keys {
                            if let Some(loc) = map.get_mut(&dk) {
                                loc.exposed_mask = UNKNOWN_EXPOSED_MASK;
                            }
                        }
                    }
                }
            }
            global_idx += (to_read / rec_size) as u64;
            remaining -= to_read;
        }
        if let Some(mf) = mask_file {
            mf.sync_data()?;
        }
        Ok(updated_count)
    }

    /// Append newly committed hands to `dedup.idx` (and aligned `dedup_masks.bin` when present)
    /// and update in-memory index with known seat exposure masks.
    pub fn append_dedup_entries_with_masks(&mut self, entries: &[DedupEntry], masks: &[u64]) -> Result<()> {
        self.commit_chunk_logs(entries, masks, &[], &[], |_| Ok(()))
    }

    /// Append chunk logs without automatically rolling back on failure so callers that published
    /// a manifest before an error can attempt manifest restoration first and preserve referenced
    /// logs/segments if restoration fails.
    pub(crate) fn try_commit_chunk_logs(
        &mut self,
        entries: &[DedupEntry],
        masks: &[u64],
        overlays: &[CardOverlayRec],
        ev_overlays: &[EvOverlayRec],
        commit: impl FnOnce(&mut ChunkAppends) -> Result<()>,
    ) -> std::result::Result<(), (StorageError, ChunkAppends)> {
        let (stamped_ev, next_seq) = if ev_overlays.is_empty() {
            (Vec::new(), self.next_ev_seq)
        } else {
            self.stamp_ev_seq(ev_overlays)
        };
        let mut logs = ChunkAppends::default();
        let result = (|| {
            self.write_dedup_records(&mut logs, entries, masks)?;
            if !overlays.is_empty() {
                append_pod_records(&mut logs, &self.overlay_path, &OVERLAY_MAGIC, overlays)?;
            }
            if !stamped_ev.is_empty() {
                append_pod_records(&mut logs, &self.ev_overlay_path, &EV_OVERLAY_MAGIC, &stamped_ev)?;
            }
            commit(&mut logs)
        })();
        if let Err(err) = result {
            return Err((err, logs));
        }
        self.index_dedup_records(entries, masks);
        self.index_overlays(overlays);
        if !stamped_ev.is_empty() {
            self.next_ev_seq = next_seq;
            self.index_ev_overlays(&stamped_ev);
        }
        Ok(())
    }

    /// Keep each original log length until SQLite accepts the chunk. In particular, parallel
    /// import workers must not be told to skip a hand whose metadata commit can still fail.
    pub(crate) fn commit_chunk_logs(
        &mut self,
        entries: &[DedupEntry],
        masks: &[u64],
        overlays: &[CardOverlayRec],
        ev_overlays: &[EvOverlayRec],
        commit: impl FnOnce(&mut ChunkAppends) -> Result<()>,
    ) -> Result<()> {
        match self.try_commit_chunk_logs(entries, masks, overlays, ev_overlays, commit) {
            Ok(()) => Ok(()),
            Err((err, logs)) => {
                logs.rollback()?;
                Err(err)
            }
        }
    }

    fn write_dedup_records(
        &self,
        logs: &mut ChunkAppends,
        entries: &[DedupEntry],
        masks: &[u64],
    ) -> Result<()> {
        if entries.is_empty() {
            return Ok(());
        }
        let dedup_pre_count = self.on_disk_entry_count();
        let masks_aligned = if self.masks_path.exists() {
            let mask_pre_count = fs::metadata(&self.masks_path)
                .map(|m| m.len().saturating_sub(HEADER_LEN as u64) / 2)
                .unwrap_or(u64::MAX);
            mask_pre_count == dedup_pre_count
        } else {
            dedup_pre_count == 0
        };

        append_pod_records(logs, &self.dedup_path, &DEDUP_MAGIC, entries)?;
        if masks_aligned {
            let aligned_masks: Vec<u16> = (0..entries.len())
                .map(|i| {
                    masks
                        .get(i)
                        .copied()
                        .map(mask_to_disk_u16)
                        .unwrap_or(DISK_UNKNOWN_EXPOSED_MASK_U16)
                })
                .collect();
            append_pod_records(logs, &self.masks_path, &DEDUP_MASK_MAGIC, &aligned_masks)?;
        }
        Ok(())
    }

    fn index_dedup_records(&mut self, entries: &[DedupEntry], masks: &[u64]) {
        if self.dedup_loaded && !entries.is_empty() {
            let mut buckets: [Vec<(DedupEntry, u64)>; DEDUP_SHARDS] =
                std::array::from_fn(|_| Vec::new());
            for (i, &e) in entries.iter().enumerate() {
                let mask = masks
                    .get(i)
                    .copied()
                    .map(normalize_exposed_mask)
                    .unwrap_or(UNKNOWN_EXPOSED_MASK);
                buckets[dedup_shard_idx(e.dedup_key)].push((e, mask));
            }
            for (si, bucket) in buckets.iter().enumerate() {
                if bucket.is_empty() {
                    continue;
                }
                let mut map = self.shards[si].0.write().unwrap_or_else(|e| e.into_inner());
                map.reserve(bucket.len());
                for &(e, mask) in bucket {
                    map.insert(
                        e.dedup_key,
                        HandLocation {
                            hand_uid: e.hand_uid,
                            segment_id: e.segment_id,
                            local_idx: e.local_idx,
                            exposed_mask: mask,
                        },
                    );
                }
            }
            self.entry_count.fetch_add(entries.len() as u64, Ordering::Release);
        }
    }

    /// Append newly committed hands to `dedup.idx` and update in-memory indices.
    pub fn append_dedup_entries(&mut self, entries: &[DedupEntry]) -> Result<()> {
        self.append_dedup_entries_with_masks(entries, &[])
    }

    /// Append newly revealed shared-table hole cards to `card_overlay.log` non-destructively.
    pub fn append_overlays(&mut self, recs: &[CardOverlayRec]) -> Result<()> {
        self.commit_chunk_logs(&[], &[], recs, &[], |_| Ok(()))
    }

    fn index_overlays(&mut self, recs: &[CardOverlayRec]) {
        if recs.is_empty() {
            return;
        }
        for &rec in recs {
            let h = overlay_record_hash(&rec);
            let entry = self.by_upload_stats.entry(rec.upload_id).or_insert((0, 0));
            entry.0 += 1;
            entry.1 = entry.1.wrapping_add(h);
            self.total_overlay_count += 1;
            self.total_overlay_hash_sum = self.total_overlay_hash_sum.wrapping_add(h);
            self.overlays_tail.push(rec);
        }
        if self.overlays_tail.len() >= 8192 {
            self.overlays_base.append(&mut self.overlays_tail);
            self.overlays_base
                .sort_unstable_by_key(|r| (r.hand_uid, r.seat_no, r.upload_id));
        } else {
            self.overlays_tail
                .sort_unstable_by_key(|r| (r.hand_uid, r.seat_no, r.upload_id));
        }
        if self.overlay_bloom.is_empty()
            || (self.total_overlay_count as usize) > self.overlay_bloom.max_entries
        {
            self.rebuild_overlay_bloom();
        } else {
            for rec in recs {
                self.overlay_bloom.insert(rec.hand_uid);
            }
        }
    }

    fn rebuild_overlay_bloom(&mut self) {
        let mut bloom = OverlayBloom::new_for_count(self.total_overlay_count as usize);
        if !bloom.is_empty() {
            for rec in self.overlays_base.iter().chain(self.overlays_tail.iter()) {
                bloom.insert(rec.hand_uid);
            }
        }
        self.overlay_bloom = bloom;
    }

    /// Find the best non-tombstoned overlay for `(hand_uid, seat_no)` strictly improving upon `base_hole_len`.
    #[inline]
    pub fn best_overlay(
        &self,
        hand_uid: u64,
        seat_no: u8,
        base_hole_len: u8,
        tombstoned: &HashSet<u32>,
    ) -> Option<&CardOverlayRec> {
        if self.total_overlay_count == 0 || !self.overlay_bloom.might_contain(hand_uid) {
            return None;
        }
        let mut best: Option<&CardOverlayRec> = None;
        let mut best_len = base_hole_len;

        #[inline]
        fn scan_sorted<'a>(
            slice: &'a [CardOverlayRec],
            hand_uid: u64,
            seat_no: u8,
            tombstoned: &HashSet<u32>,
            best_len: &mut u8,
            best: &mut Option<&'a CardOverlayRec>,
        ) {
            if slice.is_empty() {
                return;
            }
            let start = slice.partition_point(|r| (r.hand_uid, r.seat_no) < (hand_uid, seat_no));
            for rec in &slice[start..] {
                if rec.hand_uid != hand_uid || rec.seat_no != seat_no {
                    break;
                }
                if rec.hole_len > *best_len && !tombstoned.contains(&rec.upload_id) {
                    *best_len = rec.hole_len;
                    *best = Some(rec);
                }
            }
        }

        scan_sorted(
            &self.overlays_base,
            hand_uid,
            seat_no,
            tombstoned,
            &mut best_len,
            &mut best,
        );
        if !self.overlays_tail.is_empty() {
            scan_sorted(
                &self.overlays_tail,
                hand_uid,
                seat_no,
                tombstoned,
                &mut best_len,
                &mut best,
            );
        }
        best
    }

    fn index_ev_overlays(&mut self, recs: &[EvOverlayRec]) {
        if recs.is_empty() {
            return;
        }
        for &rec in recs {
            let h = ev_overlay_record_hash(&rec);
            let entry = self.by_upload_ev_stats.entry(rec.upload_id).or_insert((0, 0));
            entry.0 += 1;
            entry.1 = entry.1.wrapping_add(h);
            self.total_ev_overlay_count += 1;
            self.total_ev_overlay_hash_sum = self.total_ev_overlay_hash_sum.wrapping_add(h);
            self.ev_overlays_tail.push(rec);
        }
        if self.ev_overlays_tail.len() >= 8192 {
            self.ev_overlays_base.append(&mut self.ev_overlays_tail);
            self.ev_overlays_base
                .sort_by_key(|r| (r.hand_uid, r.seat_no, r.ev_seq, r.upload_id));
        } else {
            self.ev_overlays_tail
                .sort_by_key(|r| (r.hand_uid, r.seat_no, r.ev_seq, r.upload_id));
        }
        if self.ev_overlay_bloom.is_empty()
            || (self.total_ev_overlay_count as usize) > self.ev_overlay_bloom.max_entries
        {
            self.rebuild_ev_overlay_bloom();
        } else {
            for rec in recs {
                self.ev_overlay_bloom.insert(rec.hand_uid);
            }
        }
    }

    fn rebuild_ev_overlay_bloom(&mut self) {
        let mut bloom = OverlayBloom::new_for_count(self.total_ev_overlay_count as usize);
        if !bloom.is_empty() {
            for rec in self.ev_overlays_base.iter().chain(self.ev_overlays_tail.iter()) {
                bloom.insert(rec.hand_uid);
            }
        }
        self.ev_overlay_bloom = bloom;
    }

    /// Find the latest non-tombstoned [`EvOverlayRec`] for `(hand_uid, seat_no)`.
    #[inline]
    pub fn best_ev_overlay_excluding(
        &self,
        hand_uid: u64,
        seat_no: u8,
        tombstoned: &HashSet<u32>,
        exclude_upload: Option<u32>,
    ) -> Option<&EvOverlayRec> {
        if self.total_ev_overlay_count == 0 || !self.ev_overlay_bloom.might_contain(hand_uid) {
            return None;
        }
        let mut best: Option<&EvOverlayRec> = None;

        #[inline]
        fn scan_sorted<'a>(
            slice: &'a [EvOverlayRec],
            hand_uid: u64,
            seat_no: u8,
            tombstoned: &HashSet<u32>,
            exclude_upload: Option<u32>,
            best: &mut Option<&'a EvOverlayRec>,
        ) {
            if slice.is_empty() {
                return;
            }
            let start = slice.partition_point(|r| (r.hand_uid, r.seat_no) < (hand_uid, seat_no));
            for rec in &slice[start..] {
                if rec.hand_uid != hand_uid || rec.seat_no != seat_no {
                    break;
                }
                if Some(rec.upload_id) == exclude_upload || tombstoned.contains(&rec.upload_id) {
                    continue;
                }
                if best.is_none_or(|b| ev_rec_order_key(rec) >= ev_rec_order_key(b)) {
                    *best = Some(rec);
                }
            }
        }

        scan_sorted(
            &self.ev_overlays_base,
            hand_uid,
            seat_no,
            tombstoned,
            exclude_upload,
            &mut best,
        );
        if !self.ev_overlays_tail.is_empty() {
            scan_sorted(
                &self.ev_overlays_tail,
                hand_uid,
                seat_no,
                tombstoned,
                exclude_upload,
                &mut best,
            );
        }
        best
    }

    #[inline]
    pub fn best_ev_overlay(
        &self,
        hand_uid: u64,
        seat_no: u8,
        tombstoned: &HashSet<u32>,
    ) -> Option<&EvOverlayRec> {
        self.best_ev_overlay_excluding(hand_uid, seat_no, tombstoned, None)
    }

    /// Merge any non-tombstoned EV & hand-class overlay into `rec` (and update `hand_flags_out` if provided).
    #[inline]
    pub fn apply_ev_overlay(
        &self,
        rec: &mut PlayerHandRec,
        hand_flags_out: Option<&mut u32>,
        tombstoned: &HashSet<u32>,
    ) -> bool {
        if self.total_ev_overlay_count == 0 {
            return false;
        }
        if let Some(ev) = self.best_ev_overlay(rec.hand_uid, rec.seat_no, tombstoned) {
            rec.ev_net_units = ev.ev_net_units;
            rec.flop_hand_class = ev.flop_hand_class;
            rec.turn_hand_class = ev.turn_hand_class;
            rec.river_hand_class = ev.river_hand_class;
            if let Some(hf) = hand_flags_out {
                apply_ev_rec_flags_to_u32(ev, hf);
            }
            true
        } else {
            false
        }
    }

    #[inline]
    pub fn apply_hand_and_player_overlays(
        &self,
        hand: &mut HandRec,
        rec: &mut PlayerHandRec,
        tombstoned: &HashSet<u32>,
    ) -> bool {
        let a = self.apply_overlay(rec, tombstoned);
        let b = self.apply_ev_overlay(rec, Some(&mut hand.flags), tombstoned);
        a || b
    }

    #[inline]
    pub fn apply_ev_to_hand_flags(&self, hand: &mut HandRec, tombstoned: &HashSet<u32>) -> bool {
        if self.total_ev_overlay_count == 0 || !self.ev_overlay_bloom.might_contain(hand.hand_uid) {
            return false;
        }
        let mut best: Option<&EvOverlayRec> = None;
        for slice in [&self.ev_overlays_base, &self.ev_overlays_tail] {
            if slice.is_empty() {
                continue;
            }
            let start = slice.partition_point(|r| r.hand_uid < hand.hand_uid);
            for rec in &slice[start..] {
                if rec.hand_uid != hand.hand_uid {
                    break;
                }
                if !tombstoned.contains(&rec.upload_id)
                    && best.is_none_or(|b| ev_rec_order_key(rec) >= ev_rec_order_key(b))
                {
                    best = Some(rec);
                }
            }
        }
        if let Some(ev) = best {
            apply_ev_rec_flags_to_u32(ev, &mut hand.flags);
            true
        } else {
            false
        }
    }

    #[inline]
    pub fn live_ev_overlay_count(&self, tombstoned: &HashSet<u32>) -> u64 {
        if self.total_ev_overlay_count == 0 || tombstoned.is_empty() {
            return self.total_ev_overlay_count;
        }
        let mut sub = 0u64;
        for uid in tombstoned {
            if let Some(&(cnt, _)) = self.by_upload_ev_stats.get(uid) {
                sub += cnt;
            }
        }
        self.total_ev_overlay_count.saturating_sub(sub)
    }

    /// Merge any non-tombstoned overlay cards into `rec` in place. Returns `true` if updated.
    #[inline]
    pub fn apply_overlay(&self, rec: &mut PlayerHandRec, tombstoned: &HashSet<u32>) -> bool {
        if self.total_overlay_count == 0 {
            return false;
        }
        if let Some(ov) = self.best_overlay(rec.hand_uid, rec.seat_no, rec.hole_len, tombstoned) {
            rec.hole_len = ov.hole_len;
            rec.hole_cards = ov.hole_cards;
            rec.preflop_flags |= pf_flags::HAS_HOLE_CARDS;
            true
        } else {
            false
        }
    }

    /// Count currently live (non-tombstoned) overlay records in O(|tombstoned|).
    #[inline]
    pub fn live_overlay_count(&self, tombstoned: &HashSet<u32>) -> u64 {
        if self.total_overlay_count == 0 || tombstoned.is_empty() {
            return self.total_overlay_count;
        }
        let mut sub = 0u64;
        for uid in tombstoned {
            if let Some(&(cnt, _)) = self.by_upload_stats.get(uid) {
                sub += cnt;
            }
        }
        self.total_overlay_count.saturating_sub(sub)
    }

    /// Order-independent 64-bit checksum over all live (non-tombstoned) `card_overlay.log` contents.
    #[inline]
    pub fn live_overlay_checksum(&self, tombstoned: &HashSet<u32>) -> u64 {
        accumulate_overlay_checksum(
            self.total_overlay_count,
            self.total_overlay_hash_sum,
            &self.by_upload_stats,
            tombstoned,
            0x94D0_49BB_1331_11EB,
        )
    }

    /// Order-independent 64-bit checksum over all live (non-tombstoned) `ev_overlay.log` contents.
    #[inline]
    pub fn live_ev_overlay_checksum(&self, tombstoned: &HashSet<u32>) -> u64 {
        accumulate_overlay_checksum(
            self.total_ev_overlay_count,
            self.total_ev_overlay_hash_sum,
            &self.by_upload_ev_stats,
            tombstoned,
            0xBF58_476D_1CE4_E5B9,
        )
    }

    /// Streams `card_overlay.log` sequentially from disk and computes the exact same
    /// order-independent checksum as [`DedupStore::live_overlay_checksum`] without loading
    /// all records into RAM (returns `Ok(0)` when missing, empty, or all entries tombstoned).
    pub fn live_overlay_checksum_from_path(path: &Path, tombstoned: &HashSet<u32>) -> Result<u64> {
        Ok(Self::live_overlay_checksum_and_count_from_path(path, tombstoned)?.0)
    }

    /// Streams `card_overlay.log` once and returns `(checksum, live_record_count)` excluding
    /// records belonging to tombstoned uploads.
    pub fn live_overlay_checksum_and_count_from_path(
        path: &Path,
        tombstoned: &HashSet<u32>,
    ) -> Result<(u64, u64)> {
        Self::live_overlay_checksum_and_count_from_path_bounded(path, tombstoned, None)
    }

    /// Streams `card_overlay.log` bounded to `max_records` (manifest committed count) and
    /// returns `(checksum, live_record_count)` excluding tombstoned uploads.
    pub fn live_overlay_checksum_and_count_from_path_bounded(
        path: &Path,
        tombstoned: &HashSet<u32>,
        max_records: Option<u64>,
    ) -> Result<(u64, u64)> {
        stream_overlay_log_checksum::<CardOverlayRec, _, _>(
            path,
            OVERLAY_MAGIC,
            tombstoned,
            max_records,
            |rec| rec.upload_id,
            overlay_record_hash,
            0x94D0_49BB_1331_11EB,
        )
    }

    /// Streams `ev_overlay.log` sequentially from disk and computes the exact same
    /// order-independent checksum as [`DedupStore::live_ev_overlay_checksum`].
    pub fn live_ev_overlay_checksum_from_path(
        path: &Path,
        tombstoned: &HashSet<u32>,
    ) -> Result<u64> {
        Self::live_ev_overlay_checksum_from_path_bounded(path, tombstoned, None)
    }

    /// Streams `ev_overlay.log` bounded to `max_records` (manifest/SQLite committed count)
    /// and returns its order-independent checksum.
    pub fn live_ev_overlay_checksum_from_path_bounded(
        path: &Path,
        tombstoned: &HashSet<u32>,
        max_records: Option<u64>,
    ) -> Result<u64> {
        Ok(stream_overlay_log_checksum::<EvOverlayRec, _, _>(
            path,
            EV_OVERLAY_MAGIC,
            tombstoned,
            max_records,
            |rec| rec.upload_id,
            ev_overlay_record_hash,
            0xBF58_476D_1CE4_E5B9,
        )?
        .0)
    }

    /// Return unique `hand_uid` values currently referenced by any card or EV overlay record.
    pub fn overlay_hand_uids_set(&self) -> HashSet<u64> {
        let mut set = HashSet::with_capacity(
            self.overlays_base.len()
                + self.overlays_tail.len()
                + self.ev_overlays_base.len()
                + self.ev_overlays_tail.len(),
        );
        for ov in self.overlays_base.iter().chain(self.overlays_tail.iter()) {
            set.insert(ov.hand_uid);
        }
        for ov in self.ev_overlays_base.iter().chain(self.ev_overlays_tail.iter()) {
            set.insert(ov.hand_uid);
        }
        set
    }

    fn build_compacted_stage(
        &self,
        dedup_tmp: PathBuf,
        dedup_hash: u64,
        masks_tmp: Option<PathBuf>,
        masks_hash: Option<u64>,
        remove_masks: bool,
        new_entries_empty: bool,
        live_hand_uids: Option<&HashSet<u64>>,
        tombstoned: &HashSet<u32>,
    ) -> Result<StagedCompactedDedup> {
        let mut kept_overlays: Vec<CardOverlayRec> = Vec::new();
        let mut purged_overlays = 0u64;
        for &ov in self.overlays_base.iter().chain(self.overlays_tail.iter()) {
            let hand_live = live_hand_uids.is_none_or(|live| live.contains(&ov.hand_uid));
            if !hand_live || tombstoned.contains(&ov.upload_id) {
                purged_overlays += 1;
            } else {
                kept_overlays.push(ov);
            }
        }
        kept_overlays.sort_unstable_by_key(|r| (r.hand_uid, r.seat_no, r.upload_id));
        let (overlay_tmp, overlay_hash) =
            write_pod_log_tmp(&self.overlay_path, &OVERLAY_MAGIC, &kept_overlays)?;

        let mut kept_ev_overlays: Vec<EvOverlayRec> = Vec::new();
        for &ov in self.ev_overlays_base.iter().chain(self.ev_overlays_tail.iter()) {
            let hand_live = live_hand_uids.is_none_or(|live| live.contains(&ov.hand_uid));
            if hand_live && !tombstoned.contains(&ov.upload_id) {
                kept_ev_overlays.push(ov);
            }
        }
        kept_ev_overlays.sort_by_key(|r| (r.hand_uid, r.seat_no, r.ev_seq, r.upload_id));
        let (ev_overlay_tmp, ev_overlay_hash) =
            if !kept_ev_overlays.is_empty() || self.ev_overlay_path.exists() {
                let (p, h) = write_pod_log_tmp(
                    &self.ev_overlay_path,
                    &EV_OVERLAY_MAGIC,
                    &kept_ev_overlays,
                )?;
                (Some(p), Some(h))
            } else {
                (None, None)
            };

        let (by_upload_stats, total_overlay_count, total_overlay_hash_sum, overlay_bloom) =
            build_overlay_indices(&kept_overlays);
        let (by_upload_ev_stats, total_ev_overlay_count, total_ev_overlay_hash_sum, ev_overlay_bloom) =
            build_ev_overlay_indices(&kept_ev_overlays);

        Ok(StagedCompactedDedup {
            dedup_tmp,
            dedup_hash,
            masks_tmp,
            masks_hash,
            remove_masks,
            overlay_tmp,
            overlay_hash,
            ev_overlay_tmp,
            ev_overlay_hash,
            overlays_base: kept_overlays,
            by_upload_stats,
            total_overlay_count,
            total_overlay_hash_sum,
            overlay_bloom,
            ev_overlays_base: kept_ev_overlays,
            by_upload_ev_stats,
            total_ev_overlay_count,
            total_ev_overlay_hash_sum,
            ev_overlay_bloom,
            purged_overlays,
            new_entries_empty,
        })
    }

    /// Stage compacted `dedup.idx`, `dedup_masks.bin`, and `card_overlay.log` to `.tmp` files
    /// WITHOUT modifying any live file yet so compaction can write `manifest.json.tmp` before commit.
    pub fn prepare_compacted_stage(
        &self,
        new_entries: &[DedupEntry],
        new_masks: &[u64],
        live_hand_uids: Option<&HashSet<u64>>,
        tombstoned: &HashSet<u32>,
    ) -> Result<StagedCompactedDedup> {
        let (dedup_tmp, dedup_hash) =
            write_pod_log_tmp(&self.dedup_path, &DEDUP_MAGIC, new_entries)?;
        let (masks_tmp, masks_hash, remove_masks) = if new_masks.len() == new_entries.len() {
            let disk_masks: Vec<u16> = new_masks.iter().copied().map(mask_to_disk_u16).collect();
            let (p, h) = write_pod_log_tmp(&self.masks_path, &DEDUP_MASK_MAGIC, &disk_masks)?;
            (Some(p), Some(h), false)
        } else {
            (None, None, true)
        };
        self.build_compacted_stage(
            dedup_tmp,
            dedup_hash,
            masks_tmp,
            masks_hash,
            remove_masks,
            new_entries.is_empty(),
            live_hand_uids,
            tombstoned,
        )
    }

    /// Build staged compaction state using already-streamed & fsynced `dedup.idx.tmp` and
    /// `dedup_masks.bin.tmp` files (zero multi-GB dedup Vec allocation in RAM).
    #[allow(clippy::too_many_arguments)]
    pub fn prepare_compacted_stage_from_streamed(
        &self,
        dedup_tmp: PathBuf,
        masks_tmp: PathBuf,
        entries_count: u64,
        dedup_hash: u64,
        masks_hash: u64,
        live_overlay_hand_uids: Option<&HashSet<u64>>,
        tombstoned: &HashSet<u32>,
    ) -> Result<StagedCompactedDedup> {
        self.build_compacted_stage(
            dedup_tmp,
            dedup_hash,
            Some(masks_tmp),
            Some(masks_hash),
            false,
            entries_count == 0,
            live_overlay_hand_uids,
            tombstoned,
        )
    }

    /// Rename previously staged `.tmp` dedup/overlay files into place and swap in-memory state.
    pub fn commit_compacted_stage(
        &mut self,
        stage: StagedCompactedDedup,
        manifest_generation: u64,
    ) -> Result<(u64, u64)> {
        let expected_hashes = stage.pending_hashes(manifest_generation);
        promote_compacted_tmp_files(
            &self.dedup_path,
            &self.overlay_path,
            stage.remove_masks,
            Some(&expected_hashes),
            manifest_generation,
        )?;

        for shard in self.shards.iter() {
            if let Ok(mut map) = shard.0.write() {
                *map = DedupHashMap::default();
            }
        }
        self.entry_count.store(0, Ordering::Release);
        self.dedup_loaded = stage.new_entries_empty;
        self.overlays_base = stage.overlays_base;
        self.overlays_tail.clear();
        self.by_upload_stats = stage.by_upload_stats;
        self.total_overlay_count = stage.total_overlay_count;
        self.total_overlay_hash_sum = stage.total_overlay_hash_sum;
        self.overlay_bloom = stage.overlay_bloom;
        self.ev_overlays_base = stage.ev_overlays_base;
        self.ev_overlays_tail.clear();
        self.by_upload_ev_stats = stage.by_upload_ev_stats;
        self.total_ev_overlay_count = stage.total_ev_overlay_count;
        self.total_ev_overlay_hash_sum = stage.total_ev_overlay_hash_sum;
        self.ev_overlay_bloom = stage.ev_overlay_bloom;

        Ok((self.total_overlay_count, stage.purged_overlays))
    }

    /// Atomically stream-rewrite `dedup.idx`, aligned `dedup_masks.bin`, and `card_overlay.log`
    /// during compaction, stripping tombstoned overlays and overlays belonging to purged hands.
    /// Returns `(overlays_kept, overlays_purged)`.
    pub fn rewrite_compacted(
        &mut self,
        new_entries: &[DedupEntry],
        new_masks: &[u64],
        live_hand_uids: Option<&HashSet<u64>>,
        tombstoned: &HashSet<u32>,
        manifest_generation: u64,
    ) -> Result<(u64, u64)> {
        let stage =
            self.prepare_compacted_stage(new_entries, new_masks, live_hand_uids, tombstoned)?;
        self.commit_compacted_stage(stage, manifest_generation)
    }
}

/// Staged temp files and prebuilt overlay indices produced by [`DedupStore::prepare_compacted_stage`].
pub struct StagedCompactedDedup {
    dedup_tmp: PathBuf,
    dedup_hash: u64,
    masks_tmp: Option<PathBuf>,
    masks_hash: Option<u64>,
    remove_masks: bool,
    overlay_tmp: PathBuf,
    overlay_hash: u64,
    ev_overlay_tmp: Option<PathBuf>,
    ev_overlay_hash: Option<u64>,
    overlays_base: Vec<CardOverlayRec>,
    by_upload_stats: HashMap<u32, (u64, u64)>,
    total_overlay_count: u64,
    total_overlay_hash_sum: u64,
    overlay_bloom: OverlayBloom,
    ev_overlays_base: Vec<EvOverlayRec>,
    by_upload_ev_stats: HashMap<u32, (u64, u64)>,
    total_ev_overlay_count: u64,
    total_ev_overlay_hash_sum: u64,
    ev_overlay_bloom: OverlayBloom,
    purged_overlays: u64,
    new_entries_empty: bool,
}

/// Incremental streaming writer for `dedup.idx.tmp` and aligned `dedup_masks.bin.tmp` during compaction.
/// Avoids holding multi-GB `Vec<DedupEntry>` / `Vec<u16>` allocations in RAM on 500M–800M+ hand DBs.
pub struct StreamingDedupTmpWriter {
    dedup_tmp: PathBuf,
    masks_tmp: PathBuf,
    dedup_w: BufWriter<File>,
    masks_w: BufWriter<File>,
    dedup_hasher: Xxh3,
    masks_hasher: Xxh3,
    entries_written: u64,
}

impl StreamingDedupTmpWriter {
    pub fn create(db_root: &Path) -> Result<Self> {
        let dedup_tmp = db_root.join("dedup.idx.tmp");
        let masks_tmp = db_root.join("dedup_masks.bin.tmp");

        let mut dedup_hdr = [0u8; HEADER_LEN];
        dedup_hdr[0..8].copy_from_slice(&DEDUP_MAGIC);
        dedup_hdr[8..12].copy_from_slice(&FILE_VERSION.to_le_bytes());
        let mut dedup_w = BufWriter::with_capacity(512 * 1024, File::create(&dedup_tmp)?);
        dedup_w.write_all(&dedup_hdr)?;
        let mut dedup_hasher = Xxh3::new();
        dedup_hasher.update(&dedup_hdr);

        let mut masks_hdr = [0u8; HEADER_LEN];
        masks_hdr[0..8].copy_from_slice(&DEDUP_MASK_MAGIC);
        masks_hdr[8..12].copy_from_slice(&FILE_VERSION.to_le_bytes());
        let mut masks_w = BufWriter::with_capacity(256 * 1024, File::create(&masks_tmp)?);
        if let Err(e) = masks_w.write_all(&masks_hdr) {
            drop(dedup_w);
            let _ = fs::remove_file(&dedup_tmp);
            let _ = fs::remove_file(&masks_tmp);
            return Err(e.into());
        }
        let mut masks_hasher = Xxh3::new();
        masks_hasher.update(&masks_hdr);

        Ok(Self {
            dedup_tmp,
            masks_tmp,
            dedup_w,
            masks_w,
            dedup_hasher,
            masks_hasher,
            entries_written: 0,
        })
    }

    #[inline]
    pub fn push(&mut self, entry: &DedupEntry, mask: u64) -> Result<()> {
        let entry_bytes = bytemuck::bytes_of(entry);
        let disk_mask_bytes = mask_to_disk_u16(mask).to_le_bytes();
        self.dedup_w.write_all(entry_bytes)?;
        self.masks_w.write_all(&disk_mask_bytes)?;
        self.dedup_hasher.update(entry_bytes);
        self.masks_hasher.update(&disk_mask_bytes);
        self.entries_written += 1;
        Ok(())
    }

    pub fn entries_written(&self) -> u64 {
        self.entries_written
    }

    pub fn finish(mut self) -> Result<(PathBuf, PathBuf, u64, u64, u64)> {
        self.dedup_w.flush()?;
        self.dedup_w.get_ref().sync_all()?;
        self.masks_w.flush()?;
        self.masks_w.get_ref().sync_all()?;
        let entries_written = self.entries_written;
        let dedup_tmp = self.dedup_tmp;
        let masks_tmp = self.masks_tmp;
        let dedup_hash = self.dedup_hasher.digest();
        let masks_hash = self.masks_hasher.digest();
        drop(self.dedup_w);
        drop(self.masks_w);
        Ok((dedup_tmp, masks_tmp, entries_written, dedup_hash, masks_hash))
    }

    pub fn abort(self) {
        let StreamingDedupTmpWriter {
            dedup_tmp,
            masks_tmp,
            dedup_w,
            masks_w,
            ..
        } = self;
        drop(dedup_w);
        drop(masks_w);
        let _ = fs::remove_file(dedup_tmp);
        let _ = fs::remove_file(masks_tmp);
    }
}

impl StagedCompactedDedup {
    /// Whether this stage has no masks file and should remove any stale `dedup_masks.bin`.
    pub fn remove_masks(&self) -> bool {
        self.remove_masks
    }

    pub fn kept_overlay_count(&self) -> u64 {
        self.total_overlay_count
    }

    pub fn kept_ev_overlay_count(&self) -> u64 {
        self.total_ev_overlay_count
    }

    pub fn pending_hashes(&self, generation: u64) -> CompactionPendingHashes {
        CompactionPendingHashes {
            generation,
            dedup_idx_hash: format!("{:016x}", self.dedup_hash),
            dedup_masks_hash: self.masks_hash.map(|h| format!("{h:016x}")),
            card_overlay_hash: format!("{:016x}", self.overlay_hash),
            ev_overlay_hash: self.ev_overlay_hash.map(|h| format!("{h:016x}")),
        }
    }

    /// Remove staged temporary files if compaction fails before commit.
    pub fn cleanup_tmp(self) {
        let _ = fs::remove_file(&self.dedup_tmp);
        if let Some(ref mt) = self.masks_tmp {
            let _ = fs::remove_file(mt);
        }
        let _ = fs::remove_file(&self.overlay_tmp);
        if let Some(ref et) = self.ev_overlay_tmp {
            let _ = fs::remove_file(et);
        }
    }
}

fn hash_file_xxh3(path: &Path) -> Result<u64> {
    let mut reader = BufReader::with_capacity(256 * 1024, File::open(path)?);
    let mut hasher = Xxh3::new();
    let mut buf = [0u8; 256 * 1024];
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.digest())
}

fn verify_compacted_file_slot(
    tmp: &Path,
    live: &Path,
    expected_hex: &str,
    label: &str,
) -> Result<bool> {
    if tmp.exists() {
        let actual = format!("{:016x}", hash_file_xxh3(tmp)?);
        if actual != expected_hex {
            return Err(StorageError::Corrupt {
                path: tmp.to_path_buf(),
                detail: format!(
                    "compacted {label}.tmp hash mismatch ({actual} != expected {expected_hex})"
                ),
            });
        }
        return Ok(true);
    }
    if !live.exists() {
        return Err(StorageError::Corrupt {
            path: live.to_path_buf(),
            detail: format!("missing compacted {label} and {label}.tmp"),
        });
    }
    let actual = format!("{:016x}", hash_file_xxh3(live)?);
    if actual != expected_hex {
        return Err(StorageError::Corrupt {
            path: live.to_path_buf(),
            detail: format!(
                "missing {label}.tmp and live {label} hash {actual} != expected compacted {expected_hex}"
            ),
        });
    }
    Ok(false)
}

/// Verify replacement file identity against `compaction_pending_hashes` BEFORE promoting staged `.tmp`
/// dedup/overlay files into place idempotently.
pub fn promote_compacted_tmp_files(
    dedup_path: &Path,
    overlay_path: &Path,
    remove_masks: bool,
    expected_hashes: Option<&CompactionPendingHashes>,
    manifest_generation: u64,
) -> Result<()> {
    let manifest_path = dedup_path.with_file_name("manifest.json");
    let hashes = expected_hashes.ok_or_else(|| StorageError::Corrupt {
        path: manifest_path.clone(),
        detail: "compaction_dedup_pending missing compaction_pending_hashes; cannot verify replacement logs".into(),
    })?;
    if hashes.generation != manifest_generation {
        return Err(StorageError::Corrupt {
            path: manifest_path,
            detail: format!(
                "compaction_pending_hashes generation {} != manifest_generation {manifest_generation}",
                hashes.generation
            ),
        });
    }

    let masks_path = dedup_path.with_file_name("dedup_masks.bin");
    let ev_overlay_path = overlay_path.with_file_name("ev_overlay.log");
    let dedup_tmp = dedup_path.with_file_name("dedup.idx.tmp");
    let masks_tmp = dedup_path.with_file_name("dedup_masks.bin.tmp");
    let overlay_tmp = overlay_path.with_file_name("card_overlay.log.tmp");
    let ev_overlay_tmp = overlay_path.with_file_name("ev_overlay.log.tmp");

    // Phase 1: Verify every replacement file before renaming or deleting any live artifact.
    let promote_dedup =
        verify_compacted_file_slot(&dedup_tmp, dedup_path, &hashes.dedup_idx_hash, "dedup.idx")?;
    let promote_masks = if remove_masks {
        if hashes.dedup_masks_hash.is_some() {
            return Err(StorageError::Corrupt {
                path: masks_path.clone(),
                detail: "compaction_remove_masks set alongside non-empty dedup_masks_hash".into(),
            });
        }
        false
    } else {
        let mh = hashes.dedup_masks_hash.as_deref().ok_or_else(|| StorageError::Corrupt {
            path: masks_path.clone(),
            detail: "compaction_pending_hashes missing dedup_masks_hash".into(),
        })?;
        verify_compacted_file_slot(&masks_tmp, &masks_path, mh, "dedup_masks.bin")?
    };
    let promote_overlay = verify_compacted_file_slot(
        &overlay_tmp,
        overlay_path,
        &hashes.card_overlay_hash,
        "card_overlay.log",
    )?;
    let promote_ev_overlay = if let Some(ref eh) = hashes.ev_overlay_hash {
        verify_compacted_file_slot(&ev_overlay_tmp, &ev_overlay_path, eh, "ev_overlay.log")?
    } else {
        if ev_overlay_tmp.exists() || ev_overlay_path.exists() {
            return Err(StorageError::Corrupt {
                path: if ev_overlay_tmp.exists() {
                    ev_overlay_tmp
                } else {
                    ev_overlay_path
                },
                detail: "unexpected ev_overlay.log present when compaction recorded none".into(),
            });
        }
        false
    };

    // Phase 2: All identities verified — promote staged replacements atomically.
    if promote_dedup {
        fs::rename(&dedup_tmp, dedup_path)?;
    }
    if promote_masks {
        fs::rename(&masks_tmp, &masks_path)?;
    } else if remove_masks {
        if masks_tmp.exists() {
            let _ = fs::remove_file(&masks_tmp);
        }
        if masks_path.exists() {
            let _ = fs::remove_file(&masks_path);
        }
    }
    if promote_overlay {
        fs::rename(&overlay_tmp, overlay_path)?;
    }
    if promote_ev_overlay {
        fs::rename(&ev_overlay_tmp, &ev_overlay_path)?;
    }
    Ok(())
}

/// Remove orphaned uncommitted compaction `.tmp` files when `manifest.json` never committed them.
pub fn cleanup_orphan_compacted_tmp_files(dedup_path: &Path, overlay_path: &Path) {
    let _ = fs::remove_file(dedup_path.with_file_name("dedup.idx.tmp"));
    let _ = fs::remove_file(dedup_path.with_file_name("dedup_masks.bin.tmp"));
    let _ = fs::remove_file(overlay_path.with_file_name("card_overlay.log.tmp"));
    let _ = fs::remove_file(overlay_path.with_file_name("ev_overlay.log.tmp"));
}

#[inline]
fn overlay_record_hash(r: &CardOverlayRec) -> u64 {
    let mut h = r.hand_uid.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    h ^= (r.upload_id as u64).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    h ^= ((r.seat_no as u64) << 8) | (r.hole_len as u64);
    h
}

#[inline]
pub(crate) fn ev_rec_order_key(r: &EvOverlayRec) -> (u32, u32) {
    (r.ev_seq, r.upload_id)
}

#[inline]
pub(crate) fn apply_ev_rec_flags_to_u32(ev: &EvOverlayRec, hf: &mut u32) {
    if (ev.flags & EV_OVERLAY_FLAG_HAS_ALLIN_EQUITY) != 0 {
        *hf |= hand_flags::HAS_ALLIN_EQUITY;
    } else {
        *hf &= !hand_flags::HAS_ALLIN_EQUITY;
    }
    if (ev.flags & EV_OVERLAY_FLAG_CONFLICTING_POT) != 0 {
        *hf |= hand_flags::ALLIN_EV_CONFLICTING_POT;
    } else {
        *hf &= !hand_flags::ALLIN_EV_CONFLICTING_POT;
    }
    if (ev.flags & EV_OVERLAY_FLAG_HAS_EXPOSED_CARDS) != 0 {
        *hf |= hand_flags::HAS_EXPOSED_CARDS;
    } else if ev.ev_seq > 0 {
        *hf &= !hand_flags::HAS_EXPOSED_CARDS;
    }
    if (ev.flags & EV_OVERLAY_FLAG_TOO_MANY_PLAYERS) != 0 {
        *hf |= hand_flags::ALLIN_EV_TOO_MANY_PLAYERS;
    } else if ev.ev_seq > 0 {
        *hf &= !hand_flags::ALLIN_EV_TOO_MANY_PLAYERS;
    }
}

#[inline]
fn ev_overlay_record_hash(r: &EvOverlayRec) -> u64 {
    let mut h = r.hand_uid.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    h ^= (r.upload_id as u64).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    h ^= (r.ev_seq as u64).wrapping_mul(0xD6E8_FEB8_6659_FD93);
    h ^= (r.ev_net_units as u64).wrapping_mul(0x94D0_49BB_1331_11EB);
    h ^= ((r.seat_no as u64) << 32)
        | ((r.flags as u64) << 24)
        | ((r.flop_hand_class as u64) << 16)
        | ((r.turn_hand_class as u64) << 8)
        | (r.river_hand_class as u64);
    h
}

#[inline]
fn accumulate_overlay_checksum(
    total_count: u64,
    total_hash_sum: u64,
    by_upload: &HashMap<u32, (u64, u64)>,
    tombstoned: &HashSet<u32>,
    count_mul: u64,
) -> u64 {
    if total_count == 0 {
        return 0;
    }
    let mut acc = total_hash_sum;
    let mut cnt = total_count;
    for uid in tombstoned {
        if let Some(&(u_cnt, u_acc)) = by_upload.get(uid) {
            acc = acc.wrapping_sub(u_acc);
            cnt = cnt.saturating_sub(u_cnt);
        }
    }
    if cnt == 0 {
        0
    } else {
        acc ^ cnt.wrapping_mul(count_mul)
    }
}

fn stream_overlay_log_checksum<T: bytemuck::Pod, FUpload, FHash>(
    path: &Path,
    magic: [u8; 8],
    tombstoned: &HashSet<u32>,
    max_records: Option<u64>,
    upload_id_fn: FUpload,
    hash_fn: FHash,
    count_mul: u64,
) -> Result<(u64, u64)>
where
    FUpload: Fn(&T) -> u32,
    FHash: Fn(&T) -> u64,
{
    if max_records == Some(0) {
        return Ok((0, 0));
    }
    let file = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if let Some(exp) = max_records {
                if exp > 0 {
                    return Err(StorageError::Corrupt {
                        path: path.to_path_buf(),
                        detail: format!(
                            "overlay log missing (0 < expected committed count {exp})"
                        ),
                    });
                }
            }
            return Ok((0, 0));
        }
        Err(e) => return Err(StorageError::Io(e)),
    };
    let file_len = file.metadata()?.len() as usize;
    if file_len < HEADER_LEN {
        if max_records.is_some_and(|exp| exp > 0) || file_len > 0 {
            return Err(StorageError::Corrupt {
                path: path.to_path_buf(),
                detail: format!("truncated overlay log header ({file_len} < {HEADER_LEN})"),
            });
        }
        return Ok((0, 0));
    }
    let mut reader = BufReader::with_capacity(256 * 1024, file);
    let mut hdr = [0u8; HEADER_LEN];
    reader.read_exact(&mut hdr)?;
    if hdr[0..8] != magic {
        return Err(StorageError::Corrupt {
            path: path.to_path_buf(),
            detail: "invalid overlay log magic".into(),
        });
    }
    let version = u32::from_le_bytes(hdr[8..12].try_into().unwrap());
    if version != FILE_VERSION {
        return Err(StorageError::UnsupportedVersion {
            path: path.to_path_buf(),
            found: version,
            expected: FILE_VERSION,
        });
    }
    let rec_size = std::mem::size_of::<T>();
    let avail_on_disk = (file_len - HEADER_LEN) / rec_size;
    if let Some(exp) = max_records {
        if (avail_on_disk as u64) < exp {
            return Err(StorageError::Corrupt {
                path: path.to_path_buf(),
                detail: format!(
                    "overlay log truncated ({avail_on_disk} < expected committed count {exp})"
                ),
            });
        }
    }
    let complete_count = max_records
        .map(|m| m as usize)
        .unwrap_or(avail_on_disk);
    if complete_count == 0 {
        return Ok((0, 0));
    }
    const BATCH_RECS: usize = 8192;
    let mut buf = vec![0u8; BATCH_RECS * rec_size];
    let mut remaining = complete_count * rec_size;
    let mut acc = 0u64;
    let mut cnt = 0u64;
    while remaining > 0 {
        let to_read = remaining.min(buf.len());
        reader.read_exact(&mut buf[..to_read])?;
        for chunk in buf[..to_read].chunks_exact(rec_size) {
            let rec: T = bytemuck::pod_read_unaligned(chunk);
            if tombstoned.contains(&upload_id_fn(&rec)) {
                continue;
            }
            acc = acc.wrapping_add(hash_fn(&rec));
            cnt += 1;
        }
        remaining -= to_read;
    }
    if cnt == 0 {
        Ok((0, 0))
    } else {
        Ok((acc ^ cnt.wrapping_mul(count_mul), cnt))
    }
}

#[derive(Clone, Default)]
struct OverlayBloom {
    bits: Vec<u64>,
    mask: usize,
    max_entries: usize,
}

impl OverlayBloom {
    fn new_for_count(count: usize) -> Self {
        if count == 0 {
            return Self::default();
        }
        let target_bits = count
            .saturating_mul(10)
            .max(4096)
            .next_power_of_two()
            .min(1usize << 29);
        let words = target_bits / 64;
        Self {
            bits: vec![0u64; words],
            mask: target_bits - 1,
            max_entries: count.max(512).saturating_mul(2),
        }
    }

    #[inline]
    fn is_empty(&self) -> bool {
        self.bits.is_empty()
    }

    #[inline]
    fn mix64(mut x: u64) -> u64 {
        x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        x ^ (x >> 31)
    }

    #[inline]
    fn hashes(hand_uid: u64) -> (usize, usize, usize) {
        let h1 = Self::mix64(hand_uid);
        let h2 = h1.rotate_left(29).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        (h1 as usize, h2 as usize, (h1 ^ h2) as usize)
    }

    #[inline]
    fn insert(&mut self, hand_uid: u64) {
        if self.bits.is_empty() {
            return;
        }
        let (a, b, c) = Self::hashes(hand_uid);
        for h in [a, b, c] {
            let bit = h & self.mask;
            self.bits[bit >> 6] |= 1u64 << (bit & 63);
        }
    }

    #[inline]
    fn might_contain(&self, hand_uid: u64) -> bool {
        if self.bits.is_empty() {
            return false;
        }
        let (a, b, c) = Self::hashes(hand_uid);
        for h in [a, b, c] {
            let bit = h & self.mask;
            if (self.bits[bit >> 6] & (1u64 << (bit & 63))) == 0 {
                return false;
            }
        }
        true
    }
}

fn build_ev_overlay_indices(
    overlays: &[EvOverlayRec],
) -> (HashMap<u32, (u64, u64)>, u64, u64, OverlayBloom) {
    let mut by_upload_stats: HashMap<u32, (u64, u64)> = HashMap::new();
    let mut total_count = 0u64;
    let mut total_hash_sum = 0u64;
    let mut bloom = OverlayBloom::new_for_count(overlays.len());
    for rec in overlays {
        let h = ev_overlay_record_hash(rec);
        let e = by_upload_stats.entry(rec.upload_id).or_insert((0, 0));
        e.0 += 1;
        e.1 = e.1.wrapping_add(h);
        total_count += 1;
        total_hash_sum = total_hash_sum.wrapping_add(h);
        bloom.insert(rec.hand_uid);
    }
    (by_upload_stats, total_count, total_hash_sum, bloom)
}

fn on_disk_pod_count(path: &Path, rec_size: usize) -> u64 {
    fs::metadata(path)
        .map(|m| m.len().saturating_sub(HEADER_LEN as u64) / (rec_size as u64))
        .unwrap_or(0)
}

fn truncate_pod_log_to_committed(path: &Path, rec_size: usize, committed_count: u64) -> Result<()> {
    let target_len = (HEADER_LEN as u64).saturating_add(committed_count * (rec_size as u64));
    let cur = fs::metadata(path)?.len();
    if cur > target_len && cur >= HEADER_LEN as u64 {
        let f = OpenOptions::new().write(true).open(path)?;
        f.set_len(target_len)?;
        f.sync_all()?;
    }
    Ok(())
}

fn build_overlay_indices(
    overlays: &[CardOverlayRec],
) -> (HashMap<u32, (u64, u64)>, u64, u64, OverlayBloom) {
    let mut by_upload_stats: HashMap<u32, (u64, u64)> = HashMap::new();
    let mut total_count = 0u64;
    let mut total_hash_sum = 0u64;
    let mut bloom = OverlayBloom::new_for_count(overlays.len());
    for rec in overlays {
        let h = overlay_record_hash(rec);
        let e = by_upload_stats.entry(rec.upload_id).or_insert((0, 0));
        e.0 += 1;
        e.1 = e.1.wrapping_add(h);
        total_count += 1;
        total_hash_sum = total_hash_sum.wrapping_add(h);
        bloom.insert(rec.hand_uid);
    }
    (by_upload_stats, total_count, total_hash_sum, bloom)
}

fn write_pod_log_tmp<T: Pod>(path: &Path, magic: &[u8; 8], records: &[T]) -> Result<(PathBuf, u64)> {
    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("log");
    let tmp_path = path.with_file_name(format!("{file_name}.tmp"));
    let mut hasher = Xxh3::new();
    {
        let f = File::create(&tmp_path)?;
        let mut w = BufWriter::with_capacity(512 * 1024, f);
        let mut hdr = [0u8; HEADER_LEN];
        hdr[0..8].copy_from_slice(magic);
        hdr[8..12].copy_from_slice(&FILE_VERSION.to_le_bytes());
        w.write_all(&hdr)?;
        hasher.update(&hdr);
        if !records.is_empty() {
            let payload = bytemuck::cast_slice(records);
            w.write_all(payload)?;
            hasher.update(payload);
        }
        w.flush()?;
        w.get_ref().sync_all()?;
    }
    Ok((tmp_path, hasher.digest()))
}

fn validate_log_header(path: &Path, expected_magic: &[u8; 8]) -> Result<()> {
    let mut file = File::open(path)?;
    let len = file.metadata()?.len() as usize;
    if len == 0 {
        return Ok(());
    }
    if len < HEADER_LEN {
        return Err(StorageError::Corrupt {
            path: path.to_path_buf(),
            detail: format!("file too small ({len} bytes)"),
        });
    }
    let mut hdr = [0u8; HEADER_LEN];
    file.read_exact(&mut hdr)?;
    if &hdr[0..8] != expected_magic.as_slice() {
        return Err(StorageError::Corrupt {
            path: path.to_path_buf(),
            detail: "invalid log file magic".into(),
        });
    }
    let version = u32::from_le_bytes(hdr[8..12].try_into().unwrap());
    if version != FILE_VERSION {
        return Err(StorageError::UnsupportedVersion {
            path: path.to_path_buf(),
            found: version,
            expected: FILE_VERSION,
        });
    }
    Ok(())
}

fn init_log_file(path: &Path, magic: &[u8; 8]) -> Result<()> {
    let mut header = [0u8; HEADER_LEN];
    header[0..8].copy_from_slice(magic);
    header[8..12].copy_from_slice(&FILE_VERSION.to_le_bytes());
    atomic_write_file(path, &header)
}

/// Only files opened for this chunk are rewound on a failed commit. Keep handles so a
/// later rename or replacement cannot cause a different file to be truncated.
#[derive(Default)]
pub(crate) struct ChunkAppends(Vec<(File, u64)>);

impl ChunkAppends {
    pub(crate) fn track(&mut self, mut file: File) -> Result<&mut File> {
        let len = file.seek(SeekFrom::End(0))?;
        self.0.push((file, len));
        Ok(&mut self.0.last_mut().unwrap().0)
    }

    pub(crate) fn track_with_len(&mut self, mut file: File) -> Result<(&mut File, u64)> {
        let len = file.seek(SeekFrom::End(0))?;
        self.0.push((file, len));
        Ok((&mut self.0.last_mut().unwrap().0, len))
    }

    pub(crate) fn rollback(self) -> Result<()> {
        let mut result = Ok(());
        for (file, len) in self.0.into_iter().rev() {
            if let Err(err) = file.set_len(len).and_then(|_| file.sync_data()) {
                result = Err(StorageError::Io(err));
            }
        }
        result
    }
}

fn append_pod_records<T: Pod>(
    logs: &mut ChunkAppends,
    path: &Path,
    magic: &[u8; 8],
    records: &[T],
) -> Result<()> {
    if !path.exists() {
        init_log_file(path, magic)?;
    }
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .open(path)?;
    let len = file.metadata()?.len();
    let rec_size = std::mem::size_of::<T>() as u64;
    if len == 0 {
        let mut header = [0u8; HEADER_LEN];
        header[0..8].copy_from_slice(magic);
        header[8..12].copy_from_slice(&FILE_VERSION.to_le_bytes());
        file.write_all(&header)?;
    } else if len >= HEADER_LEN as u64 && rec_size > 0 {
        let rem = (len - HEADER_LEN as u64) % rec_size;
        if rem != 0 {
            file.set_len(len - rem)?;
        }
    } else {
        return Err(StorageError::Corrupt {
            path: path.to_path_buf(),
            detail: format!("log file truncated below header ({len} bytes)"),
        });
    }
    let mut w = BufWriter::with_capacity(256 * 1024, logs.track(file)?);
    w.write_all(bytemuck::cast_slice(records))?;
    w.flush()?;
    w.get_ref().sync_all()?;
    Ok(())
}

fn stream_pod_log_cancellable<T: Pod>(
    path: &Path,
    expected_magic: &[u8; 8],
    max_records: Option<u64>,
    cancel: Option<&AtomicBool>,
) -> Result<Vec<T>> {
    let file = File::open(path)?;
    let file_len = file.metadata()?.len() as usize;
    if file_len == 0 {
        return Ok(Vec::new());
    }
    if file_len < HEADER_LEN {
        return Err(StorageError::Corrupt {
            path: path.to_path_buf(),
            detail: format!("file too small ({file_len} bytes)"),
        });
    }
    let mut reader = BufReader::with_capacity(256 * 1024, file);
    let mut hdr = [0u8; HEADER_LEN];
    reader.read_exact(&mut hdr)?;
    if &hdr[0..8] != expected_magic.as_slice() {
        return Err(StorageError::Corrupt {
            path: path.to_path_buf(),
            detail: "invalid log file magic".into(),
        });
    }
    let version = u32::from_le_bytes(hdr[8..12].try_into().unwrap());
    if version != FILE_VERSION {
        return Err(StorageError::UnsupportedVersion {
            path: path.to_path_buf(),
            found: version,
            expected: FILE_VERSION,
        });
    }
    let rec_size = std::mem::size_of::<T>();
    let payload_len = file_len - HEADER_LEN;
    let complete_on_disk = payload_len / rec_size;
    let complete_count = max_records
        .map(|m| complete_on_disk.min(m as usize))
        .unwrap_or(complete_on_disk);
    if complete_count == 0 {
        return Ok(Vec::new());
    }

    let mut out = Vec::with_capacity(complete_count);
    const BATCH_RECS: usize = 8192;
    let mut buf = vec![0u8; BATCH_RECS * rec_size];
    let mut remaining = complete_count * rec_size;
    while remaining > 0 {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err(StorageError::Cancelled);
        }
        let to_read = remaining.min(buf.len());
        reader.read_exact(&mut buf[..to_read])?;
        for chunk in buf[..to_read].chunks_exact(rec_size) {
            let rec: T = bytemuck::pod_read_unaligned(chunk);
            out.push(rec);
        }
        remaining -= to_read;
    }
    Ok(out)
}

fn read_pod_log_for_uids_bounded<T: Pod, F>(
    path: &Path,
    expected_magic: &[u8; 8],
    target_uids: &HashSet<u64>,
    max_records: Option<u64>,
    uid_fn: F,
) -> Result<Vec<T>>
where
    F: Fn(&T) -> u64,
{
    if max_records == Some(0) {
        return Ok(Vec::new());
    }
    if let Some(exp) = max_records {
        if exp > 0 && !path.is_file() {
            return Err(StorageError::Corrupt {
                path: path.to_path_buf(),
                detail: format!("overlay log missing with expected committed count {exp}"),
            });
        }
    }
    if !path.is_file() || target_uids.is_empty() {
        if let Some(exp) = max_records {
            if exp > 0 {
                let on_disk = on_disk_pod_count(path, std::mem::size_of::<T>());
                if on_disk < exp {
                    return Err(StorageError::Corrupt {
                        path: path.to_path_buf(),
                        detail: format!("overlay log truncated ({on_disk} < expected {exp})"),
                    });
                }
            }
        }
        return Ok(Vec::new());
    }
    let file = File::open(path)?;
    let file_len = file.metadata()?.len() as usize;
    if file_len < HEADER_LEN {
        if max_records.is_some_and(|e| e > 0) || file_len > 0 {
            return Err(StorageError::Corrupt {
                path: path.to_path_buf(),
                detail: format!("file too small ({file_len} bytes)"),
            });
        }
        return Ok(Vec::new());
    }
    let mut reader = BufReader::with_capacity(256 * 1024, file);
    let mut hdr = [0u8; HEADER_LEN];
    reader.read_exact(&mut hdr)?;
    if &hdr[0..8] != expected_magic.as_slice() {
        return Err(StorageError::Corrupt {
            path: path.to_path_buf(),
            detail: "invalid log file magic".into(),
        });
    }
    let version = u32::from_le_bytes(hdr[8..12].try_into().unwrap());
    if version != FILE_VERSION {
        return Err(StorageError::UnsupportedVersion {
            path: path.to_path_buf(),
            found: version,
            expected: FILE_VERSION,
        });
    }
    let rec_size = std::mem::size_of::<T>();
    let complete_on_disk = (file_len - HEADER_LEN) / rec_size;
    if let Some(exp) = max_records {
        if (complete_on_disk as u64) < exp {
            return Err(StorageError::Corrupt {
                path: path.to_path_buf(),
                detail: format!(
                    "overlay log truncated ({complete_on_disk} < expected committed count {exp})"
                ),
            });
        }
    }
    let complete_count = max_records
        .map(|m| m as usize)
        .unwrap_or(complete_on_disk);
    if complete_count == 0 {
        return Ok(Vec::new());
    }

    let mut out = Vec::new();
    const BATCH_RECS: usize = 8192;
    let mut buf = vec![0u8; BATCH_RECS * rec_size];
    let mut remaining = complete_count * rec_size;
    while remaining > 0 {
        let to_read = remaining.min(buf.len());
        reader.read_exact(&mut buf[..to_read])?;
        for chunk in buf[..to_read].chunks_exact(rec_size) {
            let rec: T = bytemuck::pod_read_unaligned(chunk);
            if target_uids.contains(&uid_fn(&rec)) {
                out.push(rec);
            }
        }
        remaining -= to_read;
    }
    Ok(out)
}

/// Stream `card_overlay.log` sequentially up to `max_records` (manifest `overlay_committed_count`)
/// and return ONLY overlay records whose `hand_uid` is in `target_uids`.
pub fn read_overlays_for_uids_bounded(
    path: &Path,
    target_uids: &HashSet<u64>,
    max_records: Option<u64>,
) -> Result<Vec<CardOverlayRec>> {
    read_pod_log_for_uids_bounded(path, &OVERLAY_MAGIC, target_uids, max_records, |r: &CardOverlayRec| r.hand_uid)
}

/// Stream `card_overlay.log` sequentially once and return ONLY overlay records whose
/// `hand_uid` is in `target_uids` (O(N) 24-byte scan with tiny allocation, zero full index build).
pub fn read_overlays_for_uids(
    path: &Path,
    target_uids: &HashSet<u64>,
) -> Result<Vec<CardOverlayRec>> {
    read_overlays_for_uids_bounded(path, target_uids, None)
}

/// Stream `ev_overlay.log` sequentially up to `max_records` (manifest `ev_overlay_committed_count`)
/// and return ONLY EV overlay records whose `hand_uid` is in `target_uids`.
pub fn read_ev_overlays_for_uids_bounded(
    path: &Path,
    target_uids: &HashSet<u64>,
    max_records: Option<u64>,
) -> Result<Vec<EvOverlayRec>> {
    read_pod_log_for_uids_bounded(path, &EV_OVERLAY_MAGIC, target_uids, max_records, |r: &EvOverlayRec| r.hand_uid)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn astra_r2_ev_hash_and_bounded_log_corruption_checks() {
        let base = EvOverlayRec {
            hand_uid: 42,
            ev_net_units: 123_456,
            upload_id: 3,
            seat_no: 1,
            flags: EV_OVERLAY_FLAG_HAS_ALLIN_EQUITY,
            flop_hand_class: 2,
            turn_hand_class: 4,
            river_hand_class: 7,
            _pad: [0; 3],
            ev_seq: 9,
        };
        let mut diff_turn = base;
        diff_turn.turn_hand_class = 5;
        assert_ne!(
            ev_overlay_record_hash(&base),
            ev_overlay_record_hash(&diff_turn),
            "NEW-P2-02 turn_hand_class must contribute to ev_overlay_record_hash"
        );
        let mut diff_seq = base;
        diff_seq.ev_seq = 10;
        assert_ne!(
            ev_overlay_record_hash(&base),
            ev_overlay_record_hash(&diff_seq),
            "NEW-P2-02 ev_seq must contribute to ev_overlay_record_hash"
        );

        let dir = std::env::temp_dir().join(format!("pd_dedup_r2_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let ev_path = dir.join("ev_overlay.log");
        let uids: HashSet<u64> = [42].into_iter().collect();

        // Missing ev_overlay.log with expected > 0 must fail closed as Corrupt.
        assert!(matches!(
            read_ev_overlays_for_uids_bounded(&ev_path, &uids, Some(1)),
            Err(StorageError::Corrupt { .. })
        ));

        // Truncated (header-only) ev_overlay.log with expected > 0 must fail closed as Corrupt.
        let mut hdr = [0u8; HEADER_LEN];
        hdr[0..8].copy_from_slice(&EV_OVERLAY_MAGIC);
        hdr[8..12].copy_from_slice(&FILE_VERSION.to_le_bytes());
        fs::write(&ev_path, hdr).unwrap();
        assert!(matches!(
            read_ev_overlays_for_uids_bounded(&ev_path, &uids, Some(1)),
            Err(StorageError::Corrupt { .. })
        ));
        let _ = fs::remove_dir_all(&dir);
    }
}
