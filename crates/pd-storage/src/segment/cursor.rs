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
        seg.ensure_events_binding_valid()?;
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
