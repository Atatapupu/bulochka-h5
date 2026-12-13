//! Reuse a player's sparse hand histories across successive popup pages.
//!
//! A v3 block can contain 64 hands. Keeping whole blocks for a player who
//! appears only once in each block costs almost as much RAM as the pool.
//! Store just the requested slices. Never cache filters, overlays or results.
use super::{EventV2Rec, HashMap, Mutex, Result, SegmentReader, StorageError};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// Default number of contiguous compressed event blocks fetched per super-chunk syscall.
pub const DEFAULT_EVENT_SUPERCHUNK_BLOCKS: usize = 64;

const LANES: usize = 64;
const LANE_BYTES: usize = 128 * 1024 * 1024 / LANES;
// Include the allocation header and spare space in the hash table.
const ENTRY_OVERHEAD: usize = 128;

#[derive(Default)]
struct Lane {
    player_id: u64,
    bytes: usize,
    hands: HashMap<(u64, u32), Arc<[EventV2Rec]>>,
}

impl Lane {
    fn insert(&mut self, player_id: u64, key: (u64, u32), events: &[EventV2Rec]) {
        let size = std::mem::size_of_val(events) + ENTRY_OVERHEAD;
        if size > LANE_BYTES || events.is_empty() {
            return;
        }
        if self.player_id != player_id {
            *self = Self {
                player_id,
                ..Self::default()
            };
        }
        if self.bytes + size <= LANE_BYTES {
            if let std::collections::hash_map::Entry::Vacant(entry) = self.hands.entry(key) {
                entry.insert(Arc::from(events));
                self.bytes += size;
            }
        }
    }
}

/// Optional per-application cache, budgeted at 128 MiB across all databases.
/// When full, keep the existing subset instead of evicting it on every scan.
pub struct PlayerEventCache([Mutex<Lane>; LANES]);

impl Default for PlayerEventCache {
    fn default() -> Self {
        Self(std::array::from_fn(|_| Mutex::default()))
    }
}

impl PlayerEventCache {
    pub fn clear(&self) {
        for slot in &self.0 {
            *slot.lock().unwrap_or_else(|e| e.into_inner()) = Lane::default();
        }
    }

    pub fn cached_bytes(&self) -> usize {
        self.0
            .iter()
            .map(|slot| slot.lock().unwrap_or_else(|e| e.into_inner()).bytes)
            .sum()
    }

    fn lane(&self, reader: u64, block: usize) -> &Mutex<Lane> {
        &self.0[(reader as usize).wrapping_add(block) % LANES]
    }
}

/// A forward block cursor for explicit player scans. The caller reuses the
/// decompression buffer across segments. A cache hit never touches the file.
pub struct EventCursor<'a> {
    seg: &'a SegmentReader,
    cache: Option<(&'a PlayerEventCache, u64)>,
    buf: &'a mut Vec<EventV2Rec>,
    block: Option<(usize, u64, usize)>,
    hit: Option<Arc<[EventV2Rec]>>,
}

impl<'a> EventCursor<'a> {
    pub fn new(
        seg: &'a SegmentReader,
        buf: &'a mut Vec<EventV2Rec>,
        cache: Option<(&'a PlayerEventCache, u64)>,
    ) -> Self {
        Self {
            seg,
            cache,
            buf,
            block: None,
            hit: None,
        }
    }

    #[inline]
    pub fn read(&mut self, idx: u32, cancelled: impl FnOnce() -> bool) -> Result<&[EventV2Rec]> {
        let seg = self.seg;
        let hand = seg
            .hands()
            .get(idx as usize)
            .ok_or_else(|| StorageError::InvalidIndex(format!("unknown hand {idx}")))?;
        if hand.event_count == 0 {
            return Ok(&[]);
        }
        if !seg.is_v2() {
            return Ok(seg.hand_events(hand));
        }
        let block = seg.event_block_for_hand_idx(idx);
        let key = (seg.reader_id, idx);
        let slot = self
            .cache
            .map(|(cache, player)| (cache.lane(seg.reader_id, block), player));
        if let Some((lane, player)) = slot {
            let guard = lane.lock().unwrap_or_else(|e| e.into_inner());
            if guard.player_id == player {
                if let Some(cached) = guard.hands.get(&key) {
                    return Ok(self.hit.insert(Arc::clone(cached)));
                }
            }
        }
        if self.block.is_none_or(|(b, _, _)| b != block) {
            if cancelled() {
                return Err(StorageError::Cancelled);
            }
            self.block = seg
                .read_event_block_into(block, self.buf)?
                .map(|(_, _, first, len)| (block, first, len));
        }
        let events = self
            .block
            .and_then(|(_, first, len)| {
                let start = usize::try_from(hand.event_offset.checked_sub(first)?).ok()?;
                self.buf[..len]
                    .get(start..)?
                    .get(..hand.event_count as usize)
            })
            .ok_or_else(|| StorageError::Corrupt {
                path: seg.dir().join("event_blocks.idx"),
                detail: format!("invalid event slice for hand {}", hand.hand_uid),
            })?;
        if let Some((lane, player)) = slot {
            lane.lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(player, key, events);
        }
        Ok(events)
    }
}

/// Reusable scratch buffers for [`EventSuperchunkCursor`], safe to carry across segments
/// or store inside `rayon::for_each_init` without holding any segment lifetime.
#[derive(Default)]
pub struct EventSuperchunkScratch {
    pub raw_buf: Vec<u8>,
    pub ev_buf: Vec<EventV2Rec>,
}

impl EventSuperchunkScratch {
    #[inline]
    pub fn new() -> Self {
        Self::default()
    }

    /// Release oversized capacities back to the OS if a pathological segment grew them.
    #[inline]
    pub fn trim_if_large(&mut self) {
        if self.raw_buf.capacity() > crate::segment::EVENT_SUPERCHUNK_MAX_BYTES * 2 {
            self.raw_buf = Vec::new();
        }
        if self.ev_buf.capacity() > 131_072 {
            self.ev_buf = Vec::new();
        }
    }
}

/// Reusable 64-block super-chunk cursor over a segment's `events.zst` (or zero-copy `events.bin` on V1).
///
/// Batches up to `max_blocks` (default 64, <= 32 MiB) contiguous compressed event blocks into a
/// single positional read syscall, then decompresses individual blocks on demand into a reusable
/// buffer with zero per-block heap allocation.
pub struct EventSuperchunkCursor<'a> {
    seg: &'a SegmentReader,
    is_v2: bool,
    n_blocks: usize,
    max_blocks: usize,
    /// Currently loaded compressed superchunk window: `(start_block, end_block, base_file_offset, byte_len)`.
    super_window: Option<(usize, usize, u64, usize)>,
    /// Currently decompressed block in `scratch.ev_buf`: `(block_idx, h_start, h_end, first_ev_offset, ev_len)`.
    cur_blk: Option<(usize, usize, usize, u64, usize)>,
    scratch: EventSuperchunkScratch,
}

impl<'a> EventSuperchunkCursor<'a> {
    /// Create a new cursor over `seg` using the default 64-block super-chunk window.
    #[inline]
    pub fn new(seg: &'a SegmentReader) -> Self {
        Self::from_scratch(seg, EventSuperchunkScratch::default())
    }

    /// Create a new cursor over `seg` with a custom maximum super-chunk block count (`>= 1`).
    #[inline]
    pub fn with_max_blocks(seg: &'a SegmentReader, max_blocks: usize) -> Self {
        Self::from_scratch_with_max_blocks(seg, EventSuperchunkScratch::default(), max_blocks)
    }

    /// Create a cursor over `seg` reusing existing scratch buffers (zero reallocation across segments).
    #[inline]
    pub fn from_scratch(seg: &'a SegmentReader, scratch: EventSuperchunkScratch) -> Self {
        Self::from_scratch_with_max_blocks(seg, scratch, DEFAULT_EVENT_SUPERCHUNK_BLOCKS)
    }

    /// Create a cursor over `seg` with reusable scratch buffers and custom super-chunk block cap.
    #[inline]
    pub fn from_scratch_with_max_blocks(
        seg: &'a SegmentReader,
        scratch: EventSuperchunkScratch,
        max_blocks: usize,
    ) -> Self {
        Self {
            seg,
            is_v2: seg.is_v2(),
            n_blocks: seg.event_block_count(),
            max_blocks: max_blocks.max(1),
            super_window: None,
            cur_blk: None,
            scratch,
        }
    }

    /// Switch this cursor to another segment while preserving all allocated scratch buffers.
    #[inline]
    pub fn reset(&mut self, seg: &'a SegmentReader) {
        self.seg = seg;
        self.is_v2 = seg.is_v2();
        self.n_blocks = seg.event_block_count();
        self.super_window = None;
        self.cur_blk = None;
    }

    /// Consume the cursor and recover its reusable scratch buffers for the next segment.
    #[inline]
    pub fn into_scratch(self) -> EventSuperchunkScratch {
        self.scratch
    }

    #[inline]
    pub fn segment(&self) -> &'a SegmentReader {
        self.seg
    }

    #[inline]
    pub fn block_count(&self) -> usize {
        self.n_blocks
    }

    /// Load event block `block_idx`, returning `Some((h_start, h_end, first_event_offset, events))`.
    /// On V1 this returns a zero-copy mmap slice; on V2/V3 it reuses the loaded 64-block superchunk
    /// window and decompressed block buffer.
    #[inline]
    pub fn load_block(
        &mut self,
        block_idx: usize,
    ) -> Result<Option<(usize, usize, u64, &[EventV2Rec])>> {
        let last = self.n_blocks.saturating_sub(1);
        self.load_block_bounded(block_idx, last, None)
    }

    /// Cancellable variant of [`Self::load_block`] that also caps super-chunk prefetch at
    /// `last_needed_block` (ideal for sparse/filtered scans so we never over-read past the last
    /// needed block).
    pub fn load_block_bounded(
        &mut self,
        block_idx: usize,
        last_needed_block: usize,
        cancel: Option<&AtomicBool>,
    ) -> Result<Option<(usize, usize, u64, &[EventV2Rec])>> {
        if block_idx >= self.n_blocks {
            return Ok(None);
        }
        if !self.is_v2 {
            let Some((h_start, h_end)) = self.seg.event_block_hand_range(block_idx) else {
                return Ok(None);
            };
            let all = self.seg.events();
            let hands = self.seg.hands();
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
            return Ok(Some((h_start, h_end, ev_start as u64, slice)));
        }

        if let Some((cur_b, hs, he, first_off, len)) = self.cur_blk {
            if cur_b == block_idx {
                return Ok(Some((hs, he, first_off, &self.scratch.ev_buf[..len])));
            }
        }

        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err(StorageError::Cancelled);
        }

        let in_window = self
            .super_window
            .is_some_and(|(s, e, _, _)| block_idx >= s && block_idx < e);
        let loaded = if in_window {
            let (_, _, base_off, raw_len) = self.super_window.unwrap();
            self.seg.decompress_event_block_from_superchunk(
                block_idx,
                base_off,
                &self.scratch.raw_buf[..raw_len],
                &mut self.scratch.ev_buf,
            )?
        } else {
            let clamped_last = last_needed_block.min(self.n_blocks.saturating_sub(1));
            let span_blocks = if clamped_last > block_idx {
                (clamped_last - block_idx + 1).min(self.max_blocks)
            } else {
                1
            };
            if span_blocks > 1 {
                if let Some((actual_end, base_off, raw_len)) = self.seg.read_event_superchunk_raw(
                    block_idx,
                    span_blocks,
                    &mut self.scratch.raw_buf,
                )? {
                    if block_idx < actual_end {
                        self.super_window = Some((block_idx, actual_end, base_off, raw_len));
                        self.seg.decompress_event_block_from_superchunk(
                            block_idx,
                            base_off,
                            &self.scratch.raw_buf[..raw_len],
                            &mut self.scratch.ev_buf,
                        )?
                    } else {
                        self.super_window = None;
                        self.seg
                            .read_event_block_into(block_idx, &mut self.scratch.ev_buf)?
                    }
                } else {
                    self.super_window = None;
                    self.seg
                        .read_event_block_into(block_idx, &mut self.scratch.ev_buf)?
                }
            } else {
                self.super_window = None;
                self.seg
                    .read_event_block_into(block_idx, &mut self.scratch.ev_buf)?
            }
        };

        let Some((hs, he, first_off, len)) = loaded else {
            self.cur_blk = None;
            return Ok(None);
        };
        self.cur_blk = Some((block_idx, hs, he, first_off, len));
        Ok(Some((hs, he, first_off, &self.scratch.ev_buf[..len])))
    }

    /// Return the exact `&[EventV2Rec]` slice for `hand_local_idx`, using the super-chunk window.
    #[inline]
    pub fn hand_events(&mut self, hand_local_idx: u32) -> Result<&[EventV2Rec]> {
        let last = self.n_blocks.saturating_sub(1);
        self.hand_events_bounded(hand_local_idx, last, None)
    }

    /// Cancellable, bounded-prefetch variant of [`Self::hand_events`].
    #[inline]
    pub fn hand_events_bounded(
        &mut self,
        hand_local_idx: u32,
        last_needed_block: usize,
        cancel: Option<&AtomicBool>,
    ) -> Result<&[EventV2Rec]> {
        let seg = self.seg;
        let hand = seg
            .hands()
            .get(hand_local_idx as usize)
            .ok_or_else(|| StorageError::InvalidIndex(format!("unknown hand {hand_local_idx}")))?;
        if hand.event_count == 0 {
            return Ok(&[]);
        }
        if !self.is_v2 {
            return Ok(seg.hand_events(hand));
        }
        let block_idx = seg.event_block_for_hand_idx(hand_local_idx);
        let Some((_, _, first_off, blk_events)) =
            self.load_block_bounded(block_idx, last_needed_block, cancel)?
        else {
            return Err(StorageError::Corrupt {
                path: seg.dir().join("event_blocks.idx"),
                detail: format!("missing event block {block_idx} for hand {}", hand.hand_uid),
            });
        };
        let Some(rel_start_u64) = hand.event_offset.checked_sub(first_off) else {
            return Err(StorageError::Corrupt {
                path: seg.dir().join("event_blocks.idx"),
                detail: format!("invalid event offset for hand {}", hand.hand_uid),
            });
        };
        let start = rel_start_u64 as usize;
        let end = start.saturating_add(hand.event_count as usize);
        blk_events.get(start..end).ok_or_else(|| StorageError::Corrupt {
            path: seg.dir().join("events.zst"),
            detail: format!("truncated event slice for hand {}", hand.hand_uid),
        })
    }

    /// Iterate all event blocks `0..block_count()` sequentially via 64-block super-chunks.
    /// Callback receives `(block_idx, hand_start_idx, hand_end_idx, first_event_offset, events)`.
    pub fn for_each_block_cancellable<F>(
        &mut self,
        cancel: Option<&AtomicBool>,
        f: F,
    ) -> Result<()>
    where
        F: FnMut(usize, usize, usize, u64, &[EventV2Rec]) -> Result<()>,
    {
        self.for_each_block_in_range_cancellable(0, self.n_blocks, cancel, f)
    }

    /// Iterate event blocks in `start_block..end_block` via super-chunks with clean cancellation.
    pub fn for_each_block_in_range_cancellable<F>(
        &mut self,
        start_block: usize,
        end_block: usize,
        cancel: Option<&AtomicBool>,
        mut f: F,
    ) -> Result<()>
    where
        F: FnMut(usize, usize, usize, u64, &[EventV2Rec]) -> Result<()>,
    {
        let end = end_block.min(self.n_blocks);
        if start_block >= end {
            return Ok(());
        }
        let last_needed = end - 1;
        for b in start_block..end {
            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                return Err(StorageError::Cancelled);
            }
            if let Some((h_start, h_end, first_off, events)) =
                self.load_block_bounded(b, last_needed, cancel)?
            {
                f(b, h_start, h_end, first_off, events)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytemuck::Zeroable;

    #[test]
    fn full_cache_keeps_prior_hits_and_replaces_the_previous_player() {
        let events = vec![EventV2Rec::zeroed(); 512];
        let mut lane = Lane::default();
        for i in 0..128 {
            lane.insert(1, (9, i), &events);
        }
        assert!(lane.bytes <= LANE_BYTES);
        assert!(lane.hands.contains_key(&(9, 0)));
        assert!(!lane.hands.contains_key(&(9, 127)));
        let bytes = lane.bytes;
        lane.insert(1, (9, 0), &events);
        assert_eq!(lane.bytes, bytes);
        lane.insert(2, (9, 1), &events);
        assert_eq!(lane.player_id, 2);
        assert_eq!(lane.hands.len(), 1);
        assert!(!lane.hands.contains_key(&(9, 0)));
    }
}
