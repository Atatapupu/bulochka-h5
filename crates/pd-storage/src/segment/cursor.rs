//! Reuse a player's sparse hand histories across successive popup pages.
//!
//! A v3 block can contain 64 hands. Keeping whole blocks for a player who
//! appears only once in each block costs almost as much RAM as the pool.
//! Store just the requested slices. Never cache filters, overlays or results.
use super::{EventV2Rec, HashMap, Mutex, Result, SegmentReader, StorageError};
use std::sync::Arc;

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
/// decompression buffer across segments, and consecutive nearby misses trigger
/// bounded 64-block superchunk reads so USB/NVMe latency collapses without
/// polluting permanent memory caches.
pub struct EventCursor<'a> {
    seg: &'a SegmentReader,
    cache: Option<(&'a PlayerEventCache, u64)>,
    buf: &'a mut Vec<EventV2Rec>,
    block: Option<(usize, u64, usize)>,
    hit: Option<Arc<[EventV2Rec]>>,
    last_miss_block: Option<usize>,
    max_block: Option<usize>,
    nearby_streak: u8,
    superchunk: Option<(usize, usize, u64, usize)>,
    comp_buf: Vec<u8>,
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
            last_miss_block: None,
            max_block: None,
            nearby_streak: 0,
            superchunk: None,
            comp_buf: Vec::new(),
        }
    }

    /// Bounds adaptive sequential superchunk prefetch to `max_block` (inclusive),
    /// preventing parallel range workers from re-reading neighbor slices.
    #[inline]
    pub fn with_max_block(mut self, max_block: usize) -> Self {
        self.max_block = Some(max_block);
        self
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
            return seg.try_hand_events_v1(hand);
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
            let mut handled_by_sc = false;
            if let Some((sc_start, sc_end, sc_base, sc_len)) = self.superchunk {
                if block >= sc_start && block < sc_end {
                    self.block = seg
                        .decompress_event_block_from_superchunk(
                            block,
                            sc_base,
                            &self.comp_buf[..sc_len],
                            self.buf,
                        )?
                        .map(|(_, _, first, len)| (block, first, len));
                    self.last_miss_block = Some(block);
                    handled_by_sc = true;
                }
            }
            if !handled_by_sc {
                if self
                    .last_miss_block
                    .is_some_and(|prev| block > prev && block - prev <= 2)
                {
                    self.nearby_streak = self.nearby_streak.saturating_add(1);
                } else {
                    self.nearby_streak = 0;
                }
                self.last_miss_block = Some(block);
                let max_sc_blocks = self
                    .max_block
                    .filter(|&mb| mb >= block)
                    .map_or(64, |mb| (mb - block + 1).min(64));
                let mut loaded_sc = false;
                if self.nearby_streak >= 2 && max_sc_blocks > 1 {
                    if let Some((sc_end, sc_base, sc_len)) =
                        seg.read_event_superchunk_raw(block, max_sc_blocks, &mut self.comp_buf)?
                    {
                        if sc_end > block {
                            self.superchunk = Some((block, sc_end, sc_base, sc_len));
                            self.block = seg
                                .decompress_event_block_from_superchunk(
                                    block,
                                    sc_base,
                                    &self.comp_buf[..sc_len],
                                    self.buf,
                                )?
                                .map(|(_, _, first, len)| (block, first, len));
                            loaded_sc = true;
                        }
                    }
                }
                if !loaded_sc {
                    self.superchunk = None;
                    self.block = seg
                        .read_event_block_into(block, self.buf)?
                        .map(|(_, _, first, len)| (block, first, len));
                }
            }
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

    #[test]
    fn adaptive_superchunk_reads_match_single_block_reads() {
        let dir = crate::tests::TempDbDir::new("pd_cursor_superchunk");
        let hands_in: Vec<_> = (1..=512u32)
            .map(|i| {
                crate::tests::make_sample_hand(
                    pd_model::Room::PokerStars,
                    &format!("8800{i:04}"),
                    1_797_200_000 + i64::from(i),
                    "Hero",
                    "As Ks",
                    "Villain",
                    "Qh Qd",
                    "Other",
                    "",
                    format!("PokerStars Hand #8800{i:04}: Hold'em No Limit ($1/$2)"),
                )
            })
            .collect();
        {
            let mut db = crate::Database::open_or_create(dir.path()).unwrap();
            db.ingest_hands("cursor_test.txt", hands_in, vec![])
                .unwrap();
        }
        let db = crate::Database::open_read_only(dir.path()).unwrap();
        let seg = &db.segments()[0];
        let hands = seg.hands();
        assert!(seg.event_block_count() >= 6);

        // 1. Sparse strides (>= 3 blocks apart) stay on single-block path and match ground truth.
        let mut ev_buf = Vec::new();
        {
            let mut sparse = EventCursor::new(seg, &mut ev_buf, None);
            for h_idx in [0u32, 192, 384] {
                let got = sparse.read(h_idx, || false).unwrap();
                let exp = seg.read_hand_events(&hands[h_idx as usize]).unwrap();
                assert_eq!(
                    bytemuck::cast_slice::<EventV2Rec, u8>(got),
                    bytemuck::cast_slice::<EventV2Rec, u8>(exp.as_slice()),
                    "sparse mismatch at hand {h_idx}"
                );
                assert!(sparse.superchunk.is_none());
            }
        }

        // 2. Dense forward blocks trigger adaptive superchunk prefetch and match single-block reads.
        let cache = PlayerEventCache::default();
        let mut dense = EventCursor::new(seg, &mut ev_buf, Some((&cache, 1)));
        let dense_idxs = [0u32, 64, 128, 192, 195, 256, 320, 384, 448, 511];
        for h_idx in dense_idxs {
            let got = dense.read(h_idx, || false).unwrap();
            let exp = seg.read_hand_events(&hands[h_idx as usize]).unwrap();
            assert_eq!(
                bytemuck::cast_slice::<EventV2Rec, u8>(got),
                bytemuck::cast_slice::<EventV2Rec, u8>(exp.as_slice()),
                "dense mismatch at hand {h_idx}"
            );
        }
        assert!(
            dense.superchunk.is_some(),
            "dense forward reads must engage adaptive superchunk prefetch"
        );

        // 3. `with_max_block` clamps superchunk span to the worker slice end block.
        let max_blk = 4usize;
        let mut bounded = EventCursor::new(seg, &mut ev_buf, None).with_max_block(max_blk);
        for h_idx in [0u32, 64, 128, 192, 256] {
            let got = bounded.read(h_idx, || false).unwrap();
            let exp = seg.read_hand_events(&hands[h_idx as usize]).unwrap();
            assert_eq!(
                bytemuck::cast_slice::<EventV2Rec, u8>(got),
                bytemuck::cast_slice::<EventV2Rec, u8>(exp.as_slice()),
                "bounded mismatch at hand {h_idx}"
            );
        }
        let sc = bounded
            .superchunk
            .expect("bounded dense reads should still engage superchunk before max_blk");
        assert!(sc.1 <= max_blk + 1, "superchunk end {} exceeded max_blk+1 ({})", sc.1, max_blk + 1);
    }
}
