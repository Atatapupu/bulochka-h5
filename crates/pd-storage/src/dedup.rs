use crate::error::{atomic_write_file, Result, StorageError};
use bytemuck::{Pod, Zeroable};
use pd_model::{pf_flags, GameType, PlayerHandRec};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::hash::{BuildHasherDefault, Hasher};
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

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
/// Real table seats use bits `0..=14` (`seat_no.min(14)`), so bit 15 (`0x8000`) never collides with any seat.
pub const UNKNOWN_EXPOSED_MASK: u16 = 0x8000;

/// Compute the 15-bit seat exposure mask for a seat (`bit = seat_no.min(14)`).
#[inline]
pub fn seat_exposed_bit(seat_no: u8) -> u16 {
    1u16 << (seat_no.min(14))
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
    /// Bitmask of seats (`seat_no.min(14)`) known to already have FULL hole cards in base segment
    /// or overlays, or `UNKNOWN_EXPOSED_MASK` (`0x8000`) when not yet populated.
    pub exposed_mask: u16,
}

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
}

impl DedupReadHandle {
    /// Returns `true` iff `dedup_key` is guaranteed to already exist as a live committed hand
    /// AND `incoming_any_mask` exposes NO seat that isn't already fully stored in `.pddb`.
    #[inline]
    pub fn can_fast_skip_duplicate(&self, dedup_key: u64, incoming_any_mask: u16) -> bool {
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
        incoming_any_mask == 0
            || (loc.exposed_mask != UNKNOWN_EXPOSED_MASK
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

/// In-memory + persistent deduplication index (`dedup.idx`) and shared-table card overlay log (`card_overlay.log`).
///
/// Sharded 16-way on cache-line boundaries and loaded **lazily** on first write (`append_upload_chunk` /
/// `ensure_dedup_loaded`) so opening a 10M–100M-hand database for read/analytics starts in <100 ms with ~30 MB RAM.
pub struct DedupStore {
    dedup_path: PathBuf,
    masks_path: PathBuf,
    overlay_path: PathBuf,
    dedup_loaded: bool,
    shards: Arc<[AlignedDedupShard; DEDUP_SHARDS]>,
    entry_count: Arc<AtomicU64>,
    overlays: HashMap<u64, Vec<CardOverlayRec>>,
}

impl DedupStore {
    pub fn open_or_create(
        dedup_path: PathBuf,
        overlay_path: PathBuf,
        read_only: bool,
    ) -> Result<Self> {
        let masks_path = dedup_path.with_file_name("dedup_masks.bin");
        let shards = Arc::new(std::array::from_fn(|_| {
            AlignedDedupShard(RwLock::new(DedupHashMap::default()))
        }));
        let entry_count = Arc::new(AtomicU64::new(0));
        let mut overlays: HashMap<u64, Vec<CardOverlayRec>> = HashMap::new();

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

        if overlay_path.exists() {
            let recs: Vec<CardOverlayRec> = read_log_file(&overlay_path, &OVERLAY_MAGIC)?;
            for rec in recs {
                overlays.entry(rec.hand_uid).or_default().push(rec);
            }
        } else if !read_only {
            init_log_file(&overlay_path, &OVERLAY_MAGIC)?;
        }

        Ok(Self {
            dedup_path,
            masks_path,
            overlay_path,
            dedup_loaded,
            shards,
            entry_count,
            overlays,
        })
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
        F: Fn(u32, u32) -> u16,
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
        let mut shard_updates: [Vec<(u64, u32, u32, u16)>; DEDUP_SHARDS] =
            std::array::from_fn(|_| Vec::new());

        while remaining_bytes > 0 {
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
                let m = mask_for_loc(e.segment_id, e.local_idx);
                mask_batch.push(m);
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
    ) -> DedupReadHandle {
        DedupReadHandle {
            shards: Arc::clone(&self.shards),
            entry_count: Arc::clone(&self.entry_count),
            all_segments_live,
            guaranteed_live_segments: Arc::new(guaranteed_live_segments),
        }
    }

    /// Lazily stream `dedup.idx` into memory using a 256 KiB buffer and identity `u64` hashing
    /// (avoids the 2x peak RAM spike of `fs::read` + `Vec<DedupEntry>`).
    pub fn ensure_dedup_loaded(&mut self) -> Result<()> {
        if self.dedup_loaded {
            return Ok(());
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
                    u16::from_le_bytes([mbuf[idx * 2], mbuf[idx * 2 + 1]])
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
    pub fn set_exposed_mask(&mut self, dedup_key: u64, mask: u16) {
        if let Ok(mut map) = self.shards[dedup_shard_idx(dedup_key)].0.write() {
            if let Some(loc) = map.get_mut(&dedup_key) {
                loc.exposed_mask = mask & !UNKNOWN_EXPOSED_MASK;
            }
        }
    }

    /// Batch-update `exposed_mask` values per shard so chunk dedup never stalls unrelated shards.
    pub fn set_exposed_masks_batch(&mut self, updates: &[(u64, u16)]) {
        if updates.is_empty() {
            return;
        }
        let mut buckets: [Vec<(u64, u16)>; DEDUP_SHARDS] = std::array::from_fn(|_| Vec::new());
        for &(dedup_key, mask) in updates {
            buckets[dedup_shard_idx(dedup_key)].push((dedup_key, mask & !UNKNOWN_EXPOSED_MASK));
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
        !self.overlays.is_empty()
    }

    /// Returns `true` if `upload_id` contributed any record in `card_overlay.log`.
    pub fn has_overlays_for_upload(&self, upload_id: u32) -> bool {
        self.overlays
            .values()
            .any(|v| v.iter().any(|r| r.upload_id == upload_id))
    }

    /// Delete stale `dedup_masks.bin` and unload in-memory dedup map (e.g. after rolling back an
    /// upload that had card overlays, so exposed masks are cleanly recomputed on next import).
    pub fn invalidate_masks_file(&mut self) {
        let _ = fs::remove_file(&self.masks_path);
        self.unload_dedup_index();
    }

    /// Append newly committed hands to `dedup.idx` (and aligned `dedup_masks.bin` when present)
    /// and update in-memory index with known seat exposure masks.
    pub fn append_dedup_entries_with_masks(&mut self, entries: &[DedupEntry], masks: &[u16]) -> Result<()> {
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

        append_pod_records(&self.dedup_path, &DEDUP_MAGIC, entries)?;
        if masks_aligned {
            let aligned_masks: Vec<u16> = (0..entries.len())
                .map(|i| masks.get(i).copied().unwrap_or(UNKNOWN_EXPOSED_MASK))
                .collect();
            let _ = append_pod_records(&self.masks_path, &DEDUP_MASK_MAGIC, &aligned_masks);
        }
        if self.dedup_loaded {
            let mut buckets: [Vec<(DedupEntry, u16)>; DEDUP_SHARDS] =
                std::array::from_fn(|_| Vec::new());
            for (i, &e) in entries.iter().enumerate() {
                let mask = masks.get(i).copied().unwrap_or(UNKNOWN_EXPOSED_MASK);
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
        Ok(())
    }

    /// Append newly committed hands to `dedup.idx` and update in-memory indices.
    pub fn append_dedup_entries(&mut self, entries: &[DedupEntry]) -> Result<()> {
        self.append_dedup_entries_with_masks(entries, &[])
    }

    /// Append newly revealed shared-table hole cards to `card_overlay.log` non-destructively.
    pub fn append_overlays(&mut self, recs: &[CardOverlayRec]) -> Result<()> {
        if recs.is_empty() {
            return Ok(());
        }
        append_pod_records(&self.overlay_path, &OVERLAY_MAGIC, recs)?;
        for &rec in recs {
            self.overlays.entry(rec.hand_uid).or_default().push(rec);
        }
        Ok(())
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
        let list = self.overlays.get(&hand_uid)?;
        let mut best: Option<&CardOverlayRec> = None;
        let mut best_len = base_hole_len;
        for rec in list {
            if rec.seat_no == seat_no
                && rec.hole_len > best_len
                && !tombstoned.contains(&rec.upload_id)
            {
                best_len = rec.hole_len;
                best = Some(rec);
            }
        }
        best
    }

    /// Merge any non-tombstoned overlay cards into `rec` in place. Returns `true` if updated.
    #[inline]
    pub fn apply_overlay(&self, rec: &mut PlayerHandRec, tombstoned: &HashSet<u32>) -> bool {
        if self.overlays.is_empty() {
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

    /// Count currently live (non-tombstoned) overlay records.
    pub fn live_overlay_count(&self, tombstoned: &HashSet<u32>) -> u64 {
        self.overlays
            .values()
            .flat_map(|v| v.iter())
            .filter(|r| !tombstoned.contains(&r.upload_id))
            .count() as u64
    }

    /// Order-independent 64-bit checksum over all live (non-tombstoned) overlay contents
    /// (used in `db_snapshot_sig()` so overlay changes always invalidate popup caches).
    pub fn live_overlay_checksum(&self, tombstoned: &HashSet<u32>) -> u64 {
        let mut acc: u64 = 0;
        let mut cnt: u64 = 0;
        for list in self.overlays.values() {
            for r in list {
                if !tombstoned.contains(&r.upload_id) {
                    let mut h = r.hand_uid.wrapping_mul(0x9E37_79B9_7F4A_7C15);
                    h ^= (r.upload_id as u64).wrapping_mul(0xBF58_476D_1CE4_E5B9);
                    h ^= ((r.seat_no as u64) << 8) | (r.hole_len as u64);
                    acc = acc.wrapping_add(h);
                    cnt += 1;
                }
            }
        }
        acc ^ cnt.wrapping_mul(0x94D0_49BB_1331_11EB)
    }

    /// Atomically stream-rewrite `dedup.idx`, aligned `dedup_masks.bin`, and `card_overlay.log`
    /// during compaction, stripping tombstoned overlays and overlays belonging to purged hands.
    /// Streams directly to `.tmp` files via `BufWriter` (zero giant `dedup_buf` RAM spike!).
    /// Returns `(overlays_kept, overlays_purged)`.
    pub fn rewrite_compacted(
        &mut self,
        new_entries: &[DedupEntry],
        new_masks: &[u16],
        live_hand_uids: Option<&HashSet<u64>>,
        tombstoned: &HashSet<u32>,
    ) -> Result<(u64, u64)> {
        // Stream-write `dedup.idx` atomically without allocating a full-size byte copy in RAM
        write_pod_log_atomic(&self.dedup_path, &DEDUP_MAGIC, new_entries)?;

        // Always keep `dedup_masks.bin` 100% aligned after compaction so duplicate re-imports stay 100k+ h/s!
        if new_masks.len() == new_entries.len() {
            write_pod_log_atomic(&self.masks_path, &DEDUP_MASK_MAGIC, new_masks)?;
        } else {
            let _ = fs::remove_file(&self.masks_path);
        }

        // Filter surviving overlays
        let mut kept_overlays: Vec<CardOverlayRec> = Vec::new();
        let mut purged_overlays = 0u64;
        for (&h_uid, list) in &self.overlays {
            if let Some(live) = live_hand_uids {
                if !live.contains(&h_uid) {
                    purged_overlays += list.len() as u64;
                    continue;
                }
            }
            for &ov in list {
                if tombstoned.contains(&ov.upload_id) {
                    purged_overlays += 1;
                } else {
                    kept_overlays.push(ov);
                }
            }
        }
        kept_overlays.sort_unstable_by_key(|r| (r.hand_uid, r.seat_no, r.upload_id));
        write_pod_log_atomic(&self.overlay_path, &OVERLAY_MAGIC, &kept_overlays)?;

        // Rebuild overlay map; release `by_dedup_key` so post-compaction idle RAM stays low (reloaded lazily on next write).
        let mut new_ov_map: HashMap<u64, Vec<CardOverlayRec>> = HashMap::new();
        for ov in &kept_overlays {
            new_ov_map.entry(ov.hand_uid).or_default().push(*ov);
        }

        for shard in self.shards.iter() {
            if let Ok(mut map) = shard.0.write() {
                *map = DedupHashMap::default();
            }
        }
        self.entry_count.store(0, Ordering::Release);
        self.dedup_loaded = new_entries.is_empty();
        self.overlays = new_ov_map;

        Ok((kept_overlays.len() as u64, purged_overlays))
    }
}

fn write_pod_log_atomic<T: Pod>(path: &Path, magic: &[u8; 8], records: &[T]) -> Result<()> {
    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("log");
    let tmp_path = path.with_file_name(format!("{file_name}.tmp"));
    {
        let f = File::create(&tmp_path)?;
        let mut w = BufWriter::with_capacity(512 * 1024, f);
        let mut hdr = [0u8; HEADER_LEN];
        hdr[0..8].copy_from_slice(magic);
        hdr[8..12].copy_from_slice(&FILE_VERSION.to_le_bytes());
        w.write_all(&hdr)?;
        if !records.is_empty() {
            w.write_all(bytemuck::cast_slice(records))?;
        }
        w.flush()?;
        w.get_ref().sync_all()?;
    }
    fs::rename(&tmp_path, path)?;
    Ok(())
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

fn append_pod_records<T: Pod>(path: &Path, magic: &[u8; 8], records: &[T]) -> Result<()> {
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
        file.seek(SeekFrom::End(0))?;
    } else {
        return Err(StorageError::Corrupt {
            path: path.to_path_buf(),
            detail: format!("log file truncated below header ({len} bytes)"),
        });
    }
    let mut w = BufWriter::with_capacity(256 * 1024, file);
    w.write_all(bytemuck::cast_slice(records))?;
    w.flush()?;
    Ok(())
}

fn read_log_file<T: Pod>(path: &Path, expected_magic: &[u8; 8]) -> Result<Vec<T>> {
    let bytes = fs::read(path)?;
    if bytes.is_empty() {
        return Ok(Vec::new());
    }
    if bytes.len() < HEADER_LEN {
        return Err(StorageError::Corrupt {
            path: path.to_path_buf(),
            detail: format!("file too small ({} bytes)", bytes.len()),
        });
    }
    if &bytes[0..8] != expected_magic.as_slice() {
        return Err(StorageError::Corrupt {
            path: path.to_path_buf(),
            detail: "invalid log file magic".into(),
        });
    }
    let version = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
    if version != FILE_VERSION {
        return Err(StorageError::UnsupportedVersion {
            path: path.to_path_buf(),
            found: version,
            expected: FILE_VERSION,
        });
    }
    let rec_size = std::mem::size_of::<T>();
    let payload = &bytes[HEADER_LEN..];
    // Tolerate a partial trailing record from an interrupted write by ignoring incomplete tail bytes.
    let complete_count = payload.len() / rec_size;
    let mut out = Vec::with_capacity(complete_count);
    for chunk in payload[..complete_count * rec_size].chunks_exact(rec_size) {
        let rec: T = bytemuck::pod_read_unaligned(chunk);
        out.push(rec);
    }
    Ok(out)
}
